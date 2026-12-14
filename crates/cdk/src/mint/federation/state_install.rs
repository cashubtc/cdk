//! Install a scheduled checkpoint's materialized state from its frozen
//! snapshot rows (checkpoint state transfer).
//!
//! The rows are checked against the checkpoint's quorum-signed digest before
//! anything is written, written in one transaction through the same storage
//! calls the apply path uses, and checked again by recomputing the digest
//! from what was written inside that transaction.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::str::FromStr;

use cdk_common::database::mint::{
    Acquired, DynMintTransaction, FederationStoredPaymentObservation,
};
use cdk_common::error::Error;
use cdk_common::federation::{
    federation_state_snapshot_digest, sync_federation_state_indexes, FederatedKeyset,
    FederationAddressAllocationState, FederationChainObservationState, FederationCheckpointError,
    FederationCheckpointKind, FederationCheckpointQuorum, FederationError,
    FederationKeysetRotationOperation, FederationMaterializedStateDigest,
    FederationMaterializedStateKey, FederationMaterializedStateKeyRecord,
    FederationMaterializedStateRow, FederationOperationId, FederationPaymentObservation,
    FederationPaymentObservationContext, FederationPaymentObservationRecord,
    FederationSignatureShareRecord, FederationStateRows, FederationStateSnapshotRow,
    FederationStateTable, FederationStateTransferWindow, FederationTransactionState,
    VerifiedFederationCheckpointQuorum, FEDERATION_STATE_PRIMARY_NAMESPACE,
};
use cdk_common::mint::{MeltQuote, MintQuote, Operation, OperationKind};
use cdk_common::nuts::{BlindedMessage, MeltQuoteState, State};
use cdk_common::{Amount, CurrencyUnit, Id, Proof, PublicKey};
#[cfg(feature = "federation-bark")]
use cdk_federation_bark::FederationBarkRecoveryState;
use tracing::instrument;
use uuid::Uuid;

use super::state_transfer::{
    payment_observation_row, transfer_invalid, BlindSignatureRowRecord,
    CompletedOperationRowRecord, KeysetRowRecord, MeltQuoteRowRecord, MintQuoteRowRecord,
    PaymentObservationRowRecord, ProofRowRecord, BARK_TABLE_PREFIX, BLIND_SIGNATURES,
    COMPLETED_OPERATIONS, FEDERATION_KEYSETS, FROST_APPLICATION_CONFIG, FROST_ROOT_PUBLIC_CONFIG,
    MELT_QUOTES, MINT_QUOTES, PAYLOAD_JSON_FIELD, PAYMENT_OBSERVATIONS, PROOF_STATES,
};
use super::FederationRuntimeConfig;
use crate::mint::{Mint, QuoteId};

/// Maximum snapshot row count for which `commit` re-reads the full transaction
/// state into memory to double-check the materialized digest after writing.
/// Larger snapshots rely on the streaming rolling digest verified before commit
/// so memory stays bounded by page size.
const FEDERATION_STATE_INSTALL_FULL_RECHECK_MAX_ROWS: u64 = 50_000;

/// Streaming installer for a scheduled checkpoint's materialized state.
///
/// Pages are fed directly into one database transaction while updating a
/// rolling materialized-state digest so large mints can install state without
/// buffering the entire snapshot in memory.
pub struct FederationStateTransferInstaller<'a> {
    mint: &'a Mint,
    runtime: FederationRuntimeConfig,
    verified: VerifiedFederationCheckpointQuorum,
    tx: DynMintTransaction,
    base_operation_index: u64,
    base_operation_id: FederationOperationId,
    rolling_digest: FederationMaterializedStateDigest,
    last_row: Option<FederationMaterializedStateRow>,
    row_index: u64,
    blind_sig_range: Option<(u64, u64)>,
    blind_sig_digest: FederationMaterializedStateDigest,
    keysets: Vec<(u64, FederationOperationId, FederatedKeyset)>,
    operation_kinds: HashMap<FederationOperationId, OperationKind>,
    active_projection: Option<(String, FederationStateRows)>,
    synced_projections: BTreeSet<String>,
    pending_mint_quotes: HashMap<String, (Amount<CurrencyUnit>, Amount<CurrencyUnit>)>,
    mint_quote_observations: HashMap<String, Vec<FederationPaymentObservationRecord>>,
    effective: Option<FederationRuntimeConfig>,
    pass_one_finished: bool,
    pass_two_digest: FederationMaterializedStateDigest,
    pass_two_last_row: Option<FederationMaterializedStateRow>,
    pass_two_rows_seen: u64,
}

impl fmt::Debug for FederationStateTransferInstaller<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FederationStateTransferInstaller")
            .field("row_index", &self.row_index)
            .field("blind_sig_range", &self.blind_sig_range)
            .field("pass_one_finished", &self.pass_one_finished)
            .field("pass_two_rows_seen", &self.pass_two_rows_seen)
            .finish()
    }
}

