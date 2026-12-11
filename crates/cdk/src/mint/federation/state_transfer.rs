//! Materialized federation state: the digest rows and their frozen snapshot
//! at a scheduled checkpoint.
//!
//! One builder turns the stored rows of [`FederationMaterializedStateSource`]
//! into digest rows. The live digest, the snapshot a scheduled checkpoint
//! freezes, and the state-transfer installer's check inside its transaction
//! (`state_install`) all use it, so a transferred state is verified with
//! exactly the encoding peers signed.

use std::collections::{BTreeSet, HashMap};

use bitcoin::hashes::{sha256, Hash};
use cdk_common::database::mint::{
    DynMintDatabase, DynMintTransaction, FederationCheckpointSelector,
    FederationMaterializedStateSource, FederationMintQuoteState, FederationStoredBlindSignature,
    FederationStoredPaymentObservation, FederationStoredProof,
};
use cdk_common::error::Error;
use cdk_common::federation::{
    federation_state_rows_at_floor, load_federation_state_rows, read_federation_state_rows,
    sort_federation_state_snapshot_rows, FederatedKeyset, FederationAddressAllocationState,
    FederationChainObservationState, FederationCheckpoint, FederationCheckpointError,
    FederationError, FederationMaterializedStateKey, FederationMaterializedStateRow,
    FederationMaterializedStateSnapshot, FederationOperationId,
    FederationPaymentObservationContext, FederationSignatureShareRecord,
    FederationStateSnapshotRow, FederationStateTable, FederationTransactionState, MemberId,
};
use cdk_common::mint::{MeltPaymentRequest, MeltQuote, Operation, OperationKind};
use cdk_common::nuts::nut30::MeltQuoteOnchainFeeOption;
use cdk_common::nuts::{MeltOptions, MeltQuoteState, MintQuoteState, PaymentMethod, State};
use cdk_common::payment::PaymentIdentifier;
use cdk_common::{Amount, CurrencyUnit, Id, Proof, PublicKey};
#[cfg(feature = "federation-bark")]
use cdk_federation_bark::{federation_bark_application, FederationBarkRecoveryState};
use serde::{Deserialize, Serialize};
use tracing::instrument;
use uuid::Uuid;

use super::FederationRuntimeConfig;
use crate::mint::Mint;

pub(super) const MINT_QUOTES: &str = "mint_quotes";
pub(super) const MELT_QUOTES: &str = "melt_quotes";
pub(super) const COMPLETED_OPERATIONS: &str = "completed_operations";
pub(super) const FEDERATION_KEYSETS: &str = "federation_keysets";
pub(super) const PROOF_STATES: &str = "proof_states";
pub(super) const BLIND_SIGNATURES: &str = "blind_signatures";
pub(super) const PAYMENT_OBSERVATIONS: &str = "payment_observations";
pub(super) const FROST_ROOT_PUBLIC_CONFIG: &str = "federation_frost_root_public_config";
pub(super) const FROST_APPLICATION_CONFIG: &str = "federation_frost_application_config";
pub(super) const BARK_TABLE_PREFIX: &str = "federation_bark_";
pub(super) const PAYLOAD_JSON_FIELD: &str = "payload_json";

