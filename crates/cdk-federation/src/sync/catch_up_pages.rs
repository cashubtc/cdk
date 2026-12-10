//! Durable catch-up, state-transfer, and AlephBFT backup page builders.

use cdk::federation::{
    FederationAlephBftBackupRequest, FederationAlephBftBackupResponse,
    FederationAlephBftFinalizedItem, FederationAlephBftFinalizedItemStatus,
    FederationCheckpointError, FederationError, FederationJournalCatchUpRequest,
    FederationJournalCatchUpResponse, FederationMaterializedStateDigest,
    FederationStateTransferRequest, FederationStateTransferResponse,
    FederationStateTransferWindowRequest, FederationStateTransferWindowResponse,
    InMemoryFederationJournal, FEDERATION_MAX_ALEPH_BFT_BACKUP_CHUNKS_PER_PAGE,
    FEDERATION_MAX_ALEPH_BFT_BACKUP_RAW_BYTES_PER_PAGE, FEDERATION_MAX_ALEPH_BFT_UNIT_ITEMS,
    FEDERATION_MAX_CHECKPOINT_CATCH_UP_PAGE_BYTES, FEDERATION_REST_API_VERSION,
};
use cdk_common::database::mint::{FederationCheckpointSelector, FederationIndexRange};

use crate::node::mint_state::FederationNode;
use crate::node::runtime::runtime_unavailable;

const DEFAULT_FEDERATION_CATCH_UP_LIMIT: u16 = 100;
const MAX_FEDERATION_CATCH_UP_LIMIT: u16 = 1000;

impl FederationNode {
    /// Build one bounded journal + finalized-item catch-up page from durable storage.
    pub async fn durable_catch_up_response(
        &self,
        request: &FederationJournalCatchUpRequest,
    ) -> Result<FederationJournalCatchUpResponse, cdk::Error> {
        let runtime_config = self
            .mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        let target_checkpoint = match request.target_checkpoint_id {
            Some(checkpoint_id) => {
                let checkpoint = self
                    .mint
                    .localstore()
                    .get_federation_checkpoint(FederationCheckpointSelector::Id(checkpoint_id))
                    .await?
                    .ok_or_else(|| {
                        cdk::Error::from(FederationError::from(
                            FederationCheckpointError::Invalid {
                                reason: "requested catch-up checkpoint is not stored",
                            },
                        ))
                    })?;
                checkpoint.validate_against_validated_config(runtime_config.public_config())?;
                if checkpoint.id()? != checkpoint_id {
                    return Err(FederationCheckpointError::Invalid {
                        reason: "requested catch-up checkpoint lookup binding mismatch",
                    }
                    .into());
                }
                Some(checkpoint)
            }
            None => None,
        };
        let frontier = self
            .mint
            .localstore()
            .get_federation_checkpoint_frontier()
            .await?;
        let (end_index, end_order_digest, state_digest) = match target_checkpoint.as_ref() {
            Some(checkpoint) => (
                checkpoint.journal_next_index,
                checkpoint.journal_order_digest,
                checkpoint.materialized_state_digest,
            ),
            None => (
                frontier.journal_next_index,
                frontier.journal_order_digest,
                frontier
                    .latest_materialized_state_digest
                    .unwrap_or_else(FederationMaterializedStateDigest::genesis),
            ),
        };
        if request.next_index > end_index {
            return Err(FederationCheckpointError::Invalid {
                reason: "catch-up journal cursor is ahead of the available frontier",
            }
            .into());
        }
        if let Some(floor) = self
            .mint
            .localstore()
            .get_federation_retention_floor()
            .await?
        {
            if !floor.retains_journal_from(request.next_index) {
                return Err(FederationCheckpointError::BelowRetentionFloor {
                    requested: request.next_index,
                    floor: floor.journal_start,
                }
                .into());
            }
            if !floor.retains_items_from(request.aleph_bft_next_item_index) {
                return Err(FederationCheckpointError::BelowRetentionFloor {
                    requested: request.aleph_bft_next_item_index,
                    floor: floor.item_start,
                }
                .into());
            }
        }
        let limit = request.effective_limit(
            DEFAULT_FEDERATION_CATCH_UP_LIMIT,
            MAX_FEDERATION_CATCH_UP_LIMIT,
        );
        let fetch_limit = limit.max(FEDERATION_MAX_ALEPH_BFT_UNIT_ITEMS);
        let entries = self
            .mint
            .localstore()
            .get_federation_journal_entries(FederationIndexRange::page(
                request.next_index,
                end_index,
                fetch_limit,
            ))
            .await?;
        let base_order_digest = match entries.first() {
            Some(entry) => entry.previous_order_digest,
            None if request.next_index == end_index => end_order_digest,
            None => {
                return Err(FederationCheckpointError::Invalid {
                    reason: "journal bodies are unavailable at the requested cursor",
                }
                .into());
            }
        };
        let journal = InMemoryFederationJournal::from_base_and_entries(
            request.next_index,
            base_order_digest,
            entries,
        )?;

        if let Some(known_order_digest) = request.known_order_digest {
            if let Some(expected_digest) = journal.order_digest_before(request.next_index) {
                if expected_digest != known_order_digest {
                    return Err(FederationError::CatchUpDigestMismatch {
                        index: request.next_index,
                        expected: expected_digest,
                        found: known_order_digest,
                    }
                    .into());
                }
            }
        }

        let mut response_request = request.clone();
        response_request.limit =
            Some(
                u16::try_from(fetch_limit).map_err(|_| FederationCheckpointError::Invalid {
                    reason: "catch-up fetch limit exceeds u16",
                })?,
            );
        let mut response = FederationJournalCatchUpResponse::from_journal(
            runtime_config.federation_id(),
            &journal,
            state_digest,
            &response_request,
            DEFAULT_FEDERATION_CATCH_UP_LIMIT,
            MAX_FEDERATION_CATCH_UP_LIMIT,
        );
        if let Some(checkpoint) = target_checkpoint.as_ref() {
            response = response.bound_to_checkpoint(checkpoint)?;
        } else {
            response.latest_index = end_index.checked_sub(1);
            response.latest_order_digest = end_order_digest;
            response.complete = response
                .from_index
                .saturating_add(response.entries.len() as u64)
                == end_index;
        }
        let finalized_end_item_index = target_checkpoint
            .as_ref()
            .map_or(frontier.finalized_next_item_index, |checkpoint| {
                checkpoint.finalized_next_item_index
            });
        let response = self
            .attach_aleph_bft_finalized_items(request, finalized_end_item_index, response)
            .await?;
        let response = align_catch_up_page_to_finalized_prefix(response, end_index)?;
        let response = fit_checkpoint_page_to_byte_limit(response)?;
        if let Some(checkpoint) = target_checkpoint.as_ref() {
            response.validate_checkpoint_binding(checkpoint)?;
        }
        Ok(response)
    }