struct MintQuoteInstall {
    quote: MintQuote,
    amount_paid: Amount<CurrencyUnit>,
    amount_issued: Amount<CurrencyUnit>,
    internal_settlements: Vec<(String, u64)>,
}

struct ProofInstall {
    proof: Proof,
    quote_id: Option<QuoteId>,
    operation: Operation,
}

struct BlindSignatureInstall {
    output: BlindedMessage,
    quote_id: Option<QuoteId>,
    operation_id: FederationOperationId,
    output_index: u32,
    accepted_operation_index: Option<u64>,
}

fn field<'a>(row: &'a FederationMaterializedStateRow, name: &str) -> Result<&'a str, Error> {
    row.fields
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| transfer_invalid("snapshot row lacks a field"))
}

fn decode_payload<T>(row: &FederationMaterializedStateRow) -> Result<T, Error>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_str(field(row, PAYLOAD_JSON_FIELD)?)
        .map_err(|_| transfer_invalid("snapshot row JSON payload does not decode"))
}

fn quote_id(value: &str) -> Result<QuoteId, Error> {
    QuoteId::from_str(value).map_err(|_| transfer_invalid("snapshot row has an invalid quote id"))
}

fn is_projection_namespace(table: &str) -> bool {
    table == FederationAddressAllocationState::SECONDARY_NAMESPACE
        || table == FederationChainObservationState::SECONDARY_NAMESPACE
        || table == FederationTransactionState::SECONDARY_NAMESPACE
        || is_bark_recovery_namespace(table)
}

#[cfg(feature = "federation-bark")]
fn is_bark_recovery_namespace(table: &str) -> bool {
    table == FederationBarkRecoveryState::SECONDARY_NAMESPACE
}

#[cfg(not(feature = "federation-bark"))]
fn is_bark_recovery_namespace(_table: &str) -> bool {
    false
}

fn validate_projection_rows(namespace: &str, rows: &FederationStateRows) -> Result<(), Error> {
    if namespace == FederationAddressAllocationState::SECONDARY_NAMESPACE {
        FederationAddressAllocationState::from_rows(rows)?;
    } else if namespace == FederationChainObservationState::SECONDARY_NAMESPACE {
        FederationChainObservationState::from_rows(rows)?;
    } else if namespace == FederationTransactionState::SECONDARY_NAMESPACE {
        FederationTransactionState::from_rows(rows)?;
    } else {
        #[cfg(feature = "federation-bark")]
        if namespace == FederationBarkRecoveryState::SECONDARY_NAMESPACE {
            FederationBarkRecoveryState::from_rows(rows)?;
            return Ok(());
        }
        return Err(transfer_invalid("snapshot row names an unknown projection"));
    }
    Ok(())
}

fn completed_operation(
    row: &FederationMaterializedStateRow,
) -> Result<(FederationOperationId, Option<Operation>), Error> {
    let record: CompletedOperationRowRecord = decode_payload(row)?;
    let operation_uuid = record.federation_operation_id.mint_operation_uuid();
    if row.key != operation_uuid.to_string() {
        return Err(transfer_invalid(
            "completed operation key does not match its operation",
        ));
    }
    let Some(details) = record.details else {
        return Ok((record.federation_operation_id, None));
    };
    let mut operation = Operation::new(
        operation_uuid,
        details.kind,
        Amount::from(details.total_issued),
        Amount::from(details.total_redeemed),
        Amount::from(details.fee_collected),
        details.completed_at,
        details.payment_method,
    );
    match (details.payment_amount, details.payment_fee) {
        (Some(amount), Some(fee)) => {
            operation.set_payment_details(Amount::from(amount), Amount::from(fee))
        }
        (None, None) => {}
        _ => {
            return Err(transfer_invalid(
                "completed operation has half its payment details",
            ))
        }
    }
    Ok((record.federation_operation_id, Some(operation)))
}

fn keyset(
    row: &FederationMaterializedStateRow,
) -> Result<(u64, FederationOperationId, FederatedKeyset), Error> {
    let record: KeysetRowRecord = decode_payload(row)?;
    let key_id =
        Id::from_str(&row.key).map_err(|_| transfer_invalid("keyset row has an invalid id"))?;
    if record.keyset.id != key_id {
        return Err(transfer_invalid("keyset row key does not match its id"));
    }
    Ok((record.operation_index, record.operation_id, record.keyset))
}

fn mint_quote(
    row: &FederationMaterializedStateRow,
) -> Result<(String, Option<MintQuoteInstall>), Error> {
    let Some(record): Option<MintQuoteRowRecord> = decode_payload(row)? else {
        return Ok((row.key.clone(), None));
    };
    let unit = record.unit;
    let quote = MintQuote::new(
        Some(quote_id(&row.key)?),
        record.request,
        unit.clone(),
        record
            .amount
            .map(|amount| Amount::new(amount, unit.clone())),
        record.expiry,
        record.request_lookup_id,
        record.pubkey,
        Amount::new(0, unit.clone()),
        Amount::new(0, unit.clone()),
        record.payment_method,
        // Creation time and extra fields can differ on the member that
        // created the quote, so they are not part of the signed state.
        0,
        0,
        Vec::new(),
        Vec::new(),
        None,
    );
    Ok((
        row.key.clone(),
        Some(MintQuoteInstall {
            quote,
            amount_paid: Amount::new(record.amount_paid, unit.clone()),
            amount_issued: Amount::new(record.amount_issued, unit),
            internal_settlements: record.internal_settlements,
        }),
    ))
}

