//! Federation persistence implementation.

macro_rules! federation_journal_entry_select {
    ($suffix:literal) => {
        concat!(
            r#"
            SELECT
                operation_index,
                operation_id,
                envelope_json,
                conflict_keys_json,
                previous_order_digest,
                order_digest,
                consensus_evidence_json,
                rejection_json,
                status
            FROM federation_journal_entries
            "#,
            $suffix
        )
    };
}

macro_rules! federation_aleph_bft_finalized_item_select {
    ($suffix:literal) => {
        concat!(
            r#"
            SELECT
                accepted_item_index,
                session,
                unit_finalization_index,
                unit_submitting_member,
                unit_index,
                item_index_in_unit,
                operation_id,
                status,
                unit_body_hash,
                item_json
            FROM federation_aleph_bft_finalized_items
            "#,
            $suffix
        )
    };
}

mod aleph_bft;
mod application;
#[cfg(feature = "federation-bark")]
mod bark_projection;
#[cfg(feature = "federation-bark")]
mod bark_store;
mod checkpoint;
mod dkg;
mod extensions;
mod frost_wallet;
mod journal;
mod retention;
mod setup;
mod state_transfer;

mod migrations {
    include!(concat!(env!("OUT_DIR"), "/migrations_mint_federation.rs"));
}

pub(super) use migrations::MIGRATIONS;

use async_trait::async_trait;
use cdk_common::database::mint::{
    FederationAlephBftBackupMetadata, FederationApplicationDatabase,
    FederationApplicationTransaction, FederationCheckpointSelector, FederationDkgDatabase,
    FederationDkgRecord, FederationDkgTransaction, FederationFrostDkgRecord,
    FederationFrostDkgRecords, FederationFrostWalletDatabase, FederationFrostWalletTransaction,
    FederationIndexRange, FederationJournalDatabase, FederationJournalEntryKey,
    FederationJournalTransaction, FederationPaymentObservationSelection, FederationSetupDatabase,
    FederationSetupTransaction, FederationSignatureShareKey, FederationStoredPaymentObservation,
};
use cdk_common::database::Error;
use cdk_common::federation::{
    federation_state_snapshot_digest, FederationAlephBftFinalizedItem,
    FederationAlephBftOrderedOperationGroup, FederationAlephBftPendingOperationRecord,
    FederationApplicationDigest, FederationApplicationOperation, FederationApplicationState,
    FederationCheckpoint, FederationCheckpointFrontier, FederationCheckpointId,
    FederationCheckpointKind, FederationCheckpointQuorum, FederationCheckpointSignature,
    FederationConfigDigest, FederationConfigSnapshot, FederationDkgActivationRequest,
    FederationDkgCeremonyId, FederationDkgCeremonyRecord, FederationDkgMemberKeysetShare,
    FederationDkgParticipantCommitment, FederationDkgParticipantCommitmentReveal,
    FederationDkgParticipantState, FederationDkgSecretShareRequest, FederationDkgTranscriptHash,
    FederationDkgTranscriptSignatureRequest, FederationFinalizedItemDigest,
    FederationFrostApplicationConfig, FederationFrostDkgConfirmationRequest,
    FederationFrostDkgLocalState, FederationFrostDkgRound1Request, FederationFrostDkgRound2Record,
    FederationFrostRootPrivateConfig, FederationFrostRootPublicConfig, FederationFrostRootRecord,
    FederationId, FederationJournalConsensusEvidence, FederationJournalDigest,
    FederationJournalEntry, FederationJournalTip, FederationMaterializedStateDigest,
    FederationMaterializedStateKeyRecord, FederationOperationConflictKey,
    FederationOperationEnvelope, FederationOperationId, FederationOperationStatus,
    FederationPaymentObservation, FederationPaymentObservationContext,
    FederationPaymentObservationRecord, FederationRetentionFloor, FederationSetupActivation,
    FederationSetupApproval, FederationSetupCoordinatorPhase, FederationSetupEnrollment,
    FederationSetupId, FederationSetupInvitationId, FederationSetupInvitationRecord,
    FederationSetupInvitationState, FederationSetupManifest, FederationSetupProposal,
    FederationSetupRecord, FederationSetupSession, FederationSignatureShareRecord,
    FederationStateSnapshotInfo, FederationStateSnapshotRow, FederationStateTransferWindowBounds,
    MemberId, VerifiedFederationCheckpointQuorum, VerifiedFederationStateTransferWindow,
    FEDERATION_OPERATION_VALIDITY_SESSIONS,
};
use cdk_common::quote_id::QuoteId;
use cdk_common::PublicKey;
#[cfg(feature = "federation-bark")]
use cdk_federation_bark::{
    FederationBarkActionRecord, FederationBarkDerivationAllocationRecord,
    FederationBarkObservationRecord, FederationBarkOperation, FederationBarkProjectionSnapshot,
    FederationBarkReservationRecord, FederationBarkTransitionRecord, FederationBarkVtxoRecord,
    FederationBarkVtxoState,
};
use serde::de::DeserializeOwned;
use serde::Serialize;