pub(super) fn transfer_invalid(reason: &'static str) -> Error {
    FederationError::from(FederationCheckpointError::StateTransferInvalid { reason }).into()
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CompletedOperationRowRecord {
    pub(super) federation_operation_id: FederationOperationId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) details: Option<CompletedOperationDetails>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CompletedOperationDetails {
    pub(super) kind: OperationKind,
    pub(super) total_issued: u64,
    pub(super) total_redeemed: u64,
    pub(super) fee_collected: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) completed_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) payment_method: Option<PaymentMethod>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) payment_amount: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) payment_fee: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct KeysetRowRecord {
    pub(super) operation_index: u64,
    pub(super) operation_id: FederationOperationId,
    pub(super) keyset: FederatedKeyset,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MintQuoteRowRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) amount: Option<u64>,
    pub(super) unit: CurrencyUnit,
    pub(super) request: String,
    pub(super) expiry: u64,
    pub(super) amount_paid: u64,
    pub(super) amount_issued: u64,
    pub(super) state: MintQuoteState,
    pub(super) payment_method: PaymentMethod,
    pub(super) request_lookup_id: PaymentIdentifier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pubkey: Option<PublicKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) internal_settlements: Vec<(String, u64)>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MeltQuoteRowRecord {
    pub(super) amount: u64,
    pub(super) fee_reserve: u64,
    pub(super) unit: CurrencyUnit,
    pub(super) request: MeltPaymentRequest,
    pub(super) state: MeltQuoteState,
    pub(super) payment_method: PaymentMethod,
    pub(super) expiry: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) options: Option<MeltOptions>,
    pub(super) created_time: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) extra_json: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) fee_options: Vec<MeltQuoteOnchainFeeOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) estimated_blocks: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) selected_fee_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) payment_proof: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PaymentObservationRowRecord {
    pub(super) context: FederationPaymentObservationContext,
    pub(super) quote: String,
    pub(super) operation_index: u64,
    pub(super) operation_id: FederationOperationId,
    pub(super) observer: MemberId,
    pub(super) state: String,
    pub(super) evidence_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) terminal_operation_index: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProofRowRecord {
    pub(super) state: State,
    pub(super) proof: Proof,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) quote_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) operation_kind: Option<OperationKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) operation_uuid: Option<Uuid>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BlindSignatureRowRecord {
    pub(super) amount: Amount,
    pub(super) keyset_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) quote_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) operation_id: Option<FederationOperationId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) output_index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) accepted_operation_index: Option<u64>,
}

fn encoded_row<T>(
    table: &str,
    key: impl Into<String>,
    record: &T,
) -> Result<FederationMaterializedStateRow, Error>
where
    T: Serialize + ?Sized,
{
    Ok(FederationMaterializedStateRow::new(table, key)
        .with_field(PAYLOAD_JSON_FIELD, canonical_json_field(record)?))
}

/// Where the builder reads the key-value projections from.
enum StateReader<'a> {
    Database(&'a DynMintDatabase),
    Transaction(&'a mut DynMintTransaction),
}

impl StateReader<'_> {
    /// Digest rows of one projection's stored rows at `floor`.
    async fn projection_rows<S>(
        &mut self,
        floor: u64,
    ) -> Result<Vec<FederationMaterializedStateRow>, Error>
    where
        S: FederationStateTable,
    {
        let rows = match self {
            Self::Database(db) => read_federation_state_rows::<S>(db).await?,
            Self::Transaction(tx) => load_federation_state_rows::<S>(tx).await?,
        };
        Ok(federation_state_rows_at_floor::<S>(rows, floor)?)
    }
}

impl Mint {
    /// Build the deterministic federation materialized-state snapshot of the
    /// current state, under the retention floor of the latest scheduled
    /// checkpoint (see [`Self::federation_current_materialized_state_floor`]).
    #[instrument(skip_all)]
    pub async fn federation_materialized_state_snapshot(
        &self,
    ) -> Result<FederationMaterializedStateSnapshot, Error> {
        let floor = self.federation_current_materialized_state_floor().await?;
        self.federation_materialized_state_snapshot_at(floor).await
    }

    /// The materialized-state floor of the latest scheduled checkpoint, or
    /// zero before the first one.
    pub async fn federation_current_materialized_state_floor(&self) -> Result<u64, Error> {
        let db = self.localstore();
        match db
            .get_federation_checkpoint_quorum(FederationCheckpointSelector::Latest(
                cdk_common::federation::FederationCheckpointKind::Scheduled,
            ))
            .await?
        {
            Some(quorum) => Ok(db
                .get_federation_materialized_state_floor(&quorum.checkpoint)
                .await?),
            None => Ok(0),
        }
    }

    /// Build the materialized-state snapshot a checkpoint whose retention
    /// floor is `floor` covers: terminal entities retired below `floor` are
    /// left out, whether or not this member already deleted them.
    #[instrument(skip_all)]
    pub async fn federation_materialized_state_snapshot_at(
        &self,
        floor: u64,
    ) -> Result<FederationMaterializedStateSnapshot, Error> {
        Ok(FederationMaterializedStateSnapshot::from_rows(
            self.federation_state_snapshot_rows_at(floor)
                .await?
                .into_iter()
                .map(|row| row.row),
        ))
    }