    async fn attach_aleph_bft_finalized_items(
        &self,
        request: &FederationJournalCatchUpRequest,
        finalized_end_item_index: u64,
        response: FederationJournalCatchUpResponse,
    ) -> Result<FederationJournalCatchUpResponse, cdk::Error> {
        let requested_limit = request.effective_limit(
            DEFAULT_FEDERATION_CATCH_UP_LIMIT,
            MAX_FEDERATION_CATCH_UP_LIMIT,
        );
        if request.aleph_bft_next_item_index > finalized_end_item_index {
            return Err(FederationCheckpointError::Invalid {
                reason: "catch-up finalized cursor is ahead of the available frontier",
            }
            .into());
        }
        let fetch_limit = requested_limit.max(FEDERATION_MAX_ALEPH_BFT_UNIT_ITEMS);
        let finalized_items = self
            .mint
            .localstore()
            .get_federation_aleph_bft_finalized_items(FederationIndexRange::page(
                request.aleph_bft_next_item_index,
                finalized_end_item_index,
                fetch_limit.saturating_add(1),
            ))
            .await?;
        let (finalized_items, fetched_page_complete) =
            truncate_to_complete_aleph_bft_units(finalized_items, requested_limit)?;
        let next_item_index = request
            .aleph_bft_next_item_index
            .checked_add(finalized_items.len() as u64)
            .ok_or_else(|| cdk::Error::Custom("catch-up finalized cursor overflow".to_string()))?;
        let complete = fetched_page_complete && next_item_index == finalized_end_item_index;
        Ok(response.with_aleph_bft_finalized_items(finalized_items, complete))
    }