fn melt_quote(row: &FederationMaterializedStateRow) -> Result<(String, Option<MeltQuote>), Error> {
    let Some(record): Option<MeltQuoteRowRecord> = decode_payload(row)? else {
        return Ok((row.key.clone(), None));
    };
    if record.state == MeltQuoteState::Pending {
        return Err(transfer_invalid(
            "snapshot holds an in-flight melt, which a state transfer cannot install yet",
        ));
    }
    let quote = MeltQuote::from_db(
        quote_id(&row.key)?,
        record.unit,
        record.request,
        record.amount,
        record.fee_reserve,
        record.state,
        record.expiry,
        record.payment_proof,
        // The paying member's processor rewrites the lookup id, so it is not
        // part of the signed state.
        None,
        record.options,
        record.created_time,
        None,
        record.payment_method,
        record.extra_json,
        record.estimated_blocks,
        record.fee_options,
        record.selected_fee_index,
    )?;
    Ok((row.key.clone(), Some(quote)))
}

fn payment_observation(
    snapshot_row: &FederationStateSnapshotRow,
) -> Result<FederationStoredPaymentObservation, Error> {
    let attachment = snapshot_row
        .attachment
        .as_deref()
        .ok_or_else(|| transfer_invalid("payment observation row has no observation"))?;
    let observation: FederationPaymentObservation = serde_json::from_str(attachment)
        .map_err(|_| transfer_invalid("payment observation attachment does not decode"))?;
    let record: PaymentObservationRowRecord = decode_payload(&snapshot_row.row)?;
    let stored = FederationStoredPaymentObservation {
        record: FederationPaymentObservationRecord {
            operation_id: record.operation_id,
            operation_index: record.operation_index,
            observation,
        },
        terminal_operation_index: record.terminal_operation_index,
    };
    // Re-encoding checks the attachment against the row's evidence hash and
    // every other field the row carries.
    if payment_observation_row(&stored)? != snapshot_row.row {
        return Err(transfer_invalid(
            "payment observation attachment does not match its row",
        ));
    }
    Ok(stored)
}

fn proof(row: &FederationMaterializedStateRow) -> Result<(PublicKey, Option<ProofInstall>), Error> {
    let y = PublicKey::from_hex(&row.key)
        .map_err(|_| transfer_invalid("proof row has an invalid Y"))?;
    let Some(record): Option<ProofRowRecord> = decode_payload(row)? else {
        return Ok((y, None));
    };
    if record.state != State::Spent {
        return Err(transfer_invalid(
            "snapshot holds a proof that is not spent, which a state transfer cannot install yet",
        ));
    }
    if record.proof.y()? != y {
        return Err(transfer_invalid("proof row key is not the proof's Y"));
    }
    let operation_uuid = record
        .operation_uuid
        .ok_or_else(|| transfer_invalid("proof row has an invalid operation"))?;
    let operation_kind = record
        .operation_kind
        .ok_or_else(|| transfer_invalid("proof row has an invalid operation kind"))?;
    let operation = Operation::new(
        operation_uuid,
        operation_kind,
        Amount::ZERO,
        Amount::ZERO,
        Amount::ZERO,
        None,
        None,
    );
    Ok((
        y,
        Some(ProofInstall {
            proof: record.proof,
            quote_id: record.quote_id.map(|quote| quote_id(&quote)).transpose()?,
            operation,
        }),
    ))
}

fn blind_signature(
    row: &FederationMaterializedStateRow,
) -> Result<(PublicKey, Option<BlindSignatureInstall>), Error> {
    let blinded_message = PublicKey::from_hex(&row.key)
        .map_err(|_| transfer_invalid("blind signature row has an invalid blinded message"))?;
    let Some(record): Option<BlindSignatureRowRecord> = decode_payload(row)? else {
        return Ok((blinded_message, None));
    };
    let operation_id = record
        .operation_id
        .ok_or_else(|| transfer_invalid("blind signature row lacks operation id"))?;
    let output_index = record
        .output_index
        .ok_or_else(|| transfer_invalid("blind signature row lacks output index"))?;
    Ok((
        blinded_message,
        Some(BlindSignatureInstall {
            output: BlindedMessage::new(record.amount, record.keyset_id, blinded_message),
            quote_id: record.quote_id.map(|quote| quote_id(&quote)).transpose()?,
            operation_id,
            output_index,
            accepted_operation_index: record.accepted_operation_index,
        }),
    ))
}

impl<'a> FederationStateTransferInstaller<'a> {
    fn base_key(
        &self,
        key: FederationMaterializedStateKey,
    ) -> FederationMaterializedStateKeyRecord {
        FederationMaterializedStateKeyRecord {
            operation_index: self.base_operation_index,
            operation_id: self.base_operation_id,
            key,
        }
    }