use super::completed_operations::get_completed_operations_by_ids_inner;
use super::quotes::{get_federation_melt_quotes_inner, get_federation_mint_quote_states_inner};
use super::{SQLMintDatabase, SQLTransaction};
use crate::database::DatabaseExecutor;
use crate::pool::{DatabasePool, PooledResource};
use crate::stmt::{query, Column};
use crate::{
    column_as_binary, column_as_nullable_string, column_as_number, column_as_string, unpack_into,
};

const FEDERATION_DKG_COMMITMENT_PHASE: &str = "commitment";
const FEDERATION_DKG_REVEAL_PHASE: &str = "reveal";
const FEDERATION_FROST_DKG_ROUND1_RECORD: &str = "round1";
const FEDERATION_FROST_DKG_ROUND2_RECORD: &str = "round2";
const FEDERATION_FROST_DKG_LOCAL_ROUND1_RECORD: &str = "local_round1";
const FEDERATION_FROST_DKG_LOCAL_ROUND2_RECORD: &str = "local_round2";
const FEDERATION_FROST_DKG_ROOT_RECORD: &str = "root";
const FEDERATION_FROST_DKG_CONFIRMATION_RECORD: &str = "confirmation";
const FEDERATION_ALEPH_BFT_ACTIVE_SESSION_KEY: &str = "active";
const FEDERATION_CHECKPOINT_STATE_KEY: &str = "active";

impl<RM> SQLMintDatabase<RM>
where
    RM: DatabasePool + 'static,
{
    async fn conn(&self) -> Result<PooledResource<RM>, Error> {
        self.pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))
    }
}

fn sql_i64(label: &str, value: u64) -> Result<i64, Error> {
    i64::try_from(value).map_err(|_| Error::Internal(format!("Federation {label} exceeds SQL i64")))
}

fn optional_u64_row(row: Option<Vec<Column>>) -> Result<Option<u64>, Error> {
    match row.and_then(|row| row.into_iter().next()) {
        None | Some(Column::Null) => Ok(None),
        Some(col) => Ok(Some(column_as_number!(col))),
    }
}

fn decode_json_column<T>(column: &Column, label: &str) -> Result<T, Error>
where
    T: DeserializeOwned,
{
    serde_json::from_str(&column_as_string!(column))
        .map_err(|e| Error::Internal(format!("Invalid federation {label} JSON: {e}")))
}

fn decode_checked_row_1<K, T, FKey, FCheck>(
    row: Vec<Column>,
    label: &str,
    parse_key: FKey,
    check: FCheck,
) -> Result<T, Error>
where
    K: core::fmt::Display + PartialEq,
    T: DeserializeOwned,
    FKey: FnOnce(Column) -> Result<K, Error>,
    FCheck: FnOnce(&T) -> K,
{
    unpack_into!(let (key_col, payload_json) = row);
    let expected = parse_key(key_col)?;
    let value: T = decode_json_column(&payload_json, label)?;
    let found = check(&value);
    if found != expected {
        return Err(Error::Internal(format!(
            "Federation {label} key mismatch: expected={expected}, found={found}"
        )));
    }
    Ok(value)
}