    /// Build one byte-bounded page of a frozen scheduled-checkpoint state snapshot.
    pub async fn state_transfer_page(
        &self,
        request: &FederationStateTransferRequest,
    ) -> Result<FederationStateTransferResponse, cdk::Error> {
        let runtime_config = self
            .mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        let db = self.mint.localstore();
        let snapshot = db
            .get_federation_state_snapshots()
            .await?
            .into_iter()
            .find(|snapshot| snapshot.checkpoint_id == request.checkpoint_id)
            .ok_or_else(|| {
                cdk::Error::from(FederationError::from(
                    FederationCheckpointError::StateTransferInvalid {
                        reason: "no snapshot is stored for the requested checkpoint",
                    },
                ))
            })?;
        if request.next_row_index > snapshot.row_count {
            return Err(FederationCheckpointError::StateTransferInvalid {
                reason: "requested row is past the end of the snapshot",
            }
            .into());
        }
        let mut rows = db
            .get_federation_state_snapshot_rows(
                request.checkpoint_id,
                request.next_row_index,
                request.effective_limit(),
            )
            .await?;
        let mut response = FederationStateTransferResponse::new(
            runtime_config.federation_id(),
            request.checkpoint_id,
            request.next_row_index,
            snapshot.row_count,
            Vec::new(),
        );
        // Keep the page under the protocol byte limit by returning fewer rows.
        loop {
            response.rows = rows;
            if response.ensure_within_page_limit().is_ok() {
                return Ok(response);
            }
            rows = std::mem::take(&mut response.rows);
            if rows.len() <= 1 {
                return Err(FederationCheckpointError::StateTransferInvalid {
                    reason: "a single snapshot row exceeds the page byte limit",
                }
                .into());
            }
            rows.truncate(rows.len() / 2);
        }
    }

    /// Build one byte-bounded page of the validity window preceding a checkpoint.
    pub async fn state_transfer_window_page(
        &self,
        request: &FederationStateTransferWindowRequest,
    ) -> Result<FederationStateTransferWindowResponse, cdk::Error> {
        let runtime_config = self
            .mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        let db = self.mint.localstore();
        let checkpoint = db
            .get_federation_checkpoint(FederationCheckpointSelector::Id(request.checkpoint_id))
            .await?
            .ok_or_else(|| {
                cdk::Error::from(FederationError::from(
                    FederationCheckpointError::StateTransferInvalid {
                        reason: "the requested checkpoint is not stored",
                    },
                ))
            })?;
        checkpoint.validate_against_validated_config(runtime_config.public_config())?;
        if let Some(floor) = db.get_federation_retention_floor().await? {
            if !floor.retains_window_of(&checkpoint) {
                return Err(FederationCheckpointError::BelowRetentionFloor {
                    requested: checkpoint.finalized_next_item_index,
                    floor: floor.item_start,
                }
                .into());
            }
        }
        let bounds = db
            .get_federation_state_transfer_window_bounds(&checkpoint)
            .await?;
        let from_item_index = request.next_item_index.unwrap_or(bounds.item_start);
        let from_journal_index = request.next_journal_index.unwrap_or(bounds.journal_start);
        if from_item_index < bounds.item_start
            || from_item_index > checkpoint.finalized_next_item_index
            || from_journal_index < bounds.journal_start
            || from_journal_index > checkpoint.journal_next_index
        {
            return Err(FederationCheckpointError::StateTransferInvalid {
                reason: "window cursor is outside the window",
            }
            .into());
        }
        let limit = request.effective_limit();
        let mut items = db
            .get_federation_aleph_bft_finalized_items(FederationIndexRange::page(
                from_item_index,
                checkpoint.finalized_next_item_index,
                limit,
            ))
            .await?;
        let mut entries = db
            .get_federation_journal_entries(FederationIndexRange::page(
                from_journal_index,
                checkpoint.journal_next_index,
                limit,
            ))
            .await?;
        loop {
            let response = FederationStateTransferWindowResponse {
                version: FEDERATION_REST_API_VERSION,
                federation_id: runtime_config.federation_id(),
                checkpoint_id: request.checkpoint_id,
                bounds,
                from_item_index,
                from_journal_index,
                items,
                entries,
            };
            if response.ensure_within_page_limit().is_ok() {
                return Ok(response);
            }
            items = response.items;
            entries = response.entries;
            if items.len() >= entries.len() && items.len() > 1 {
                items.truncate(items.len() / 2);
            } else if entries.len() > 1 {
                entries.truncate(entries.len() / 2);
            } else {
                return Err(FederationCheckpointError::StateTransferInvalid {
                    reason: "a single window item or entry exceeds the page byte limit",
                }
                .into());
            }
        }
    }