    async fn flush_active_projection(&mut self) -> Result<(), Error> {
        let Some((namespace, rows)) = self.active_projection.take() else {
            return Ok(());
        };
        validate_projection_rows(&namespace, &rows)?;
        for (key, value) in &rows {
            self.tx
                .kv_write(FEDERATION_STATE_PRIMARY_NAMESPACE, &namespace, key, value)
                .await?;
        }
        if namespace == FederationAddressAllocationState::SECONDARY_NAMESPACE {
            sync_federation_state_indexes::<FederationAddressAllocationState>(&mut self.tx, &rows)
                .await?;
        } else if namespace == FederationChainObservationState::SECONDARY_NAMESPACE {
            sync_federation_state_indexes::<FederationChainObservationState>(&mut self.tx, &rows)
                .await?;
        } else if namespace == FederationTransactionState::SECONDARY_NAMESPACE {
            sync_federation_state_indexes::<FederationTransactionState>(&mut self.tx, &rows)
                .await?;
        }
        self.synced_projections.insert(namespace);
        Ok(())
    }

    /// Stream one sorted page of snapshot rows directly into the uncommitted
    /// install transaction during Pass 1.
    pub async fn push_snapshot_page(
        &mut self,
        rows: &[FederationStateSnapshotRow],
    ) -> Result<(), Error> {
        if self.pass_one_finished {
            return Err(transfer_invalid(
                "snapshot pass one already finished before page push",
            ));
        }

        let mut page_state_keys = Vec::new();
        let mut page_application_rows = Vec::new();
        let mut page_proof_groups: BTreeMap<(Uuid, Option<String>), (Operation, Vec<Proof>)> =
            BTreeMap::new();

        for snapshot_row in rows {
            let row = &snapshot_row.row;
            if let Some(last) = &self.last_row {
                if last >= row {
                    return Err(transfer_invalid("snapshot rows are not strictly sorted"));
                }
            }
            if snapshot_row.attachment.is_some() && row.table != PAYMENT_OBSERVATIONS {
                return Err(transfer_invalid(
                    "only payment observations carry attachments",
                ));
            }
            self.rolling_digest = self.rolling_digest.append_materialized_row(row)?;
            self.last_row = Some(row.clone());

            if self
                .active_projection
                .as_ref()
                .is_some_and(|(ns, _)| ns != &row.table)
            {
                self.flush_active_projection().await?;
            }

            let current_index = self.row_index;
            self.row_index = self
                .row_index
                .checked_add(1)
                .ok_or_else(|| transfer_invalid("snapshot row count exceeds u64"))?;

            match row.table.as_str() {
                BLIND_SIGNATURES => {
                    let (blinded_message, install) = blind_signature(row)?;
                    self.blind_sig_digest = self.blind_sig_digest.append_materialized_row(row)?;
                    self.blind_sig_range = Some(match self.blind_sig_range {
                        Some((start, _)) => (start, current_index + 1),
                        None => (current_index, current_index + 1),
                    });
                    page_state_keys.push(match install {
                        Some(install) => FederationMaterializedStateKeyRecord {
                            operation_index: install
                                .accepted_operation_index
                                .unwrap_or(self.base_operation_index),
                            operation_id: install.operation_id,
                            key: FederationMaterializedStateKey::BlindSignature { blinded_message },
                        },
                        None => self.base_key(FederationMaterializedStateKey::BlindSignature {
                            blinded_message,
                        }),
                    });
                }
                FROST_ROOT_PUBLIC_CONFIG => {
                    let config = decode_payload(row)?;
                    self.tx
                        .add_federation_frost_root_public_config(&config)
                        .await?;
                }
                FROST_APPLICATION_CONFIG => {
                    let config = decode_payload(row)?;
                    self.tx
                        .add_federation_frost_application_config(&config)
                        .await?;
                }
                table if is_projection_namespace(table) => {
                    let (_, projection_rows) = self
                        .active_projection
                        .get_or_insert_with(|| (table.to_string(), FederationStateRows::new()));
                    projection_rows
                        .insert(row.key.clone(), field(row, "record")?.as_bytes().to_vec());
                }
                table if table.starts_with(BARK_TABLE_PREFIX) => {
                    page_application_rows.push(row.clone());
                }
                COMPLETED_OPERATIONS => {
                    let (operation_id, operation) = completed_operation(row)?;
                    if let Some(operation) = operation {
                        self.tx
                            .add_completed_operation(&operation, &HashMap::new())
                            .await?;
                        self.operation_kinds.insert(operation_id, operation.kind());
                    }
                    page_state_keys.push(FederationMaterializedStateKeyRecord {
                        operation_index: self.base_operation_index,
                        operation_id,
                        key: FederationMaterializedStateKey::CompletedOperation,
                    });
                }
                FEDERATION_KEYSETS => {
                    let (operation_index, operation_id, keyset) = keyset(row)?;
                    page_state_keys.push(FederationMaterializedStateKeyRecord {
                        operation_index,
                        operation_id,
                        key: FederationMaterializedStateKey::KeysetRotation {
                            keyset: keyset.clone(),
                        },
                    });
                    self.keysets.push((operation_index, operation_id, keyset));
                }
                MELT_QUOTES => {
                    let (quote, install) = melt_quote(row)?;
                    if let Some(install) = install {
                        self.tx.add_melt_quote(install).await?;
                    }
                    page_state_keys
                        .push(self.base_key(FederationMaterializedStateKey::MeltQuote { quote }));
                }
                MINT_QUOTES => {
                    let (quote, install) = mint_quote(row)?;
                    if let Some(install) = install {
                        let mut stored = Acquired::from(install.quote.clone());
                        self.tx.add_mint_quote(install.quote).await?;
                        if !install.internal_settlements.is_empty() {
                            let unit = stored.unit.clone();
                            for (payment_id, amount) in &install.internal_settlements {
                                stored.add_payment(
                                    Amount::new(*amount, unit.clone()),
                                    payment_id.clone(),
                                    Some(0),
                                )?;
                            }
                            self.tx.update_mint_quote(&mut stored).await?;
                        }
                        if install.amount_paid.value() > 0 || install.amount_issued.value() > 0 {
                            self.pending_mint_quotes.insert(
                                quote.clone(),
                                (install.amount_paid, install.amount_issued),
                            );
                        }
                    }
                    page_state_keys
                        .push(self.base_key(FederationMaterializedStateKey::MintQuote { quote }));
                }
                PAYMENT_OBSERVATIONS => {
                    let stored = payment_observation(snapshot_row)?;
                    self.tx
                        .add_federation_payment_observation(
                            &stored.record,
                            stored.terminal_operation_index,
                        )
                        .await?;
                    if stored.record.observation.context()
                        == FederationPaymentObservationContext::MintQuote
                    {
                        self.mint_quote_observations
                            .entry(stored.record.observation.quote().to_string())
                            .or_default()
                            .push(stored.record);
                    }
                }
                PROOF_STATES => {
                    let (y, install) = proof(row)?;
                    if let Some(install) = install {
                        page_proof_groups
                            .entry((
                                *install.operation.id(),
                                install.quote_id.as_ref().map(ToString::to_string),
                            ))
                            .or_insert_with(|| {
                                (
                                    Operation::new(
                                        *install.operation.id(),
                                        install.operation.kind(),
                                        Amount::ZERO,
                                        Amount::ZERO,
                                        Amount::ZERO,
                                        None,
                                        None,
                                    ),
                                    Vec::new(),
                                )
                            })
                            .1
                            .push(install.proof);
                    }
                    page_state_keys
                        .push(self.base_key(FederationMaterializedStateKey::ProofState { y }));
                }
                _ => return Err(transfer_invalid("snapshot row names an unknown table")),
            }
        }

        if !page_application_rows.is_empty() {
            self.tx
                .install_federation_application_rows(&page_application_rows)
                .await?;
        }
        for ((_, quote), (operation, proofs)) in page_proof_groups {
            let quote = quote.map(|quote| quote_id(&quote)).transpose()?;
            let mut stored = self.tx.add_proofs(proofs, quote, &operation).await?;
            Mint::update_proofs_state(&mut self.tx, &mut stored, State::Spent).await?;
        }
        if !page_state_keys.is_empty() {
            self.tx
                .add_federation_materialized_state_keys(&page_state_keys)
                .await?;
        }

        Ok(())
    }