    /// The current materialized state as frozen snapshot rows, sorted, with
    /// the attachments a state transfer needs, under the retention floor of
    /// the latest scheduled checkpoint.
    #[instrument(skip_all)]
    pub async fn federation_state_snapshot_rows(
        &self,
    ) -> Result<Vec<FederationStateSnapshotRow>, Error> {
        let floor = self.federation_current_materialized_state_floor().await?;
        self.federation_state_snapshot_rows_at(floor).await
    }

    /// The current materialized state as frozen snapshot rows for a
    /// checkpoint whose retention floor is `floor`.
    #[instrument(skip_all)]
    pub async fn federation_state_snapshot_rows_at(
        &self,
        floor: u64,
    ) -> Result<Vec<FederationStateSnapshotRow>, Error> {
        let db = self.localstore();
        let source = db.get_federation_materialized_state_source().await?;
        self.state_rows_from_source(StateReader::Database(&db), source, floor)
            .await
    }

    /// The materialized-state rows `checkpoint` covers, from the current
    /// state: the checkpoint's own retention floor decides which terminal
    /// entities are left out.
    #[instrument(skip_all)]
    pub async fn federation_state_snapshot_rows_for(
        &self,
        checkpoint: &FederationCheckpoint,
    ) -> Result<Vec<FederationStateSnapshotRow>, Error> {
        let floor = self
            .localstore()
            .get_federation_materialized_state_floor(checkpoint)
            .await?;
        self.federation_state_snapshot_rows_at(floor).await
    }

    /// Rows a state-transfer install wrote, inside its transaction. Installed
    /// rows hold nothing below the transferred checkpoint's floor, so none is
    /// left out.
    pub(super) async fn state_rows_in_transaction(
        &self,
        tx: &mut DynMintTransaction,
    ) -> Result<Vec<FederationStateSnapshotRow>, Error> {
        let source = tx.get_federation_materialized_state_source().await?;
        self.state_rows_from_source(StateReader::Transaction(tx), source, 0)
            .await
    }

    async fn state_rows_from_source(
        &self,
        mut reader: StateReader<'_>,
        source: FederationMaterializedStateSource,
        floor: u64,
    ) -> Result<Vec<FederationStateSnapshotRow>, Error> {
        let member_id = self
            .federation_config()
            .map(FederationRuntimeConfig::member_id);
        let mut rows = Vec::new();
        for root in &source.frost_root_public_configs {
            rows.push(FederationStateSnapshotRow::new(
                FederationMaterializedStateRow::new(
                    FROST_ROOT_PUBLIC_CONFIG,
                    root.root_key_epoch.to_string(),
                )
                .with_field(PAYLOAD_JSON_FIELD, serde_json::to_string(root)?),
            ));
        }
        for application in &source.frost_application_configs {
            rows.push(FederationStateSnapshotRow::new(
                FederationMaterializedStateRow::new(
                    FROST_APPLICATION_CONFIG,
                    format!(
                        "{}:{}",
                        application.application_id, application.application_key_epoch
                    ),
                )
                .with_field(PAYLOAD_JSON_FIELD, serde_json::to_string(application)?),
            ));
        }
        let mut projection_rows = reader
            .projection_rows::<FederationAddressAllocationState>(floor)
            .await?;
        projection_rows.extend(
            reader
                .projection_rows::<FederationChainObservationState>(floor)
                .await?,
        );
        projection_rows.extend(
            reader
                .projection_rows::<FederationTransactionState>(floor)
                .await?,
        );
        #[cfg(feature = "federation-bark")]
        if let Some(runtime) = self.federation_config() {
            if federation_bark_application(runtime.public_config())?.is_some() {
                projection_rows.extend(bark_rows_at_floor(&source.application_rows, floor)?);
                projection_rows.extend(
                    reader
                        .projection_rows::<FederationBarkRecoveryState>(floor)
                        .await?,
                );
            }
        }
        rows.extend(
            projection_rows
                .into_iter()
                .map(FederationStateSnapshotRow::new),
        );
        rows.extend(materialized_entity_rows(&source, member_id, floor)?);
        sort_federation_state_snapshot_rows(&mut rows);
        Ok(rows)
    }
}