    /// Build one bounded page of AlephBFT backup chunks for a session.
    pub async fn aleph_bft_backup_page(
        &self,
        request: FederationAlephBftBackupRequest,
    ) -> Result<FederationAlephBftBackupResponse, cdk::Error> {
        request.validate()?;
        let runtime_config = self
            .mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        let query_limit = FEDERATION_MAX_ALEPH_BFT_BACKUP_CHUNKS_PER_PAGE.saturating_add(1);
        let available = self
            .mint
            .localstore()
            .get_federation_aleph_bft_backup_chunks(
                request.session,
                FederationIndexRange::limited(request.next_chunk, query_limit),
            )
            .await?;
        let available_len = available.len();
        let mut chunks = Vec::new();
        let mut raw_bytes = 0usize;
        for chunk in available
            .into_iter()
            .take(FEDERATION_MAX_ALEPH_BFT_BACKUP_CHUNKS_PER_PAGE)
        {
            let next_bytes = raw_bytes.checked_add(chunk.len()).ok_or(
                FederationCheckpointError::CatchUpTooLarge {
                    resource: "AlephBFT backup raw bytes",
                    actual: u64::MAX,
                    max: FEDERATION_MAX_ALEPH_BFT_BACKUP_RAW_BYTES_PER_PAGE as u64,
                },
            )?;
            if next_bytes > FEDERATION_MAX_ALEPH_BFT_BACKUP_RAW_BYTES_PER_PAGE {
                if chunks.is_empty() {
                    return Err(FederationCheckpointError::CatchUpTooLarge {
                        resource: "single AlephBFT backup chunk",
                        actual: u64::try_from(next_bytes).unwrap_or(u64::MAX),
                        max: FEDERATION_MAX_ALEPH_BFT_BACKUP_RAW_BYTES_PER_PAGE as u64,
                    }
                    .into());
                }
                break;
            }
            raw_bytes = next_bytes;
            chunks.push(chunk);
        }
        let complete = available_len <= chunks.len();
        let response = FederationAlephBftBackupResponse::new(
            runtime_config.federation_id(),
            runtime_config.member_id(),
            request,
            chunks,
            complete,
        );
        response.validate(
            runtime_config.federation_id(),
            runtime_config.member_id(),
            request,
        )?;
        Ok(response)
    }
}

fn same_aleph_bft_unit(
    a: &FederationAlephBftFinalizedItem,
    b: &FederationAlephBftFinalizedItem,
) -> bool {
    a.session == b.session
        && a.unit_finalization_index == b.unit_finalization_index
        && a.unit_submitting_member == b.unit_submitting_member
        && a.unit_index == b.unit_index
        && a.unit_body_hash == b.unit_body_hash
}