fn decode_checked_row_2<K1, K2, T, FK1, FK2, FC1, FC2>(
    row: Vec<Column>,
    label: &str,
    parse_k1: FK1,
    parse_k2: FK2,
    check_1: FC1,
    check_2: FC2,
) -> Result<T, Error>
where
    K1: core::fmt::Display + PartialEq,
    K2: core::fmt::Display + PartialEq,
    T: DeserializeOwned,
    FK1: FnOnce(Column) -> Result<K1, Error>,
    FK2: FnOnce(Column) -> Result<K2, Error>,
    FC1: FnOnce(&T) -> K1,
    FC2: FnOnce(&T) -> K2,
{
    unpack_into!(let (k1_col, k2_col, payload_json) = row);
    let expected_1 = parse_k1(k1_col)?;
    let expected_2 = parse_k2(k2_col)?;
    let value: T = decode_json_column(&payload_json, label)?;
    let found_1 = check_1(&value);
    if found_1 != expected_1 {
        return Err(Error::Internal(format!(
            "Federation {label} primary key mismatch: expected={expected_1}, found={found_1}"
        )));
    }
    let found_2 = check_2(&value);
    if found_2 != expected_2 {
        return Err(Error::Internal(format!(
            "Federation {label} secondary key mismatch: expected={expected_2}, found={found_2}"
        )));
    }
    Ok(value)
}

fn status_from_str(status: &str) -> Result<FederationOperationStatus, Error> {
    match status {
        "accepted" => Ok(FederationOperationStatus::Accepted),
        "applied" => Ok(FederationOperationStatus::Applied),
        "rejected" => Ok(FederationOperationStatus::Rejected),
        "failed" => Ok(FederationOperationStatus::Failed),
        other => Err(Error::Internal(format!(
            "Invalid federation operation status: {other}"
        ))),
    }
}

fn optional_json<T>(column: &Column, label: &str) -> Result<Option<T>, Error>
where
    T: serde::de::DeserializeOwned,
{
    match column {
        Column::Text(value) if !value.is_empty() => serde_json::from_str(value)
            .map(Some)
            .map_err(|e| Error::Internal(format!("Invalid federation {label} JSON: {e}"))),
        Column::Text(_) | Column::Null => Ok(None),
        _ => Err(Error::Internal(format!(
            "Invalid federation {label} column type"
        ))),
    }
}

fn sql_row_to_federation_config_snapshot(
    row: Vec<Column>,
) -> Result<FederationConfigSnapshot, Error> {
    unpack_into!(let (federation_id, config_digest, config_json) = row);

    let federation_id = FederationId::from_hex(column_as_string!(&federation_id))
        .map_err(|e| Error::Internal(format!("Invalid federation id: {e}")))?;
    let config_digest = FederationConfigDigest::from_hex(column_as_string!(&config_digest))
        .map_err(|e| Error::Internal(format!("Invalid federation config digest: {e}")))?;
    let config = serde_json::from_str(&column_as_string!(&config_json))
        .map_err(|e| Error::Internal(format!("Invalid federation config JSON: {e}")))?;
    let snapshot = FederationConfigSnapshot::new(config)
        .map_err(|e| Error::Internal(format!("Invalid federation config snapshot: {e}")))?;
    if snapshot.federation_id != federation_id {
        return Err(Error::Internal(format!(
            "Federation config row id mismatch: expected={federation_id}, found={}",
            snapshot.federation_id
        )));
    }
    if snapshot.config_digest != config_digest {
        return Err(Error::Internal(format!(
            "Federation config row digest mismatch: expected={config_digest}, found={}",
            snapshot.config_digest
        )));
    }

    Ok(snapshot)
}

fn sql_row_to_federation_journal_entry(row: Vec<Column>) -> Result<FederationJournalEntry, Error> {
    unpack_into!(
        let (
            operation_index,
            operation_id,
            envelope_json,
            conflict_keys_json,
            previous_order_digest,
            order_digest,
            consensus_evidence_json,
            rejection_json,
            status
        ) = row
    );

    let index: u64 = column_as_number!(operation_index);
    let operation_id = FederationOperationId::from_hex(column_as_string!(&operation_id))
        .map_err(|e| Error::Internal(format!("Invalid federation operation id: {e}")))?;
    let envelope = serde_json::from_str(&column_as_string!(&envelope_json))
        .map_err(|e| Error::Internal(format!("Invalid federation envelope JSON: {e}")))?;
    let conflict_keys = serde_json::from_str(&column_as_string!(&conflict_keys_json))
        .map_err(|e| Error::Internal(format!("Invalid federation conflict keys JSON: {e}")))?;
    let previous_order_digest = cdk_common::federation::FederationJournalDigest::from_hex(
        column_as_string!(&previous_order_digest),
    )
    .map_err(|e| Error::Internal(format!("Invalid federation previous digest: {e}")))?;
    let order_digest =
        cdk_common::federation::FederationJournalDigest::from_hex(column_as_string!(&order_digest))
            .map_err(|e| Error::Internal(format!("Invalid federation order digest: {e}")))?;
    let consensus_evidence = optional_json::<FederationJournalConsensusEvidence>(
        &consensus_evidence_json,
        "journal consensus evidence",
    )?;
    let rejection = optional_json::<cdk_common::error::ErrorResponse>(
        &rejection_json,
        "federation operation rejection",
    )?;
    let status = status_from_str(&column_as_string!(&status))?;
    let application = FederationApplicationState::from_parts(index, status, rejection)
        .map_err(|error| Error::Internal(error.to_string()))?;

    Ok(FederationJournalEntry {
        index,
        operation_id,
        envelope,
        conflict_keys,
        previous_order_digest,
        order_digest,
        consensus_evidence,
        application,
    })
}