/// Bark projection rows a checkpoint with retention floor `floor` covers:
/// the transitions and observations of an action retired below the floor are
/// left out. The action itself stays; it guards against replays.
#[cfg(feature = "federation-bark")]
fn bark_rows_at_floor(
    rows: &[FederationMaterializedStateRow],
    floor: u64,
) -> Result<Vec<FederationMaterializedStateRow>, Error> {
    use cdk_federation_bark::{
        FederationBarkActionRecord, FederationBarkObservationRecord, FederationBarkTransitionRecord,
    };

    fn payload<T>(row: &FederationMaterializedStateRow) -> Result<T, Error>
    where
        T: serde::de::DeserializeOwned,
    {
        let json = row
            .fields
            .get(PAYLOAD_JSON_FIELD)
            .ok_or_else(|| transfer_invalid("Bark row has no payload"))?;
        serde_json::from_str(json).map_err(|_| transfer_invalid("Bark row payload does not decode"))
    }

    let mut retired = HashMap::new();
    for row in rows
        .iter()
        .filter(|row| row.table == "federation_bark_actions")
    {
        let action: FederationBarkActionRecord = payload(row)?;
        if let Some(index) = action
            .retired_operation_index()
            .filter(|index| *index < floor)
        {
            retired.insert(action.action_id, index);
        }
    }
    let mut kept = Vec::with_capacity(rows.len());
    for row in rows {
        let action_id = match row.table.as_str() {
            "federation_bark_transitions" => {
                Some(payload::<FederationBarkTransitionRecord>(row)?.action_id)
            }
            "federation_bark_observations" => Some(
                payload::<FederationBarkObservationRecord>(row)?
                    .operation
                    .action_id(),
            ),
            _ => None,
        };
        if action_id.is_none_or(|action_id| !retired.contains_key(&action_id)) {
            kept.push(row.clone());
        }
    }
    Ok(kept)
}