    /// Verify the rolling digest over all Pass 1 rows, reconcile mint-quote
    /// payment observations, and return the `[start, end)` row range of
    /// `blind_signatures` rows that require Pass 2 signing (if any).
    pub async fn finish_snapshot_pass_one(&mut self) -> Result<Option<(u64, u64)>, Error> {
        if self.pass_one_finished {
            return Err(transfer_invalid("snapshot pass one already finished"));
        }
        self.flush_active_projection().await?;
        let empty_rows = FederationStateRows::new();
        if !self
            .synced_projections
            .contains(FederationAddressAllocationState::SECONDARY_NAMESPACE)
        {
            sync_federation_state_indexes::<FederationAddressAllocationState>(
                &mut self.tx,
                &empty_rows,
            )
            .await?;
        }
        if !self
            .synced_projections
            .contains(FederationChainObservationState::SECONDARY_NAMESPACE)
        {
            sync_federation_state_indexes::<FederationChainObservationState>(
                &mut self.tx,
                &empty_rows,
            )
            .await?;
        }
        if !self
            .synced_projections
            .contains(FederationTransactionState::SECONDARY_NAMESPACE)
        {
            sync_federation_state_indexes::<FederationTransactionState>(&mut self.tx, &empty_rows)
                .await?;
        }

        let checkpoint = self.verified.checkpoint();
        if self.rolling_digest != checkpoint.materialized_state_digest {
            return Err(FederationError::from(
                FederationCheckpointError::StateTransferDigestMismatch {
                    expected: checkpoint.materialized_state_digest,
                    found: self.rolling_digest,
                },
            )
            .into());
        }

        // Reconcile mint quotes after all payment observations have been written.
        let pending_quotes = std::mem::take(&mut self.pending_mint_quotes);
        let mut all_observations = std::mem::take(&mut self.mint_quote_observations);
        let checkpoint_journal_next_index = checkpoint.journal_next_index;
        for (quote_key, (amount_paid, amount_issued)) in pending_quotes {
            let parsed_id = quote_id(&quote_key)?;
            let mut stored =
                self.tx.get_mint_quote(&parsed_id).await?.ok_or_else(|| {
                    transfer_invalid("installed mint quote missing in transaction")
                })?;
            let observations = all_observations.remove(&quote_key).unwrap_or_default();
            self.mint
                .apply_mint_payment_observations_to_quote(
                    &mut self.tx,
                    &mut stored,
                    &observations,
                    Some(checkpoint_journal_next_index),
                )
                .await?;
            if amount_paid > stored.amount_paid() {
                let unrecorded = amount_paid
                    .checked_sub(&stored.amount_paid())
                    .map_err(|_| Error::AmountOverflow)?;
                stored.add_payment(
                    unrecorded,
                    format!("federation:state-transfer:{quote_key}"),
                    Some(0),
                )?;
                self.tx.update_mint_quote(&mut stored).await?;
            }
            if amount_issued.value() > 0 {
                stored.add_issuance(amount_issued)?;
                self.tx.update_mint_quote(&mut stored).await?;
            }
        }
        // Apply any observations for zero-balance quotes (if any exist) so their
        // payment state matches the apply path.
        for (quote_key, observations) in all_observations {
            let parsed_id = quote_id(&quote_key)?;
            if let Some(mut stored) = self.tx.get_mint_quote(&parsed_id).await? {
                self.mint
                    .apply_mint_payment_observations_to_quote(
                        &mut self.tx,
                        &mut stored,
                        &observations,
                        Some(checkpoint_journal_next_index),
                    )
                    .await?;
            }
        }

        self.effective = Some(effective_config_with_rotations(
            &self.runtime,
            &self.keysets,
        )?);
        self.pass_one_finished = true;
        Ok(self.blind_sig_range)
    }