fn sql_row_to_federation_journal_tip(row: Vec<Column>) -> Result<FederationJournalTip, Error> {
    unpack_into!(let (operation_index, order_digest, status) = row);

    let index: u64 = column_as_number!(operation_index);
    let order_digest = FederationJournalDigest::from_hex(column_as_string!(&order_digest))
        .map_err(|e| Error::Internal(format!("Invalid federation order digest: {e}")))?;
    let status = status_from_str(&column_as_string!(&status))?;
    Ok(FederationJournalTip {
        index,
        order_digest,
        status,
    })
}

fn sql_row_to_federation_payment_observation_record(
    row: Vec<Column>,
) -> Result<FederationPaymentObservationRecord, Error> {
    unpack_into!(let (operation_id, operation_index, observation_json) = row);

    let operation_id = FederationOperationId::from_hex(column_as_string!(&operation_id))
        .map_err(|e| Error::Internal(format!("Invalid federation operation id: {e}")))?;
    let operation_index: u64 = column_as_number!(operation_index);
    let observation =
        serde_json::from_str::<FederationPaymentObservation>(&column_as_string!(&observation_json))
            .map_err(|e| {
                Error::Internal(format!("Invalid federation payment observation JSON: {e}"))
            })?;

    Ok(FederationPaymentObservationRecord {
        operation_id,
        operation_index,
        observation,
    })
}

/// Decode a payment observation row selected with its retirement column last.
fn sql_row_to_stored_payment_observation(
    mut row: Vec<Column>,
) -> Result<FederationStoredPaymentObservation, Error> {
    let terminal = row.pop().ok_or_else(|| {
        Error::Internal("payment observation row has no retirement column".to_string())
    })?;
    let terminal_operation_index = match terminal {
        Column::Null => None,
        column => Some(column_as_number!(column)),
    };
    Ok(FederationStoredPaymentObservation {
        record: sql_row_to_federation_payment_observation_record(row)?,
        terminal_operation_index,
    })
}

fn sql_row_to_federation_materialized_state_key(
    row: Vec<Column>,
) -> Result<FederationMaterializedStateKeyRecord, Error> {
    unpack_into!(
        let (state_kind, state_key, operation_index, operation_id, record_json) = row
    );
    let state_kind = column_as_string!(&state_kind);
    let state_key = column_as_string!(&state_key);
    let operation_index: u64 = column_as_number!(operation_index);
    let operation_id = FederationOperationId::from_hex(column_as_string!(&operation_id))
        .map_err(|e| Error::Internal(format!("Invalid federation operation ID: {e}")))?;
    let record = serde_json::from_str::<FederationMaterializedStateKeyRecord>(&column_as_string!(
        &record_json
    ))
    .map_err(|e| {
        Error::Internal(format!(
            "Invalid federation materialized-state key JSON: {e}"
        ))
    })?;
    if record.operation_index != operation_index
        || record.operation_id != operation_id
        || record.kind_label() != state_kind
        || record.row_key() != state_key
    {
        return Err(Error::Internal(
            "Federation materialized-state key metadata mismatch".to_string(),
        ));
    }
    Ok(record)
}