/// Digest rows of the mint entities named by the key registry, and of every
/// payment observation.
fn materialized_entity_rows(
    source: &FederationMaterializedStateSource,
    member_id: Option<MemberId>,
    floor: u64,
) -> Result<Vec<FederationStateSnapshotRow>, Error> {
    let mut mint_quotes = BTreeSet::new();
    let mut melt_quotes = BTreeSet::new();
    let mut completed_operations = BTreeSet::new();
    let mut proof_ys = BTreeSet::new();
    let mut blinded_messages = BTreeSet::new();
    let mut keyset_rotations = Vec::new();
    for record in &source.state_keys {
        match &record.key {
            FederationMaterializedStateKey::MintQuote { quote } => {
                mint_quotes.insert(quote.clone());
            }
            FederationMaterializedStateKey::MeltQuote { quote } => {
                melt_quotes.insert(quote.clone());
            }
            FederationMaterializedStateKey::CompletedOperation => {
                completed_operations.insert(record.operation_id);
            }
            FederationMaterializedStateKey::ProofState { y } => {
                proof_ys.insert(*y);
            }
            FederationMaterializedStateKey::BlindSignature { blinded_message } => {
                blinded_messages.insert(*blinded_message);
            }
            FederationMaterializedStateKey::KeysetRotation { keyset } => {
                keyset_rotations.push((record.operation_index, record.operation_id, keyset));
            }
            FederationMaterializedStateKey::Application { .. } => {}
        }
    }

    let mut rows = Vec::new();
    let mut operations_by_id = source
        .completed_operations
        .iter()
        .map(|operation| (*operation.id(), operation))
        .collect::<HashMap<_, _>>();
    for operation_id in completed_operations {
        let operation_uuid = operation_id.mint_operation_uuid();
        let record = CompletedOperationRowRecord {
            federation_operation_id: operation_id,
            details: operations_by_id
                .remove(&operation_uuid)
                .map(completed_operation_details),
        };
        rows.push(FederationStateSnapshotRow::new(encoded_row(
            COMPLETED_OPERATIONS,
            operation_uuid.to_string(),
            &record,
        )?));
    }

    for (operation_index, operation_id, keyset) in keyset_rotations {
        let record = KeysetRowRecord {
            operation_index,
            operation_id,
            keyset: keyset.clone(),
        };
        rows.push(FederationStateSnapshotRow::new(encoded_row(
            FEDERATION_KEYSETS,
            keyset.id.to_string(),
            &record,
        )?));
    }

    let stored_melt_quotes_index = source
        .melt_quotes
        .iter()
        .map(|quote| (quote.id.to_string(), quote))
        .collect::<HashMap<_, _>>();

    let mut stored_mint_quotes = source
        .mint_quotes
        .iter()
        .map(|quote| (quote.id.to_string(), quote))
        .collect::<HashMap<_, _>>();
    for quote in mint_quotes {
        let record = stored_mint_quotes
            .remove(&quote)
            .map(|stored| mint_quote_record(stored, &stored_melt_quotes_index));
        rows.push(FederationStateSnapshotRow::new(encoded_row(
            MINT_QUOTES,
            quote,
            &record,
        )?));
    }

    let mut stored_melt_quotes = stored_melt_quotes_index;
    for quote in melt_quotes {
        let record = stored_melt_quotes.remove(&quote).map(melt_quote_record);
        rows.push(FederationStateSnapshotRow::new(encoded_row(
            MELT_QUOTES,
            quote,
            &record,
        )?));
    }

    for stored in source.payment_observations.iter().filter(|stored| {
        stored
            .terminal_operation_index
            .is_none_or(|terminal| terminal >= floor)
    }) {
        rows.push(FederationStateSnapshotRow::with_attachment(
            payment_observation_row(stored)?,
            serde_json::to_string(&stored.record.observation)?,
        ));
    }

    let mut stored_proofs = source
        .proofs
        .iter()
        .map(|proof| (proof.y, proof))
        .collect::<HashMap<_, _>>();
    for y in proof_ys {
        let record = stored_proofs.remove(&y).map(proof_record).transpose()?;
        rows.push(FederationStateSnapshotRow::new(encoded_row(
            PROOF_STATES,
            y.to_hex(),
            &record,
        )?));
    }

    let mut stored_signatures = source
        .blind_signatures
        .iter()
        .map(|signature| (signature.blinded_message, signature))
        .collect::<HashMap<_, _>>();
    let own_shares = source
        .signature_shares
        .iter()
        .filter(|share| Some(share.member_id) == member_id)
        .map(|share| (share.blinded_secret, share))
        .collect::<HashMap<_, _>>();
    for blinded_message in blinded_messages {
        let record = stored_signatures.remove(&blinded_message).map(|stored| {
            blind_signature_record(stored, own_shares.get(&blinded_message).copied())
        });
        rows.push(FederationStateSnapshotRow::new(encoded_row(
            BLIND_SIGNATURES,
            blinded_message.to_hex(),
            &record,
        )?));
    }
    Ok(rows)
}

fn completed_operation_details(operation: &Operation) -> CompletedOperationDetails {
    CompletedOperationDetails {
        kind: operation.kind(),
        total_issued: operation.total_issued().to_u64(),
        total_redeemed: operation.total_redeemed().to_u64(),
        fee_collected: operation.fee_collected().to_u64(),
        completed_at: *operation.completed_at(),
        payment_method: operation.payment_method(),
        payment_amount: operation.payment_amount().map(|amount| amount.to_u64()),
        payment_fee: operation.payment_fee().map(|amount| amount.to_u64()),
    }
}