    /// Stream one sorted page of `blind_signatures` rows during Pass 2,
    /// computing this member's signature shares with the rotated keyset config.
    pub async fn push_blind_signatures_page(
        &mut self,
        rows: &[FederationStateSnapshotRow],
    ) -> Result<(), Error> {
        if !self.pass_one_finished {
            return Err(transfer_invalid(
                "snapshot pass one must finish before blind signature pass two",
            ));
        }
        let Some((start, end)) = self.blind_sig_range else {
            if rows.is_empty() {
                return Ok(());
            }
            return Err(transfer_invalid(
                "unexpected blind signatures page for snapshot with no blind signatures",
            ));
        };
        let effective = self
            .effective
            .as_ref()
            .ok_or_else(|| transfer_invalid("effective federation config missing in pass two"))?;

        let mut signature_groups: BTreeMap<
            (FederationOperationId, Option<String>),
            Vec<BlindSignatureInstall>,
        > = BTreeMap::new();

        for snapshot_row in rows {
            let row = &snapshot_row.row;
            if row.table != BLIND_SIGNATURES {
                return Err(transfer_invalid(
                    "pass two received a non-blind-signature row",
                ));
            }
            if snapshot_row.attachment.is_some() {
                return Err(transfer_invalid(
                    "only payment observations carry attachments",
                ));
            }
            if let Some(last) = &self.pass_two_last_row {
                if last >= row {
                    return Err(transfer_invalid(
                        "pass two blind signature rows are not strictly sorted",
                    ));
                }
            }
            self.pass_two_digest = self.pass_two_digest.append_materialized_row(row)?;
            self.pass_two_last_row = Some(row.clone());
            self.pass_two_rows_seen = self
                .pass_two_rows_seen
                .checked_add(1)
                .ok_or_else(|| transfer_invalid("pass two row count overflow"))?;
            if self.pass_two_rows_seen > end - start {
                return Err(transfer_invalid(
                    "pass two received more blind signature rows than pass one",
                ));
            }

            let (_, install) = blind_signature(row)?;
            if let Some(install) = install {
                signature_groups
                    .entry((
                        install.operation_id,
                        install.quote_id.as_ref().map(ToString::to_string),
                    ))
                    .or_default()
                    .push(install);
            }
        }

        for ((operation_id, quote), mut outputs) in signature_groups {
            outputs.sort_by_key(|install| install.output_index);
            let kind = self
                .operation_kinds
                .get(&operation_id)
                .copied()
                .ok_or_else(|| transfer_invalid("signed output names no completed operation"))?;
            let operation = Operation::new(
                operation_id.mint_operation_uuid(),
                kind,
                Amount::ZERO,
                Amount::ZERO,
                Amount::ZERO,
                None,
                None,
            );
            let mut records = Vec::with_capacity(outputs.len());
            for install in &outputs {
                let share_set = effective
                    .private_config()
                    .sign_transferred_blinded_messages(
                        effective.public_config(),
                        operation_id,
                        std::slice::from_ref(&install.output),
                    )?;
                let share = share_set
                    .shares
                    .into_iter()
                    .next()
                    .ok_or_else(|| transfer_invalid("signing an output produced no share"))?;
                records.push(FederationSignatureShareRecord {
                    operation_id,
                    accepted_operation_index: install.accepted_operation_index,
                    consensus_evidence: None,
                    output_index: install.output_index,
                    member_id: share.member_id,
                    keyset_id: share.keyset_id,
                    amount: share.amount,
                    blinded_secret: share.blinded_secret,
                    share: share.share,
                });
            }
            self.tx.add_federation_signature_shares(&records).await?;
            let quote = quote.map(|quote| quote_id(&quote)).transpose()?;
            let blinded_messages = outputs
                .iter()
                .map(|install| install.output.clone())
                .collect::<Vec<_>>();
            let signatures = records
                .into_iter()
                .map(super::federation_signature_share_to_blind_signature)
                .collect::<Vec<_>>();
            self.tx
                .add_blinded_messages(quote.as_ref(), &blinded_messages, &operation)
                .await?;
            self.tx
                .add_blind_signatures(
                    &blinded_messages
                        .iter()
                        .map(|output| output.blinded_secret)
                        .collect::<Vec<_>>(),
                    &signatures,
                    quote,
                )
                .await?;
        }

        Ok(())
    }