fn sql_row_to_federation_signature_share_record(
    row: Vec<Column>,
) -> Result<FederationSignatureShareRecord, Error> {
    unpack_into!(let (share_json) = row);
    serde_json::from_str::<FederationSignatureShareRecord>(&column_as_string!(&share_json))
        .map_err(|e| Error::Internal(format!("Invalid federation signature share JSON: {e}")))
}

fn sql_row_to_federation_aleph_bft_finalized_item(
    row: Vec<Column>,
) -> Result<FederationAlephBftFinalizedItem, Error> {
    unpack_into!(
        let (
            accepted_item_index,
            session,
            unit_finalization_index,
            unit_submitting_member,
            unit_index,
            item_index_in_unit,
            operation_id,
            status,
            unit_body_hash,
            item_json
        ) = row
    );

    let accepted_item_index: u64 = column_as_number!(accepted_item_index);
    let session: u64 = column_as_number!(session);
    let unit_finalization_index: u64 = column_as_number!(unit_finalization_index);
    let unit_submitting_member = sql_member_id(unit_submitting_member)?;
    let unit_index: u64 = column_as_number!(unit_index);
    let item_index_in_unit: u64 = column_as_number!(item_index_in_unit);
    let operation_id = match column_as_nullable_string!(&operation_id) {
        Some(value) => Some(
            FederationOperationId::from_hex(value)
                .map_err(|e| Error::Internal(format!("Invalid federation operation id: {e}")))?,
        ),
        None => None,
    };
    let item =
        serde_json::from_str::<FederationAlephBftFinalizedItem>(&column_as_string!(&item_json))
            .map_err(|e| {
                Error::Internal(format!(
                    "Invalid federation AlephBFT finalized item JSON: {e}"
                ))
            })?;
    if item.accepted_item_index != accepted_item_index {
        return Err(Error::Internal(format!(
            "Federation AlephBFT finalized item index mismatch: expected={accepted_item_index}, found={}",
            item.accepted_item_index
        )));
    }
    if item.session != session {
        return Err(Error::Internal(format!(
            "Federation AlephBFT finalized item session mismatch: expected={session}, found={}",
            item.session
        )));
    }
    if item.unit_finalization_index != unit_finalization_index {
        return Err(Error::Internal(format!(
            "Federation AlephBFT finalized item finalization index mismatch: expected={unit_finalization_index}, found={}",
            item.unit_finalization_index
        )));
    }
    if item.unit_submitting_member != unit_submitting_member {
        return Err(Error::Internal(format!(
            "Federation AlephBFT finalized item member mismatch: expected={unit_submitting_member}, found={}",
            item.unit_submitting_member
        )));
    }
    if item.unit_index != unit_index {
        return Err(Error::Internal(format!(
            "Federation AlephBFT finalized item unit index mismatch: expected={unit_index}, found={}",
            item.unit_index
        )));
    }
    if item.item_index_in_unit != item_index_in_unit {
        return Err(Error::Internal(format!(
            "Federation AlephBFT finalized item item index mismatch: expected={item_index_in_unit}, found={}",
            item.item_index_in_unit
        )));
    }
    if item.operation_id != operation_id {
        return Err(Error::Internal(
            "Federation AlephBFT finalized item operation id mismatch".to_string(),
        ));
    }
    let status = column_as_string!(&status);
    if item.status.as_str() != status {
        return Err(Error::Internal(format!(
            "Federation AlephBFT finalized item status mismatch: expected={status}, found={}",
            item.status.as_str()
        )));
    }
    let unit_body_hash = column_as_string!(&unit_body_hash);
    if item.unit_body_hash.to_hex() != unit_body_hash {
        return Err(Error::Internal(format!(
            "Federation AlephBFT finalized item unit body hash mismatch: expected={unit_body_hash}, found={}",
            item.unit_body_hash
        )));
    }

    Ok(item)
}

fn sql_member_id(column: Column) -> Result<MemberId, Error> {
    let member_id_raw: u64 = column_as_number!(column);
    let member_id = u16::try_from(member_id_raw).map_err(|_| {
        Error::Internal(format!(
            "Federation member id out of range: {member_id_raw}"
        ))
    })?;
    MemberId::new(member_id)
        .map_err(|e| Error::Internal(format!("Invalid federation member id: {e}")))
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredFederationAlephBftPendingEnvelope {
    pub(super) envelope: FederationOperationEnvelope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) ordered_group: Option<FederationAlephBftOrderedOperationGroup>,
}