/// Trim a catch-up page at complete AlephBFT unit boundaries to stay under the protocol byte cap.
pub fn fit_checkpoint_page_to_byte_limit(
    mut response: FederationJournalCatchUpResponse,
) -> Result<FederationJournalCatchUpResponse, FederationError> {
    loop {
        let encoded_size = response.encoded_size()?;
        if encoded_size <= FEDERATION_MAX_CHECKPOINT_CATCH_UP_PAGE_BYTES {
            return Ok(response);
        }

        if let Some(last) = response.aleph_bft_finalized_items.last() {
            let last_unit_start = response
                .aleph_bft_finalized_items
                .iter()
                .rposition(|item| !same_aleph_bft_unit(item, last))
                .map_or(0, |index| index.saturating_add(1));
            if last_unit_start == 0 {
                return Err(FederationCheckpointError::CatchUpTooLarge {
                    resource: "single finalized unit page",
                    actual: u64::try_from(encoded_size).unwrap_or(u64::MAX),
                    max: FEDERATION_MAX_CHECKPOINT_CATCH_UP_PAGE_BYTES as u64,
                }
                .into());
            }
            let retain_at_most = response
                .aleph_bft_finalized_items
                .len()
                .saturating_mul(FEDERATION_MAX_CHECKPOINT_CATCH_UP_PAGE_BYTES)
                .checked_div(encoded_size)
                .unwrap_or_default()
                .min(response.aleph_bft_finalized_items.len().saturating_sub(1));
            let mut retained_items = 0;
            let mut cursor = 0;
            while cursor < response.aleph_bft_finalized_items.len() {
                let unit = &response.aleph_bft_finalized_items[cursor];
                let mut next = cursor.saturating_add(1);
                while next < response.aleph_bft_finalized_items.len()
                    && same_aleph_bft_unit(&response.aleph_bft_finalized_items[next], unit)
                {
                    next = next.saturating_add(1);
                }
                if retained_items != 0 && next > retain_at_most {
                    break;
                }
                retained_items = next;
                cursor = next;
            }
            retained_items = retained_items.min(last_unit_start);
            let removed_accepted_operations = response.aleph_bft_finalized_items[retained_items..]
                .iter()
                .filter(|item| {
                    item.status == FederationAlephBftFinalizedItemStatus::Accepted
                        && item.operation_id.is_some()
                })
                .count();
            let retained_entries = response
                .entries
                .len()
                .checked_sub(removed_accepted_operations)
                .ok_or(FederationCheckpointError::Invalid {
                    reason: "catch-up page finalized prefix has too few journal claims",
                })?;
            response.entries.truncate(retained_entries);
            response.complete = false;
            response.aleph_bft_finalized_items.truncate(retained_items);
            response.aleph_bft_finalized_items_complete = false;
            continue;
        }

        return Err(FederationCheckpointError::CatchUpTooLarge {
            resource: "page metadata and backup",
            actual: u64::try_from(encoded_size).unwrap_or(u64::MAX),
            max: FEDERATION_MAX_CHECKPOINT_CATCH_UP_PAGE_BYTES as u64,
        }
        .into());
    }
}

fn align_catch_up_page_to_finalized_prefix(
    mut response: FederationJournalCatchUpResponse,
    journal_end_index: u64,
) -> Result<FederationJournalCatchUpResponse, FederationError> {
    let accepted_operations = response
        .aleph_bft_finalized_items
        .iter()
        .filter(|item| {
            item.status == FederationAlephBftFinalizedItemStatus::Accepted
                && item.operation_id.is_some()
        })
        .count();
    if response.entries.len() < accepted_operations {
        return Err(FederationCheckpointError::Invalid {
            reason: "catch-up finalized prefix exceeds the available journal claims",
        }
        .into());
    }
    response.entries.truncate(accepted_operations);
    let returned_next_index = response
        .from_index
        .checked_add(u64::try_from(response.entries.len()).map_err(|_| {
            FederationCheckpointError::Invalid {
                reason: "catch-up journal page length exceeds u64",
            }
        })?)
        .ok_or(FederationCheckpointError::Invalid {
            reason: "catch-up journal cursor overflow",
        })?;
    response.complete = returned_next_index == journal_end_index;
    Ok(response)
}

fn truncate_to_complete_aleph_bft_units(
    finalized_items: Vec<FederationAlephBftFinalizedItem>,
    limit: usize,
) -> Result<(Vec<FederationAlephBftFinalizedItem>, bool), cdk::Error> {
    if finalized_items.is_empty() {
        return Ok((Vec::new(), true));
    }
    if finalized_items[0].item_index_in_unit != 0 {
        return Err(cdk::Error::Custom(format!(
            "AlephBFT catch-up requested finalized item {} inside unit {} from member {}",
            finalized_items[0].accepted_item_index,
            finalized_items[0].unit_index,
            finalized_items[0].unit_submitting_member
        )));
    }
    if limit == 0 {
        return Ok((Vec::new(), false));
    }

    let mut keep = 0;
    let mut cursor = 0;
    while cursor < finalized_items.len() {
        let item = &finalized_items[cursor];
        let mut next = cursor;
        while next < finalized_items.len() && same_aleph_bft_unit(&finalized_items[next], item) {
            next += 1;
        }
        if next > limit && keep != 0 {
            break;
        }
        keep = next;
        cursor = next;
    }

    let complete = keep == finalized_items.len();
    Ok((finalized_items[..keep].to_vec(), complete))
}
