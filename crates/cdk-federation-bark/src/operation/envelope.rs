//! Generic consensus-envelope wrapping and metadata verification for Bark operations.

use cdk_common::federation::canonical::canonical_json_bytes;
use cdk_common::federation::{
    FederationApplicationConflictKey, FederationApplicationOperation,
    FederationApplicationStateKey, FederationFrostApplicationId, FederationOperation, Result,
};

use super::{invalid_bark, FederationBarkOperation, FederationBarkOperationKind};

/// Namespace of Bark conflict keys inside generic application operations.
pub(super) const FEDERATION_BARK_CONFLICT_NAMESPACE: &str = "bark";

/// Return Bark's stable application identifier independent of key epoch.
pub fn federation_bark_application_id() -> Result<FederationFrostApplicationId> {
    let registration = cdk_frost::bark::application_registration_for_epoch(1)
        .map_err(|_| invalid_bark("Bark application key epoch is not registered"))?;
    FederationFrostApplicationId::from_bytes(registration.id().to_bytes())
}

fn federation_bark_application_metadata(
    operation: &FederationBarkOperation,
) -> Result<FederationApplicationOperation> {
    operation.validate()?;
    let conflict_keys = operation
        .conflict_keys()
        .into_iter()
        .map(|key| {
            FederationApplicationConflictKey::new(
                FEDERATION_BARK_CONFLICT_NAMESPACE,
                cdk_common::util::hex::encode(canonical_json_bytes(&key)?),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    FederationApplicationOperation::new(
        federation_bark_application_id()?,
        bark_operation_kind_label(operation.kind()),
        operation,
        conflict_keys,
        bark_state_keys(operation)?,
        operation.quote().map(ToOwned::to_owned),
        operation.claimed_author(),
    )
}

/// Wrap one typed Bark operation in the application-neutral consensus envelope.
pub fn federation_bark_application_operation(
    operation: FederationBarkOperation,
) -> Result<FederationOperation> {
    Ok(FederationOperation::Application(
        federation_bark_application_metadata(&operation)?,
    ))
}

/// Decode a Bark application payload and verify every generic metadata field.
pub fn validate_federation_bark_application_operation(
    application: &FederationApplicationOperation,
) -> Result<FederationBarkOperation> {
    application.validate()?;
    if application.application_id != federation_bark_application_id()? {
        return Err(invalid_bark(
            "application operation is not registered to Bark",
        ));
    }
    let operation: FederationBarkOperation = application.decode_payload()?;
    let rebuilt = federation_bark_application_metadata(&operation)?;
    if &rebuilt != application {
        return Err(invalid_bark(
            "Bark application metadata differs from its typed payload",
        ));
    }
    Ok(operation)
}

/// Decode and validate a Bark operation from its generic application envelope.
pub fn validate_federation_bark_operation(
    operation: &FederationOperation,
) -> Result<FederationBarkOperation> {
    match operation {
        FederationOperation::Application(application) => {
            validate_federation_bark_application_operation(application)
        }
        _ => Err(invalid_bark(
            "operation is not a federation application operation",
        )),
    }
}

fn bark_operation_kind_label(kind: FederationBarkOperationKind) -> &'static str {
    match kind {
        FederationBarkOperationKind::ReceiveIntent => "receive_intent",
        FederationBarkOperationKind::ReceivePrepared => "receive_prepared",
        FederationBarkOperationKind::ActionPlan => "action_plan",
        FederationBarkOperationKind::ActionTransition => "action_transition",
        FederationBarkOperationKind::MemberObservation => "member_observation",
        FederationBarkOperationKind::EvidenceCertificate => "evidence_certificate",
    }
}

fn bark_state_keys(
    operation: &FederationBarkOperation,
) -> Result<Vec<FederationApplicationStateKey>> {
    let mut keys = Vec::new();
    let mut push = |collection: &str, key: String| -> Result<()> {
        keys.push(FederationApplicationStateKey::new(collection, key)?);
        Ok(())
    };
    match operation {
        FederationBarkOperation::ReceiveIntent(intent) => {
            push("bark_action", operation.action_id().to_string())?;
            push("bark_derivation_allocation", intent.destination.to_string())?;
        }
        FederationBarkOperation::ReceivePrepared(_) => {
            push("bark_action", operation.action_id().to_string())?;
            push(
                "bark_transition",
                cdk_common::federation::FEDERATION_APPLICATION_OPERATION_ID_STATE_KEY.to_string(),
            )?;
        }
        FederationBarkOperation::ActionPlan(plan) => {
            push("bark_action", operation.action_id().to_string())?;
            push(
                "bark_transition",
                cdk_common::federation::FEDERATION_APPLICATION_OPERATION_ID_STATE_KEY.to_string(),
            )?;
            for input in &plan.inputs {
                push("bark_vtxo", input.vtxo_id.to_string())?;
                push("bark_reservation", input.vtxo_id.to_string())?;
            }
            for output in plan.outputs() {
                push("bark_derivation_allocation", output.locator.to_string())?;
            }
            if let Some(locator) = plan.revocation_locator() {
                push("bark_derivation_allocation", locator.to_string())?;
            }
        }
        FederationBarkOperation::ActionTransition(transition) => {
            push("bark_action", operation.action_id().to_string())?;
            push(
                "bark_transition",
                cdk_common::federation::FEDERATION_APPLICATION_OPERATION_ID_STATE_KEY.to_string(),
            )?;
            for vtxo in &transition.vtxo_transitions {
                push("bark_vtxo", vtxo.vtxo_id.to_string())?;
                push("bark_derivation_allocation", vtxo.locator.to_string())?;
            }
        }
        FederationBarkOperation::MemberObservation(_)
        | FederationBarkOperation::EvidenceCertificate(_) => push(
            "bark_observation",
            cdk_common::federation::FEDERATION_APPLICATION_OPERATION_ID_STATE_KEY.to_string(),
        )?,
    }
    keys.sort_by(|left, right| (&left.collection, &left.key).cmp(&(&right.collection, &right.key)));
    keys.dedup();
    Ok(keys)
}
