//! Refresh and emergency-exit transition builders and binary evidence codecs.

use bark::ark::ProtocolEncoding;
use bark::federation::{
    FederationActionId, FederationExitEvidence, FederationExitPhase, FederationRefreshEvidence,
    FederationRequestCommitment,
};
use bitcoin::consensus::{
    deserialize as deserialize_transaction, serialize as serialize_transaction,
};
use bitcoin::hashes::Hash;
use bitcoin::Transaction;
use cdk_common::federation::{FederationJournalEntry, FederationOperationId, MemberId};
use cdk_federation_bark::{
    FederationBarkActionPlan, FederationBarkActionTransition, FederationBarkArtifactKind,
    FederationBarkDigest, FederationBarkOperation, FederationBarkProjectionSnapshot,
    FederationBarkSemanticPhase, FederationBarkVtxoId, FederationBarkVtxoState,
    FederationBarkVtxoTransition, FEDERATION_BARK_OPERATION_VERSION,
};

use super::{
    append_bounded_bytes, append_vtxos, bark_artifact, bark_digest, take_array, take_bounded,
    take_bytes,
};
use crate::runtime::{AcceptedCustodyAttempt, ExitTransitionAuthorization};
use crate::Error;

pub(in crate::runtime) fn refresh_completed_transition(
    actor: MemberId,
    accepted_plan: &FederationJournalEntry,
    plan: &FederationBarkActionPlan,
    projection: &FederationBarkProjectionSnapshot,
    evidence: &FederationRefreshEvidence,
    plan_commitment: FederationBarkDigest,
    custody_attempt: &AcceptedCustodyAttempt,
) -> Result<FederationBarkActionTransition, Error> {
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
        || evidence_inputs != expected_inputs
        || evidence.output_vtxos.is_empty()
    {
        return Err(Error::MaintenanceExecutionFailed);
    }
    let mut artifacts = Vec::new();
    let mut transitions = Vec::new();
    for input in &plan.inputs {
        let record = projection
            .vtxos
            .iter()
            .find(|record| record.vtxo_id == input.vtxo_id)
            .ok_or(Error::MaintenanceExecutionFailed)?;
        if record.state != FederationBarkVtxoState::Reserved
            || record.reservation_action_id != Some(plan.action_id)
            || record.locator != input.locator
            || record.amount != input.amount
        {
            return Err(Error::MaintenanceExecutionFailed);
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
    let output = plan.output().ok_or(Error::MaintenanceExecutionFailed)?;
    let mut output_amount = cdk_common::Amount::ZERO;
    for vtxo in &evidence.output_vtxos {
        let encoded = vtxo.serialize();
        let artifact = bark_artifact(FederationBarkArtifactKind::Vtxo, encoded)?;
        let amount = cdk_common::Amount::from(vtxo.amount().to_sat());
        output_amount = output_amount
            .checked_add(amount)
            .ok_or(Error::MaintenanceExecutionFailed)?;
        transitions.push(FederationBarkVtxoTransition {
            vtxo_id: FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes())
                .map_err(|_| Error::MaintenanceExecutionFailed)?,
            locator: output.locator,
            amount,
            expiry_height: vtxo.expiry_height(),
            previous_state: None,
            new_state: FederationBarkVtxoState::Spendable,
            artifact_hash: artifact.hash,
        });
        artifacts.push(artifact);
    }
    if output_amount != output.amount {
        return Err(Error::MaintenanceExecutionFailed);
    }
    let result = bark_artifact(
        FederationBarkArtifactKind::ArkResult,
        refresh_result_bytes(evidence)?,
    )?;
    let result_hash = result.hash;
    artifacts.push(result);
    artifacts.sort();
    artifacts.dedup();
    transitions.sort();
    Ok(FederationBarkActionTransition {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id: plan.action_id,
        quote: None,
        phase: FederationBarkSemanticPhase::RefreshCompleted,
        actor,
        plan_operation_id: accepted_plan.operation_id,
        predecessor_operation_id: custody_attempt.entry.operation_id,
        payment_hash: None,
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

fn refresh_result_bytes(evidence: &FederationRefreshEvidence) -> Result<Vec<u8>, Error> {
    let mut bytes = b"cdk/bark/refresh-result/v1".to_vec();
    bytes.extend_from_slice(&evidence.action_id.to_bytes());
    bytes.extend_from_slice(&evidence.request_commitment.to_bytes());
    bytes.extend_from_slice(
        &u32::try_from(evidence.input_vtxo_ids.len())
            .map_err(|_| Error::MaintenanceExecutionFailed)?
            .to_be_bytes(),
    );
    for vtxo_id in &evidence.input_vtxo_ids {
        bytes.extend_from_slice(&vtxo_id.to_bytes());
    }
    bytes.extend_from_slice(&evidence.funding_txid.to_byte_array());
    append_vtxos(
        &mut bytes,
        &evidence.output_vtxos,
        Error::MaintenanceExecutionFailed,
    )?;
    Ok(bytes)
}

pub(in crate::runtime) fn refresh_evidence_from_transition(
    plan: &FederationBarkActionPlan,
    transition: &FederationBarkActionTransition,
) -> Result<FederationRefreshEvidence, Error> {
    let err = Error::MaintenanceReconciliationFailed;
    let result = transition
        .artifacts
        .iter()
        .filter(|artifact| artifact.kind == FederationBarkArtifactKind::ArkResult)
        .collect::<Vec<_>>();
    if result.len() != 1
        || result[0].hash != transition.result_hash
        || bark_digest(&result[0].bytes)? != result[0].hash
    {
        return Err(err);
    }
    let mut bytes = result[0].bytes.as_slice();
    take_bytes(&mut bytes, b"cdk/bark/refresh-result/v1".len())
        .filter(|domain| *domain == b"cdk/bark/refresh-result/v1")
        .ok_or(err)?;
    let action_id = take_array::<32>(&mut bytes, err)?;
    let request_commitment = take_array::<32>(&mut bytes, err)?;
    let input_count = u32::from_be_bytes(take_array::<4>(&mut bytes, err)?);
    let input_vtxo_ids = (0..input_count)
        .map(|_| {
            let id = take_array::<36>(&mut bytes, err)?;
            bark::ark::VtxoId::from_slice(&id).map_err(|_| err)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let funding_txid = bitcoin::Txid::from_byte_array(take_array::<32>(&mut bytes, err)?);
    let output_count = u32::from_be_bytes(take_array::<4>(&mut bytes, err)?);
    let output_vtxos = (0..output_count)
        .map(|_| {
            let encoded = take_bounded(&mut bytes, err)?;
            bark::ark::vtxo::Vtxo::deserialize(encoded).map_err(|_| err)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let expected_commitment = FederationBarkOperation::ActionPlan(plan.clone())
        .commitment()
        .map_err(|_| err)?;
    let expected_inputs = plan
        .inputs
        .iter()
        .map(|input| input.vtxo_id.to_bytes())
        .collect::<Vec<_>>();
    if !bytes.is_empty()
        || action_id != plan.action_id.to_bytes()
        || request_commitment != expected_commitment.to_bytes()
        || input_vtxo_ids
            .iter()
            .map(|vtxo_id| vtxo_id.to_bytes())
            .collect::<Vec<_>>()
            != expected_inputs
        || output_vtxos.is_empty()
    {
        return Err(err);
    }
    Ok(FederationRefreshEvidence {
        action_id: FederationActionId::from_bytes(action_id).map_err(|_| err)?,
        request_commitment: FederationRequestCommitment::from_bytes(request_commitment)
            .map_err(|_| err)?,
        input_vtxo_ids,
        funding_txid,
        output_vtxos,
    })
}

pub(in crate::runtime) fn exit_transition(
    actor: MemberId,
    plan_entry: &FederationJournalEntry,
    predecessor_operation_id: FederationOperationId,
    plan: &FederationBarkActionPlan,
    projection: &FederationBarkProjectionSnapshot,
    evidence: &FederationExitEvidence,
    authorization: ExitTransitionAuthorization<'_>,
) -> Result<FederationBarkActionTransition, Error> {
    let plan_commitment = FederationBarkOperation::ActionPlan(plan.clone())
        .commitment()
        .map_err(|_| Error::MaintenanceExecutionFailed)?;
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
    let valid_phase = match authorization.phase {
        FederationBarkSemanticPhase::ExitRegistered => {
            evidence.phase == FederationExitPhase::Registered
        }
        FederationBarkSemanticPhase::ExitPublished => {
            matches!(
                evidence.phase,
                FederationExitPhase::DrainPublished | FederationExitPhase::Confirmed
            ) && evidence.drain_transaction.is_some()
        }
        FederationBarkSemanticPhase::ExitConfirmed => {
            evidence.phase == FederationExitPhase::Confirmed
                && evidence.drain_transaction.is_some()
                && evidence.confirmed_in.is_some()
        }
        _ => false,
    };
    if !valid_phase
        || evidence.action_id.to_bytes() != plan.action_id.to_bytes()
        || evidence.request_commitment.to_bytes() != plan_commitment.to_bytes()
        || evidence_inputs != expected_inputs
        || evidence.exit_transactions.is_empty()
    {
        return Err(Error::MaintenanceExecutionFailed);
    }
    let mut artifacts = Vec::new();
    let mut transitions = Vec::new();
    for input in &plan.inputs {
        let record = projection
            .vtxos
            .iter()
            .find(|record| record.vtxo_id == input.vtxo_id)
            .ok_or(Error::MaintenanceExecutionFailed)?;
        let state_pair = match authorization.phase {
            FederationBarkSemanticPhase::ExitRegistered => (
                FederationBarkVtxoState::Reserved,
                FederationBarkVtxoState::Exiting,
            ),
            FederationBarkSemanticPhase::ExitConfirmed => (
                FederationBarkVtxoState::Exiting,
                FederationBarkVtxoState::Exited,
            ),
            FederationBarkSemanticPhase::ExitPublished => continue,
            _ => return Err(Error::MaintenanceExecutionFailed),
        };
        if record.state != state_pair.0
            || record.reservation_action_id != Some(plan.action_id)
            || record.locator != input.locator
            || record.amount != input.amount
        {
            return Err(Error::MaintenanceExecutionFailed);
        }
        artifacts.push(record.artifact.clone());
        transitions.push(FederationBarkVtxoTransition {
            vtxo_id: input.vtxo_id,
            locator: input.locator,
            amount: input.amount,
            expiry_height: record.expiry_height,
            previous_state: Some(state_pair.0),
            new_state: state_pair.1,
            artifact_hash: record.artifact.hash,
        });
    }
    for transaction in evidence
        .exit_transactions
        .iter()
        .chain(evidence.drain_transaction.iter())
    {
        artifacts.push(bark_artifact(
            FederationBarkArtifactKind::Transaction,
            serialize_transaction(transaction),
        )?);
    }
    let result = bark_artifact(
        FederationBarkArtifactKind::ArkResult,
        exit_result_bytes(evidence)?,
    )?;
    let result_hash = result.hash;
    artifacts.push(result);
    artifacts.sort();
    artifacts.dedup();
    transitions.sort();
    Ok(FederationBarkActionTransition {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id: plan.action_id,
        quote: None,
        phase: authorization.phase,
        actor,
        plan_operation_id: plan_entry.operation_id,
        predecessor_operation_id,
        payment_hash: None,
        attempt: authorization.attempt,
        signer_set: authorization.signer_set.to_vec(),
        request_hash: plan_commitment,
        result_hash,
        evidence_certificate: None,
        resumed_round_attempt: None,
        external_id: plan.external_id,
        artifacts,
        vtxo_transitions: transitions,
    })
}

pub(in crate::runtime) fn exit_result_bytes(
    evidence: &FederationExitEvidence,
) -> Result<Vec<u8>, Error> {
    let mut bytes = b"cdk/bark/exit-result/v1".to_vec();
    bytes.extend_from_slice(&evidence.action_id.to_bytes());
    bytes.extend_from_slice(&evidence.request_commitment.to_bytes());
    bytes.push(exit_phase_tag(evidence.phase));
    bytes.extend_from_slice(
        &u32::try_from(evidence.input_vtxo_ids.len())
            .map_err(|_| Error::MaintenanceExecutionFailed)?
            .to_be_bytes(),
    );
    for vtxo_id in &evidence.input_vtxo_ids {
        bytes.extend_from_slice(&vtxo_id.to_bytes());
    }
    bytes.extend_from_slice(
        &u32::try_from(evidence.exit_transactions.len())
            .map_err(|_| Error::MaintenanceExecutionFailed)?
            .to_be_bytes(),
    );
    for transaction in &evidence.exit_transactions {
        append_bounded_bytes(&mut bytes, &serialize_transaction(transaction))?;
    }
    match &evidence.drain_transaction {
        Some(transaction) => {
            bytes.push(1);
            append_bounded_bytes(&mut bytes, &serialize_transaction(transaction))?;
        }
        None => bytes.push(0),
    }
    match evidence.confirmed_in {
        Some(block) => {
            bytes.push(1);
            bytes.extend_from_slice(&block.height.to_be_bytes());
            bytes.extend_from_slice(&block.hash.to_byte_array());
        }
        None => bytes.push(0),
    }
    Ok(bytes)
}

pub(in crate::runtime) fn exit_evidence_from_transition(
    plan: &FederationBarkActionPlan,
    transition: &FederationBarkActionTransition,
) -> Result<FederationExitEvidence, Error> {
    let err = Error::MaintenanceReconciliationFailed;
    let result = transition
        .artifacts
        .iter()
        .filter(|artifact| artifact.kind == FederationBarkArtifactKind::ArkResult)
        .collect::<Vec<_>>();
    if result.len() != 1
        || result[0].hash != transition.result_hash
        || bark_digest(&result[0].bytes)? != result[0].hash
    {
        return Err(err);
    }
    let mut bytes = result[0].bytes.as_slice();
    take_bytes(&mut bytes, b"cdk/bark/exit-result/v1".len())
        .filter(|domain| *domain == b"cdk/bark/exit-result/v1")
        .ok_or(err)?;
    let action_id = take_array::<32>(&mut bytes, err)?;
    let request_commitment = take_array::<32>(&mut bytes, err)?;
    let phase = take_bytes(&mut bytes, 1)
        .and_then(|tag| tag.first().copied())
        .and_then(exit_phase_from_tag)
        .ok_or(err)?;
    let input_count = u32::from_be_bytes(take_array::<4>(&mut bytes, err)?);
    let input_vtxo_ids = (0..input_count)
        .map(|_| {
            bark::ark::VtxoId::from_slice(&take_array::<36>(&mut bytes, err)?).map_err(|_| err)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let transaction_count = u32::from_be_bytes(take_array::<4>(&mut bytes, err)?);
    let exit_transactions = (0..transaction_count)
        .map(|_| {
            deserialize_transaction::<Transaction>(take_bounded(&mut bytes, err)?).map_err(|_| err)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let drain_transaction = match take_bytes(&mut bytes, 1) {
        Some([0]) => None,
        Some([1]) => Some(
            deserialize_transaction::<Transaction>(take_bounded(&mut bytes, err)?)
                .map_err(|_| err)?,
        ),
        _ => return Err(err),
    };
    match take_bytes(&mut bytes, 1) {
        Some([0]) => {}
        Some([1]) => {
            take_array::<4>(&mut bytes, err)?;
            take_array::<32>(&mut bytes, err)?;
        }
        _ => return Err(err),
    }
    let expected_commitment = FederationBarkOperation::ActionPlan(plan.clone())
        .commitment()
        .map_err(|_| err)?;
    let expected_inputs = plan
        .inputs
        .iter()
        .map(|input| input.vtxo_id.to_bytes())
        .collect::<Vec<_>>();
    if !bytes.is_empty()
        || action_id != plan.action_id.to_bytes()
        || request_commitment != expected_commitment.to_bytes()
        || input_vtxo_ids
            .iter()
            .map(|vtxo_id| vtxo_id.to_bytes())
            .collect::<Vec<_>>()
            != expected_inputs
        || exit_transactions.is_empty()
    {
        return Err(err);
    }
    Ok(FederationExitEvidence {
        action_id: FederationActionId::from_bytes(action_id).map_err(|_| err)?,
        request_commitment: FederationRequestCommitment::from_bytes(request_commitment)
            .map_err(|_| err)?,
        input_vtxo_ids,
        phase,
        tip_height: 0,
        exit_transactions,
        drain_transaction,
        confirmed_in: None,
    })
}

const fn exit_phase_tag(phase: FederationExitPhase) -> u8 {
    match phase {
        FederationExitPhase::Planned => 1,
        FederationExitPhase::Registered => 2,
        FederationExitPhase::Published => 3,
        FederationExitPhase::Claimable => 4,
        FederationExitPhase::DrainPublished => 5,
        FederationExitPhase::Confirmed => 6,
    }
}

const fn exit_phase_from_tag(tag: u8) -> Option<FederationExitPhase> {
    match tag {
        1 => Some(FederationExitPhase::Planned),
        2 => Some(FederationExitPhase::Registered),
        3 => Some(FederationExitPhase::Published),
        4 => Some(FederationExitPhase::Claimable),
        5 => Some(FederationExitPhase::DrainPublished),
        6 => Some(FederationExitPhase::Confirmed),
        _ => None,
    }
}