    /// Verify Pass 2 consistency (if applicable), install the validity window
    /// and checkpoint frontier, and commit the transaction.
    pub async fn commit(mut self, window: FederationStateTransferWindow) -> Result<(), Error> {
        let outcome = async {
            if !self.pass_one_finished {
                return Err(transfer_invalid(
                    "snapshot pass one must finish before committing state transfer",
                ));
            }
            if let Some((start, end)) = self.blind_sig_range {
                if self.pass_two_rows_seen != end - start
                    || self.pass_two_digest != self.blind_sig_digest
                {
                    return Err(transfer_invalid(
                        "pass two blind signature rows did not match pass one digest",
                    ));
                }
            }
            let checkpoint = self.verified.checkpoint();
            let verified_window = window.verify(checkpoint)?;

            if self.row_index <= FEDERATION_STATE_INSTALL_FULL_RECHECK_MAX_ROWS {
                let installed = self.mint.state_rows_in_transaction(&mut self.tx).await?;
                let installed_digest = federation_state_snapshot_digest(&installed)?;
                if installed_digest != checkpoint.materialized_state_digest {
                    return Err(Error::from(FederationError::from(
                        FederationCheckpointError::StateTransferDigestMismatch {
                            expected: checkpoint.materialized_state_digest,
                            found: installed_digest,
                        },
                    )));
                }
            }
            self.tx
                .install_federation_state_transfer_frontier(&self.verified, &verified_window)
                .await?;
            Ok(())
        }
        .await;

        match outcome {
            Ok(()) => self.tx.commit().await?,
            Err(error) => {
                self.tx.rollback().await?;
                return Err(error);
            }
        }
        let checkpoint = self.verified.checkpoint();
        let checkpoint_id = checkpoint.id()?;
        self.mint.rebuild_effective_federation_config(true).await?;
        tracing::info!(
            checkpoint = %checkpoint_id,
            journal_next_index = checkpoint.journal_next_index,
            rows = self.row_index,
            "Installed federation state transfer"
        );
        Ok(())
    }

    /// Roll back the uncommitted state-transfer transaction on failure.
    pub async fn abort(self) -> Result<(), Error> {
        self.tx.rollback().await?;
        Ok(())
    }
}

impl Mint {
    /// Open a streaming state-transfer install session for a quorum-signed
    /// scheduled checkpoint on a member with no federation state yet.
    #[instrument(skip_all)]
    pub async fn begin_federation_state_transfer_install(
        &self,
        quorum: &FederationCheckpointQuorum,
    ) -> Result<FederationStateTransferInstaller<'_>, Error> {
        let runtime = self.federation_config().ok_or(Error::Internal)?.clone();
        let verified = quorum.verify(runtime.public_config())?;
        let checkpoint = verified.checkpoint();
        if checkpoint.kind != FederationCheckpointKind::Scheduled {
            return Err(transfer_invalid(
                "state transfers install scheduled checkpoints only",
            ));
        }
        let checkpoint_id = checkpoint.id()?;
        let base_operation_index = checkpoint.journal_next_index.saturating_sub(1);
        let base_operation_id = FederationOperationId::from_bytes(checkpoint_id.to_bytes());

        let mut tx = self.localstore.begin_transaction().await?;
        if let Err(err) = self.ensure_empty_federation_state(&mut tx).await {
            tx.rollback().await?;
            return Err(err);
        }