fn sql_row_to_federation_aleph_bft_pending_operation(
    row: Vec<Column>,
) -> Result<FederationAlephBftPendingOperationRecord, Error> {
    unpack_into!(let (operation_id, session, envelope_json) = row);

    let operation_id = FederationOperationId::from_hex(column_as_string!(&operation_id))
        .map_err(|e| Error::Internal(format!("Invalid federation operation ID: {e}")))?;
    let stored: StoredFederationAlephBftPendingEnvelope =
        serde_json::from_str(&column_as_string!(&envelope_json)).map_err(|e| {
            Error::Internal(format!(
                "Invalid federation AlephBFT pending operation envelope JSON: {e}"
            ))
        })?;
    let StoredFederationAlephBftPendingEnvelope {
        envelope,
        ordered_group,
    } = stored;
    let computed_operation_id = envelope.operation_id().map_err(|e| {
        Error::Internal(format!(
            "Invalid federation AlephBFT pending operation envelope: {e}"
        ))
    })?;
    if computed_operation_id != operation_id {
        return Err(Error::Internal(format!(
            "Federation AlephBFT pending operation ID mismatch: stored {operation_id}, envelope {computed_operation_id}"
        )));
    }
    if ordered_group.as_ref().is_some_and(|group| {
        group
            .operation_ids
            .iter()
            .filter(|group_operation_id| **group_operation_id == operation_id)
            .count()
            != 1
    }) {
        return Err(Error::Internal(
            "Federation AlephBFT pending ordered group does not contain its operation exactly once"
                .to_string(),
        ));
    }

    Ok(FederationAlephBftPendingOperationRecord {
        operation_id,
        session_id: column_as_number!(session),
        envelope,
        ordered_group,
    })
}

fn is_dkg_finalization_config_update(
    existing: &FederationConfigSnapshot,
    replacement: &FederationConfigSnapshot,
) -> bool {
    if existing.federation_id != replacement.federation_id {
        return false;
    }
    if !existing.config.keysets.is_empty() || existing.config.setup_transcript.is_some() {
        return false;
    }
    if replacement.config.keysets.is_empty() || replacement.config.setup_transcript.is_none() {
        return false;
    }

    let mut stripped_replacement = replacement.config.clone();
    stripped_replacement.keysets.clear();
    stripped_replacement.setup_transcript = None;
    stripped_replacement.frost_wallet = None;
    stripped_replacement == existing.config
}

fn sql_row_to_federation_checkpoint(row: Vec<Column>) -> Result<FederationCheckpoint, Error> {
    unpack_into!(let (checkpoint_id, checkpoint_json) = row);
    let checkpoint_id = FederationCheckpointId::from_hex(column_as_string!(&checkpoint_id))
        .map_err(|e| Error::Internal(format!("Invalid federation checkpoint ID: {e}")))?;
    let checkpoint =
        serde_json::from_str::<FederationCheckpoint>(&column_as_string!(&checkpoint_json))
            .map_err(|e| Error::Internal(format!("Invalid federation checkpoint JSON: {e}")))?;
    let computed_id = checkpoint
        .id()
        .map_err(|e| Error::Internal(format!("Invalid federation checkpoint payload: {e}")))?;
    if checkpoint_id != computed_id {
        return Err(Error::Internal(format!(
            "Federation checkpoint ID mismatch: stored={checkpoint_id}, computed={computed_id}"
        )));
    }
    Ok(checkpoint)
}

fn sql_row_to_federation_checkpoint_signature(
    row: Vec<Column>,
) -> Result<FederationCheckpointSignature, Error> {
    unpack_into!(let (checkpoint_id, signer_member_id, signature_json) = row);
    let checkpoint_id = FederationCheckpointId::from_hex(column_as_string!(&checkpoint_id))
        .map_err(|e| Error::Internal(format!("Invalid federation checkpoint ID: {e}")))?;
    let signer = sql_member_id(signer_member_id)?;
    let signature =
        serde_json::from_str::<FederationCheckpointSignature>(&column_as_string!(&signature_json))
            .map_err(|e| {
                Error::Internal(format!("Invalid federation checkpoint signature JSON: {e}"))
            })?;
    if signature.checkpoint_id != checkpoint_id || signature.signer != signer {
        return Err(Error::Internal(
            "Federation checkpoint signature metadata mismatch".to_string(),
        ));
    }
    Ok(signature)
}