fn mint_quote_record(
    quote: &FederationMintQuoteState,
    melt_quotes: &HashMap<String, &MeltQuote>,
) -> MintQuoteRowRecord {
    let mut internal_settlements = quote
        .payments
        .iter()
        .filter(|(payment_id, amount)| {
            melt_quotes.get(payment_id).is_some_and(|melt_quote| {
                melt_quote.state == cdk_common::MeltQuoteState::Paid
                    && melt_quote.unit == quote.unit
                    && melt_quote.request.to_string() == quote.request
                    && melt_quote.amount().value() == *amount
            })
        })
        .cloned()
        .collect::<Vec<_>>();
    internal_settlements.sort();
    internal_settlements.dedup();

    MintQuoteRowRecord {
        amount: quote.amount.as_ref().map(|amount| amount.value()),
        unit: quote.unit.clone(),
        request: quote.request.clone(),
        expiry: quote.expiry,
        amount_paid: quote.amount_paid.value(),
        amount_issued: quote.amount_issued.value(),
        state: quote.state,
        payment_method: quote.payment_method.clone(),
        request_lookup_id: quote.request_lookup_id.clone(),
        pubkey: quote.pubkey,
        internal_settlements,
    }
}

fn melt_quote_record(quote: &MeltQuote) -> MeltQuoteRowRecord {
    MeltQuoteRowRecord {
        amount: quote.amount().value(),
        fee_reserve: quote.fee_reserve().value(),
        unit: quote.unit.clone(),
        request: quote.request.clone(),
        state: quote.state,
        payment_method: quote.payment_method.clone(),
        expiry: quote.expiry,
        options: quote.options,
        created_time: quote.created_time,
        extra_json: quote.extra_json.clone(),
        fee_options: quote.fee_options().to_vec(),
        estimated_blocks: quote.estimated_blocks,
        selected_fee_index: quote.selected_fee_index,
        payment_proof: quote.payment_proof.clone(),
    }
}

pub(super) fn payment_observation_row(
    stored: &FederationStoredPaymentObservation,
) -> Result<FederationMaterializedStateRow, Error> {
    let record = &stored.record;
    let key = format!(
        "{}:{}:{}:{}",
        record.observation.context(),
        record.observation.quote(),
        record.operation_index,
        record.operation_id
    );
    let canonical = serde_json::to_vec(&record.observation)?;
    let payload = PaymentObservationRowRecord {
        context: record.observation.context(),
        quote: record.observation.quote().to_string(),
        operation_index: record.operation_index,
        operation_id: record.operation_id,
        observer: record.observation.observer(),
        state: record.observation.state_label().to_string(),
        evidence_hash: sha256::Hash::hash(&canonical).to_string(),
        terminal_operation_index: stored.terminal_operation_index,
    };
    encoded_row(PAYMENT_OBSERVATIONS, key, &payload)
}

fn proof_record(stored: &FederationStoredProof) -> Result<ProofRowRecord, Error> {
    let operation_kind = stored
        .operation_kind
        .as_deref()
        .map(|kind| {
            kind.parse::<OperationKind>()
                .map_err(|_| transfer_invalid("stored proof has an invalid operation kind"))
        })
        .transpose()?;
    let operation_uuid = stored
        .operation_id
        .as_deref()
        .map(|id| {
            Uuid::parse_str(id)
                .map_err(|_| transfer_invalid("stored proof has an invalid operation id"))
        })
        .transpose()?;
    Ok(ProofRowRecord {
        state: stored.state,
        proof: stored.proof.clone(),
        quote_id: stored.quote_id.clone(),
        operation_kind,
        operation_uuid,
    })
}

fn blind_signature_record(
    stored: &FederationStoredBlindSignature,
    own_share: Option<&FederationSignatureShareRecord>,
) -> BlindSignatureRowRecord {
    BlindSignatureRowRecord {
        amount: stored.signature.amount,
        keyset_id: stored.signature.keyset_id,
        quote_id: stored.quote_id.clone(),
        operation_id: own_share.map(|share| share.operation_id),
        output_index: own_share.map(|share| share.output_index),
        accepted_operation_index: own_share.and_then(|share| share.accepted_operation_index),
    }
}

/// Canonical JSON of a field set once from the accepted operation, so every
/// member encodes it to the same bytes.
fn canonical_json_field<T>(value: &T) -> Result<String, Error>
where
    T: Serialize + ?Sized,
{
    let bytes = cdk_common::federation::canonical::canonical_json_bytes(value)?;
    String::from_utf8(bytes).map_err(|_| Error::Internal)
}