        Ok(FederationStateTransferInstaller {
            mint: self,
            runtime,
            verified,
            tx,
            base_operation_index,
            base_operation_id,
            rolling_digest: FederationMaterializedStateDigest::genesis(),
            last_row: None,
            row_index: 0,
            blind_sig_range: None,
            blind_sig_digest: FederationMaterializedStateDigest::genesis(),
            keysets: Vec::new(),
            operation_kinds: HashMap::new(),
            active_projection: None,
            synced_projections: BTreeSet::new(),
            pending_mint_quotes: HashMap::new(),
            mint_quote_observations: HashMap::new(),
            effective: None,
            pass_one_finished: false,
            pass_two_digest: FederationMaterializedStateDigest::genesis(),
            pass_two_last_row: None,
            pass_two_rows_seen: 0,
        })
    }

    /// Install the materialized state of a scheduled checkpoint from its
    /// frozen snapshot rows, and make the checkpoint this member's trusted
    /// frontier.
    ///
    /// The member must hold no federation state yet; its key material stays.
    /// `window` carries the finalized items and journal entries of the
    /// validity window before the checkpoint; it must chain to the
    /// checkpoint's signed cursors, and it is stored as history so duplicate
    /// and conflict checks decide as the peers' do.
    /// The rows must hash to the quorum-signed materialized-state digest. They
    /// are written in one transaction, the digest is recomputed from what was
    /// written inside that transaction (for bounded snapshots), and the
    /// transaction commits only if it equals the signed digest. The caller then
    /// restarts the federation runtime, which starts from the checkpoint, and
    /// catches up the journal suffix with the ordinary protocol.
    #[instrument(skip_all)]
    pub async fn install_federation_state_transfer(
        &self,
        quorum: &FederationCheckpointQuorum,
        rows: &[FederationStateSnapshotRow],
        window: FederationStateTransferWindow,
    ) -> Result<(), Error> {
        let mut installer = self.begin_federation_state_transfer_install(quorum).await?;
        if let Err(err) = installer.push_snapshot_page(rows).await {
            let _ = installer.abort().await;
            return Err(err);
        }
        let blind_sig_range = match installer.finish_snapshot_pass_one().await {
            Ok(range) => range,
            Err(err) => {
                let _ = installer.abort().await;
                return Err(err);
            }
        };
        if let Some((start, end)) = blind_sig_range {
            let start = usize::try_from(start)
                .map_err(|_| transfer_invalid("blind signature range start overflow"))?;
            let end = usize::try_from(end)
                .map_err(|_| transfer_invalid("blind signature range end overflow"))?;
            if let Err(err) = installer
                .push_blind_signatures_page(&rows[start..end])
                .await
            {
                let _ = installer.abort().await;
                return Err(err);
            }
        }
        installer.commit(window).await
    }

    async fn ensure_empty_federation_state(
        &self,
        tx: &mut DynMintTransaction,
    ) -> Result<(), Error> {
        let source = tx.get_federation_materialized_state_source().await?;
        let mut empty = source.state_keys.is_empty()
            && source.payment_observations.is_empty()
            && source.application_rows.is_empty();
        for namespace in [
            Some(FederationAddressAllocationState::SECONDARY_NAMESPACE),
            FederationAddressAllocationState::INDEX_SECONDARY_NAMESPACE,
            Some(FederationChainObservationState::SECONDARY_NAMESPACE),
            FederationChainObservationState::INDEX_SECONDARY_NAMESPACE,
            Some(FederationTransactionState::SECONDARY_NAMESPACE),
            FederationTransactionState::INDEX_SECONDARY_NAMESPACE,
        ]
        .into_iter()
        .flatten()
        {
            empty &= tx
                .kv_entries(FEDERATION_STATE_PRIMARY_NAMESPACE, namespace)
                .await?
                .is_empty();
        }
        #[cfg(feature = "federation-bark")]
        {
            empty &= tx
                .kv_entries(
                    FEDERATION_STATE_PRIMARY_NAMESPACE,
                    FederationBarkRecoveryState::SECONDARY_NAMESPACE,
                )
                .await?
                .is_empty();
        }
        if !empty {
            return Err(transfer_invalid(
                "a state transfer installs into a member without federation state",
            ));
        }
        Ok(())
    }
}

/// The configured runtime config with the snapshot's keyset rotations applied
/// in consensus order, as `rebuild_effective_federation_config` builds it.
fn effective_config_with_rotations(
    runtime: &FederationRuntimeConfig,
    keysets: &[(u64, FederationOperationId, FederatedKeyset)],
) -> Result<FederationRuntimeConfig, Error> {
    let mut rotations = keysets.iter().collect::<Vec<_>>();
    rotations.sort_by_key(|(operation_index, operation_id, _)| (*operation_index, *operation_id));
    let mut effective = runtime.clone();
    for (_, _, keyset) in rotations {
        effective = effective.apply_keyset_rotation(&FederationKeysetRotationOperation {
            keyset: keyset.clone(),
        })?;
    }
    Ok(effective)
}