fn sql_row_to_federation_checkpoint_quorum(
    row: Vec<Column>,
) -> Result<FederationCheckpointQuorum, Error> {
    unpack_into!(let (checkpoint_id, quorum_json) = row);
    let checkpoint_id = FederationCheckpointId::from_hex(column_as_string!(&checkpoint_id))
        .map_err(|e| Error::Internal(format!("Invalid federation checkpoint ID: {e}")))?;
    let quorum =
        serde_json::from_str::<FederationCheckpointQuorum>(&column_as_string!(&quorum_json))
            .map_err(|e| {
                Error::Internal(format!("Invalid federation checkpoint quorum JSON: {e}"))
            })?;
    let computed_id = quorum.checkpoint.id().map_err(|e| {
        Error::Internal(format!("Invalid federation checkpoint quorum payload: {e}"))
    })?;
    if checkpoint_id != computed_id
        || quorum
            .signatures
            .iter()
            .any(|signature| signature.checkpoint_id != checkpoint_id)
    {
        return Err(Error::Internal(
            "Federation checkpoint quorum metadata mismatch".to_string(),
        ));
    }
    Ok(quorum)
}

fn sql_row_to_federation_checkpoint_frontier(
    row: Vec<Column>,
) -> Result<FederationCheckpointFrontier, Error> {
    unpack_into!(
        let (
            journal_next_index,
            journal_order_digest,
            finalized_next_item_index,
            finalized_item_digest,
            application_next_index,
            application_digest,
            trusted_checkpoint_id,
            latest_audited_checkpoint_id,
            latest_materialized_state_digest,
            materialized_state_audit_mismatch
        ) = row
    );
    let trusted_checkpoint_id = column_as_nullable_string!(&trusted_checkpoint_id)
        .map(FederationCheckpointId::from_hex)
        .transpose()
        .map_err(|e| Error::Internal(format!("Invalid trusted checkpoint ID: {e}")))?;
    let latest_audited_checkpoint_id = column_as_nullable_string!(&latest_audited_checkpoint_id)
        .map(FederationCheckpointId::from_hex)
        .transpose()
        .map_err(|e| Error::Internal(format!("Invalid audited checkpoint ID: {e}")))?;
    let latest_materialized_state_digest =
        column_as_nullable_string!(&latest_materialized_state_digest)
            .map(FederationMaterializedStateDigest::from_hex)
            .transpose()
            .map_err(|e| {
                Error::Internal(format!("Invalid materialized-state audit digest: {e}"))
            })?;
    let materialized_state_audit_mismatch: u64 =
        column_as_number!(materialized_state_audit_mismatch);
    if materialized_state_audit_mismatch > 1 {
        return Err(Error::Internal(format!(
            "Invalid materialized-state audit mismatch latch: {materialized_state_audit_mismatch}"
        )));
    }

    Ok(FederationCheckpointFrontier {
        journal_next_index: column_as_number!(journal_next_index),
        journal_order_digest: FederationJournalDigest::from_hex(column_as_string!(
            &journal_order_digest
        ))
        .map_err(|e| Error::Internal(format!("Invalid federation journal digest: {e}")))?,
        finalized_next_item_index: column_as_number!(finalized_next_item_index),
        finalized_item_digest: FederationFinalizedItemDigest::from_hex(column_as_string!(
            &finalized_item_digest
        ))
        .map_err(|e| Error::Internal(format!("Invalid finalized-item digest: {e}")))?,
        application_next_index: column_as_number!(application_next_index),
        application_digest: FederationApplicationDigest::from_hex(column_as_string!(
            &application_digest
        ))
        .map_err(|e| Error::Internal(format!("Invalid application digest: {e}")))?,
        trusted_checkpoint_id,
        latest_audited_checkpoint_id,
        latest_materialized_state_digest,
        materialized_state_audit_mismatch: materialized_state_audit_mismatch == 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_member_ids_reject_truncation() {
        for raw in [0, -1, 65_536, 65_537, i64::MAX] {
            assert!(
                sql_member_id(Column::Integer(raw)).is_err(),
                "accepted {raw}"
            );
        }
        for raw in [1, 65_535] {
            assert_eq!(
                sql_member_id(Column::Integer(raw))
                    .expect("member ID")
                    .get(),
                raw as u16
            );
        }
    }
}
