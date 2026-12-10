//! Checkpoint capture, proof persistence, promotion, fetch, and operator audit.
//!
//! This manager may mutate checkpoint records only under the operation pipeline
//! lock. It never performs peer network requests and never orders operations.

#[cfg(any(test, feature = "test-utils"))]
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use cdk::federation::{
    FederationAlephBftFinalizedItem, FederationAlephBftFinalizedItemStatus, FederationCheckpoint,
    FederationCheckpointAuditResponse, FederationCheckpointBoundary, FederationCheckpointError,
    FederationCheckpointFetchResponse, FederationCheckpointId, FederationCheckpointKind,
    FederationCheckpointQuorum, FederationCheckpointQuorumResponse, FederationCheckpointSignature,
    FederationCheckpointSignatureResponse, FederationCheckpointSummary,
    FederationCheckpointSummaryResponse, FederationError, FederationMaterializedStateDigest,
    FederationRecoveryBarrier, FEDERATION_REST_API_VERSION,
};
use cdk_common::database::mint::{FederationCheckpointSelector, FederationIndexRange};

use crate::node::components::ScheduledCheckpointCanonicalByteBase;
use crate::node::runtime::{
    checkpoint_matches_boundary, checkpoint_summary, materialized_state_digest_with_metrics,
    materialized_state_snapshot_with_metrics, runtime_unavailable,
    stored_checkpoint_quorum_summary, verify_checkpoint_signature_with_metrics,
    FederationNodeRuntime,
};

const RECOVERY_BARRIER_PROPOSAL_LEASE: Duration = Duration::from_secs(30);

#[cfg(feature = "prometheus")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScheduledCheckpointCaptureOutcome {
    NoBoundary,
    FrontierBehind,
    Ineligible,
    #[cfg(any(test, feature = "test-utils"))]
    Suppressed,
    Created,
}

#[cfg(feature = "prometheus")]
impl ScheduledCheckpointCaptureOutcome {
    #[cfg(test)]
    const ALL: [Self; 5] = [
        Self::NoBoundary,
        Self::FrontierBehind,
        Self::Ineligible,
        Self::Suppressed,
        Self::Created,
    ];

    const fn work(self) -> cdk_prometheus::FederationPerformanceWork {
        match self {
            Self::NoBoundary => {
                cdk_prometheus::FederationPerformanceWork::ScheduledCaptureSkippedNoBoundary
            }
            Self::FrontierBehind => {
                cdk_prometheus::FederationPerformanceWork::ScheduledCaptureSkippedFrontierBehind
            }
            Self::Ineligible => {
                cdk_prometheus::FederationPerformanceWork::ScheduledCaptureSkippedIneligible
            }
            #[cfg(any(test, feature = "test-utils"))]
            Self::Suppressed => {
                cdk_prometheus::FederationPerformanceWork::ScheduledCaptureSuppressed
            }
            Self::Created => cdk_prometheus::FederationPerformanceWork::ScheduledCaptureCreated,
        }
    }

    fn record(self) {
        cdk_prometheus::METRICS.record_federation_performance_work(self.work(), 1);
    }
}

impl FederationNodeRuntime {
    pub async fn capture_scheduled_checkpoint_if_eligible_under_application_lock(
        &self,
    ) -> Result<(), cdk::Error> {
        #[cfg(feature = "prometheus")]
        {
            cdk_prometheus::METRICS.record_federation_performance_work(
                cdk_prometheus::FederationPerformanceWork::ScheduledCaptureAttempts,
                1,
            );
        }
        #[cfg(feature = "prometheus")]
        let started_at = std::time::Instant::now();
        let result = self
            .capture_scheduled_checkpoint_if_eligible_under_application_lock_inner()
            .await;
        #[cfg(feature = "prometheus")]
        {
            if result.is_err() {
                cdk_prometheus::METRICS.record_federation_performance_work(
                    cdk_prometheus::FederationPerformanceWork::ScheduledCaptureFailures,
                    1,
                );
            }
            cdk_prometheus::METRICS.record_federation_performance_operation(
                cdk_prometheus::FederationPerformanceOperation::ScheduledCheckpointCapture,
                cdk_prometheus::FederationPerformanceOutcome::from_success(result.is_ok()),
                started_at.elapsed().as_secs_f64(),
            );
        }
        result
    }

    async fn capture_scheduled_checkpoint_if_eligible_under_application_lock_inner(
        &self,
    ) -> Result<(), cdk::Error> {
        let mint = self.active_mint()?;
        let runtime_config = mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        let public_config = runtime_config.public_config();
        let db = mint.localstore();

        // Candidate boundaries follow the ordered stream, not the arrival of
        // peer signatures. Waiting for a quorum here makes members choose
        // different next boundaries when that quorum arrives at different times.
        let latest_scheduled = db
            .get_federation_checkpoint(FederationCheckpointSelector::Latest(
                FederationCheckpointKind::Scheduled,
            ))
            .await?;
        if let Some(checkpoint) = &latest_scheduled {
            checkpoint.validate_against_validated_config(public_config)?;
        }
        let latest_scheduled = latest_scheduled.as_ref();

        let Some(boundary) = self
            .current_checkpoint_boundary_under_application_lock()
            .await?
        else {
            #[cfg(feature = "prometheus")]
            ScheduledCheckpointCaptureOutcome::NoBoundary.record();
            return Ok(());
        };
        let batch_base_finalized_index = latest_scheduled
            .map(|checkpoint| checkpoint.finalized_next_item_index)
            .unwrap_or(0);
        let Some(expected_batch_items) = boundary
            .finalized_next_item_index
            .checked_sub(batch_base_finalized_index)
        else {
            // A lagging member may have learned a newer scheduled quorum before it has
            // caught up to that quorum. It cannot capture another local candidate yet.
            #[cfg(feature = "prometheus")]
            ScheduledCheckpointCaptureOutcome::FrontierBehind.record();
            return Ok(());
        };
        if expected_batch_items > cdk::federation::FEDERATION_MAX_CHECKPOINT_BATCH_FINALIZED_ITEMS {
            return Err(FederationCheckpointError::Invalid {
                reason: "scheduled checkpoint batch exceeds the finalized-item maximum",
            }
            .into());
        }
        #[cfg(feature = "prometheus")]
        let canonical_started_at = std::time::Instant::now();
        let batch_canonical_bytes = async {
            let consensus = self.consensus()
                .ok_or_else(|| runtime_unavailable("consensus"))?
                .lock()
                .await;
            let retained_from_finalized_index =
                consensus.status().retained_finalized_item_from_index;
            let retained_batch_base =
                batch_base_finalized_index.max(retained_from_finalized_index);
            let retained_canonical_bytes = consensus
                .retained_finalized_canonical_bytes_for_range(
                    retained_batch_base,
                    boundary.finalized_next_item_index,
                )?;
            drop(consensus);

            let base_canonical_bytes = if batch_base_finalized_index
                < retained_from_finalized_index
            {
                let cached = *self
                    .components
                    .checkpoint
                    .scheduled_canonical_byte_base
                    .lock()
                    .await;
                match cached {
                    Some(cached)
                        if cached.batch_base_finalized_index == batch_base_finalized_index
                            && cached.retained_from_finalized_index
                                == retained_from_finalized_index =>
                    {
                        cached.canonical_bytes
                    }
                    _ => {
                        let base_item_count = retained_from_finalized_index
                            .checked_sub(batch_base_finalized_index)
                            .expect("scheduled checkpoint retained base is ahead of its anchor");
                        let base_item_limit = usize::try_from(base_item_count)
                            .expect("bounded checkpoint finalized-item count fits in usize");
                        #[cfg(feature = "prometheus")]
                        let suffix_load_started_at = std::time::Instant::now();
                        let base_finalized_items = db
                            .get_federation_aleph_bft_finalized_items(FederationIndexRange::page(batch_base_finalized_index, retained_from_finalized_index, base_item_limit))
                            .await;
                        #[cfg(feature = "prometheus")]
                        cdk_prometheus::METRICS.record_federation_performance_operation(
                            cdk_prometheus::FederationPerformanceOperation::ScheduledCheckpointSuffixLoad,
                            cdk_prometheus::FederationPerformanceOutcome::from_success(
                                base_finalized_items.is_ok(),
                            ),
                            suffix_load_started_at.elapsed().as_secs_f64(),
                        );
                        let base_finalized_items = base_finalized_items?;
                        if base_finalized_items.len() != base_item_limit {
                            return Err(FederationCheckpointError::Invalid {
                                reason: "scheduled checkpoint byte-accounting base has missing finalized items",
                            }.into());
                        }
                        #[cfg(feature = "prometheus")]
                        cdk_prometheus::METRICS.record_federation_performance_work(
                            cdk_prometheus::FederationPerformanceWork::ScheduledCaptureSuffixRowsLoaded,
                            base_item_count,
                        );
                        let canonical_bytes =
                            cdk::federation::federation_checkpoint_batch_canonical_bytes(
                                &base_finalized_items,
                            )?;
                        #[cfg(feature = "prometheus")]
                        cdk_prometheus::METRICS.record_federation_performance_work(
                            cdk_prometheus::FederationPerformanceWork::ScheduledCaptureCanonicalBytesProcessed,
                            canonical_bytes,
                        );
                        *self
                            .components
                            .checkpoint
                            .scheduled_canonical_byte_base
                            .lock()
                            .await = Some(ScheduledCheckpointCanonicalByteBase {
                            batch_base_finalized_index,
                            retained_from_finalized_index,
                            canonical_bytes,
                        });
                        canonical_bytes
                    }
                }
            } else {
                0
            };

            base_canonical_bytes
                .checked_add(retained_canonical_bytes)
                .ok_or(FederationCheckpointError::Invalid {
                    reason: "scheduled checkpoint canonical byte count overflow",
                })
                .map_err(cdk::Error::from)
        }
        .await;
        #[cfg(feature = "prometheus")]
        cdk_prometheus::METRICS.record_federation_performance_operation(
            cdk_prometheus::FederationPerformanceOperation::ScheduledCheckpointCanonicalBytes,
            cdk_prometheus::FederationPerformanceOutcome::from_success(
                batch_canonical_bytes.is_ok(),
            ),
            canonical_started_at.elapsed().as_secs_f64(),
        );
        let batch_canonical_bytes = batch_canonical_bytes?;
        if batch_canonical_bytes > cdk::federation::FEDERATION_MAX_CHECKPOINT_BATCH_CANONICAL_BYTES
        {
            return Err(FederationCheckpointError::Invalid {
                reason: "scheduled checkpoint batch exceeds the canonical byte maximum",
            }
            .into());
        }
        if !boundary.is_scheduled_eligible(
            public_config.checkpoint_policy,
            latest_scheduled,
            batch_canonical_bytes,
        )? {
            #[cfg(feature = "prometheus")]
            ScheduledCheckpointCaptureOutcome::Ineligible.record();
            return Ok(());
        }
        #[cfg(any(test, feature = "test-utils"))]
        if self
            .components
            .faults
            .suppress_next_scheduled_checkpoint_capture
            .swap(false, Ordering::AcqRel)
        {
            #[cfg(feature = "prometheus")]
            ScheduledCheckpointCaptureOutcome::Suppressed.record();
            return Ok(());
        }

        #[cfg(feature = "prometheus")]
        let checkpoint_started_at = std::time::Instant::now();
        // The live database moves past the checkpoint at once, so the rows a
        // state transfer serves are frozen here, from the same read that
        // produces the signed digest.
        // Terminal entities retired below the new checkpoint's floor are left
        // out of its digest. The floor depends on the checkpoint's position,
        // not on its digest.
        let floor = db
            .get_federation_materialized_state_floor(
                &boundary.scheduled_checkpoint_for_validated_config(
                    public_config,
                    latest_scheduled,
                    FederationMaterializedStateDigest::from_bytes([0; 32]),
                    batch_canonical_bytes,
                )?,
            )
            .await?;
        let (snapshot_rows, materialized_state_digest) =
            materialized_state_snapshot_with_metrics(mint, runtime_config.member_id(), floor)
                .await?;
        let checkpoint = boundary.scheduled_checkpoint_for_validated_config(
            public_config,
            latest_scheduled,
            materialized_state_digest,
            batch_canonical_bytes,
        )?;
        self.persist_signed_checkpoint_candidate(
            &db,
            runtime_config,
            &checkpoint,
            Some(&snapshot_rows),
            #[cfg(feature = "prometheus")]
            checkpoint_started_at,
        )
        .await?;
        Ok(())
    }

    async fn persist_signed_checkpoint_candidate(
        &self,
        db: &cdk_common::database::DynMintDatabase,
        runtime_config: &cdk::mint::FederationRuntimeConfig,
        checkpoint: &FederationCheckpoint,
        snapshot_rows: Option<&[cdk::federation::FederationStateSnapshotRow]>,
        #[cfg(feature = "prometheus")] checkpoint_started_at: std::time::Instant,
    ) -> Result<(), cdk::Error> {
        let signature =
            FederationCheckpointSignature::new_signed(checkpoint, runtime_config.private_config())?;
        let is_scheduled = snapshot_rows.is_some();
        #[cfg(feature = "prometheus")]
        if is_scheduled {
            cdk_prometheus::METRICS.record_federation_performance_work(
                cdk_prometheus::FederationPerformanceWork::CheckpointPersistenceAttempts,
                1,
            );
        }
        #[cfg(feature = "prometheus")]
        let persistence_started_at = std::time::Instant::now();
        let persistence = async {
            let mut tx = db.begin_transaction().await?;
            tx.add_federation_checkpoint_candidate(checkpoint).await?;
            tx.record_federation_materialized_state_audit(checkpoint)
                .await?;
            tx.add_federation_checkpoint_signature(&signature).await?;
            if let Some(rows) = snapshot_rows {
                tx.add_federation_state_snapshot(checkpoint, rows).await?;
            }
            tx.commit().await?;
            Ok::<(), cdk::Error>(())
        }
        .await;
        #[cfg(feature = "prometheus")]
        if is_scheduled {
            let work = if persistence.is_ok() {
                cdk_prometheus::FederationPerformanceWork::CheckpointPersistenceSuccesses
            } else {
                cdk_prometheus::FederationPerformanceWork::CheckpointPersistenceFailures
            };
            cdk_prometheus::METRICS.record_federation_performance_work(work, 1);
            cdk_prometheus::METRICS.record_federation_performance_operation(
                cdk_prometheus::FederationPerformanceOperation::CheckpointPersistence,
                cdk_prometheus::FederationPerformanceOutcome::from_success(persistence.is_ok()),
                persistence_started_at.elapsed().as_secs_f64(),
            );
        }
        persistence?;
        #[cfg(feature = "prometheus")]
        {
            let member = runtime_config.member_id().to_string();
            let (work, operation) = if is_scheduled {
                ScheduledCheckpointCaptureOutcome::Created.record();
                (
                    cdk_prometheus::FederationCheckpointWork::ScheduledCheckpointsCreated,
                    cdk_prometheus::FederationCheckpointOperation::ScheduledCheckpointCreation,
                )
            } else {
                (
                    cdk_prometheus::FederationCheckpointWork::RecoveryCheckpointsCreated,
                    cdk_prometheus::FederationCheckpointOperation::RecoveryCheckpointCreation,
                )
            };
            cdk_prometheus::METRICS.record_federation_checkpoint_work(&member, work, 1);
            cdk_prometheus::METRICS.record_federation_checkpoint_duration(
                &member,
                operation,
                checkpoint_started_at.elapsed().as_secs_f64(),
            );
        }
        #[cfg(not(feature = "prometheus"))]
        let _ = is_scheduled;
        Ok(())
    }

    /// Recover the one scheduled candidate that a crash may have interrupted.
    ///
    /// Normal checkpoint production is driven by finalized-unit application. This startup-only
    /// hook closes the gap between committing one eligible unit and persisting its candidate
    /// without turning peer polling into a checkpoint-production loop.
    pub async fn recover_scheduled_checkpoint_candidate_at_startup(
        &self,
    ) -> Result<(), cdk::Error> {
        let _application = self.components.operation.lock().await;
        self.capture_scheduled_checkpoint_if_eligible_under_application_lock()
            .await
    }

    /// Recover a barrier checkpoint interrupted after durable unit finalization.
    pub async fn recover_recovery_checkpoint_candidate_at_startup(&self) -> Result<(), cdk::Error> {
        let _application = self.components.operation.lock().await;
        let consensus = self
            .consensus()
            .ok_or_else(|| runtime_unavailable("consensus"))?;
        let consensus = consensus.lock().await;
        let status = consensus.aleph_bft_status()?;
        let Some(last_item) = consensus.aleph_bft_finalized_items()?.last() else {
            return Ok(());
        };
        if last_item.session != status.session
            || last_item.unit_finalization_index.saturating_add(1)
                != status.next_unit_finalization_index
        {
            return Ok(());
        }
        let finalized_items = consensus
            .aleph_bft_finalized_items()?
            .iter()
            .rev()
            .take_while(|item| {
                item.session == last_item.session
                    && item.unit_finalization_index == last_item.unit_finalization_index
            })
            .cloned()
            .collect::<Vec<_>>();
        drop(consensus);
        self.capture_recovery_checkpoint_for_finalized_items_under_application_lock(
            &finalized_items,
        )
        .await?;
        Ok(())
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn suppress_next_scheduled_checkpoint_capture(&self) {
        self.components
            .faults
            .suppress_next_scheduled_checkpoint_capture
            .store(true, Ordering::Release);
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn suppress_next_recovery_checkpoint_capture(&self) {
        self.components
            .faults
            .suppress_next_recovery_checkpoint_capture
            .store(true, Ordering::Release);
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn fail_next_checkpoint_promotion(&self) {
        self.components
            .faults
            .fail_next_checkpoint_promotion
            .store(true, Ordering::Release);
    }

    /// Run the operator-requested full-state audit against the exact trusted checkpoint frontier.
    pub async fn audit_trusted_checkpoint_materialized_state(
        &self,
    ) -> Result<FederationCheckpointAuditResponse, cdk::Error> {
        let _application = self.components.operation.lock().await;
        let mint = self.active_mint()?;
        let runtime_config = mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        let db = mint.localstore();
        let frontier = db.get_federation_checkpoint_frontier().await?;
        if frontier.materialized_state_audit_mismatch {
            return Err(FederationCheckpointError::Invalid {
                reason: "materialized-state audit mismatch is already latched",
            }
            .into());
        }
        let quorum = db
            .get_federation_checkpoint_quorum(FederationCheckpointSelector::Trusted)
            .await?
            .ok_or(FederationCheckpointError::Invalid {
                reason: "operator audit requires a trusted checkpoint",
            })?;
        crate::verify_checkpoint_quorum_with_metrics(
            &quorum,
            runtime_config.public_config(),
            runtime_config.member_id(),
            crate::CheckpointQuorumVerificationContext::Audit,
        )?;
        let checkpoint = &quorum.checkpoint;
        let checkpoint_id = checkpoint.id()?;
        if frontier.trusted_checkpoint_id != Some(checkpoint_id)
            || !frontier.exactly_matches_checkpoint(checkpoint)
        {
            return Err(FederationCheckpointError::Invalid {
                reason: "operator audit requires the current durable frontier to equal the trusted checkpoint",
            }.into());
        }

        let floor = db
            .get_federation_materialized_state_floor(checkpoint)
            .await?;
        let materialized_state_digest =
            materialized_state_digest_with_metrics(mint, runtime_config.member_id(), floor).await?;
        if materialized_state_digest != checkpoint.materialized_state_digest {
            let mut tx = db.begin_transaction().await?;
            tx.latch_federation_materialized_state_audit_mismatch()
                .await?;
            tx.commit().await?;
            return Err(FederationCheckpointError::MaterializedStateAuditMismatch {
                checkpoint_id,
                expected: checkpoint.materialized_state_digest,
                found: materialized_state_digest,
            }
            .into());
        }

        let mut tx = db.begin_transaction().await?;
        tx.record_federation_materialized_state_audit(checkpoint)
            .await?;
        tx.commit().await?;

        Ok(FederationCheckpointAuditResponse {
            version: FEDERATION_REST_API_VERSION,
            federation_id: runtime_config.federation_id(),
            member_id: runtime_config.member_id(),
            checkpoint: FederationCheckpointSummary::from_checkpoint(checkpoint)?,
            materialized_state_digest,
        })
    }

    async fn current_checkpoint_boundary_under_application_lock(
        &self,
    ) -> Result<Option<FederationCheckpointBoundary>, cdk::Error> {
        let mint = self.active_mint()?;
        let frontier = mint
            .localstore()
            .get_federation_checkpoint_frontier()
            .await?;
        let (session, next_unit_finalization_index, next_unit_index_by_member) = {
            let consensus = self
                .consensus()
                .ok_or_else(|| runtime_unavailable("consensus"))?
                .lock()
                .await;
            (
                consensus.session(),
                consensus.status().next_unit_finalization_index,
                consensus.next_unit_index_by_member().clone(),
            )
        };
        if frontier.finalized_next_item_index == 0 || next_unit_finalization_index == 0 {
            return Ok(None);
        }
        Ok(Some(FederationCheckpointBoundary::from_complete_unit(
            &frontier,
            session,
            next_unit_finalization_index,
            next_unit_index_by_member,
        )?))
    }

    pub async fn checkpoint_summary(
        &self,
        next_scheduled_quorum_after: Option<u64>,
    ) -> Result<FederationCheckpointSummaryResponse, cdk::Error> {
        let mint = self.active_mint()?;
        let runtime_config = mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        let db = mint.localstore();

        let latest_scheduled_candidate = db
            .get_federation_checkpoint(FederationCheckpointSelector::Latest(
                FederationCheckpointKind::Scheduled,
            ))
            .await?
            .map(|checkpoint| checkpoint_summary(&checkpoint, runtime_config))
            .transpose()?;
        let latest_recovery_candidate = db
            .get_federation_checkpoint(FederationCheckpointSelector::Latest(
                FederationCheckpointKind::Recovery,
            ))
            .await?
            .map(|checkpoint| checkpoint_summary(&checkpoint, runtime_config))
            .transpose()?;
        let latest_scheduled_quorum = db
            .get_federation_checkpoint_quorum(FederationCheckpointSelector::Latest(
                FederationCheckpointKind::Scheduled,
            ))
            .await?
            .map(|quorum| stored_checkpoint_quorum_summary(&quorum, runtime_config))
            .transpose()?;
        let latest_recovery_quorum = db
            .get_federation_checkpoint_quorum(FederationCheckpointSelector::Latest(
                FederationCheckpointKind::Recovery,
            ))
            .await?
            .map(|quorum| stored_checkpoint_quorum_summary(&quorum, runtime_config))
            .transpose()?;
        let next_scheduled_quorum = match next_scheduled_quorum_after {
            Some(sequence) => db
                .get_federation_checkpoint_quorum(FederationCheckpointSelector::NextScheduled(
                    sequence,
                ))
                .await?
                .map(|quorum| stored_checkpoint_quorum_summary(&quorum, runtime_config))
                .transpose()?,
            None => None,
        };

        Ok(FederationCheckpointSummaryResponse {
            version: FEDERATION_REST_API_VERSION,
            federation_id: runtime_config.federation_id(),
            member_id: runtime_config.member_id(),
            latest_scheduled_candidate,
            latest_recovery_candidate,
            latest_scheduled_quorum,
            latest_recovery_quorum,
            next_scheduled_quorum,
        })
    }

    pub async fn request_recovery_checkpoint(&self) {
        self.components.checkpoint.request_recovery().await;
    }

    pub async fn recovery_checkpoint_is_requested(&self) -> bool {
        self.components.checkpoint.recovery_is_requested().await
    }

    async fn clear_recovery_checkpoint_request(&self) {
        self.components.checkpoint.clear_recovery().await;
    }

    pub async fn propose_recovery_barrier_if_requested(&self) -> Result<bool, cdk::Error> {
        if !self.recovery_checkpoint_is_requested().await
            || !matches!(
                self.sync_status().await,
                None | Some(crate::FederationSyncStatus::Healthy)
            )
            || !self.live_session_available().await
        {
            return Ok(false);
        }
        if !self
            .components
            .checkpoint
            .reserve_recovery_proposal(Instant::now(), RECOVERY_BARRIER_PROPOSAL_LEASE)
            .await
        {
            return Ok(false);
        }

        let _application = self.components.operation.lock().await;
        if !self.recovery_checkpoint_is_requested().await {
            return Ok(false);
        }
        let mint = self.active_mint()?;
        let runtime_config = mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        let public_config = runtime_config.public_config();
        let db = mint.localstore();
        let latest_scheduled_quorum = db
            .get_federation_checkpoint_quorum(FederationCheckpointSelector::Latest(
                FederationCheckpointKind::Scheduled,
            ))
            .await?;
        let latest_scheduled = match latest_scheduled_quorum.as_ref() {
            Some(quorum) => Some(
                crate::verify_checkpoint_quorum_with_metrics(
                    quorum,
                    public_config,
                    runtime_config.member_id(),
                    crate::CheckpointQuorumVerificationContext::Capture,
                )?
                .checkpoint()
                .clone(),
            ),
            None => None,
        };
        let consensus = self
            .consensus()
            .ok_or_else(|| runtime_unavailable("consensus"))?;
        let boundary = self
            .current_checkpoint_boundary_under_application_lock()
            .await?;
        let mut consensus = consensus.lock().await;
        let requested_after = consensus.next_item_index();

        let (scheduled_sequence, scheduled_anchor_id) = match latest_scheduled.as_ref() {
            Some(checkpoint) => (
                checkpoint.scheduled_checkpoint_sequence,
                Some(checkpoint.id()?),
            ),
            None => (0, None),
        };

        if self
            .checkpoint_candidate_covers_recovery_need(
                public_config,
                requested_after,
                boundary.as_ref(),
                scheduled_sequence,
                scheduled_anchor_id,
            )
            .await?
        {
            self.clear_recovery_checkpoint_request().await;
            return Ok(false);
        }

        let barrier = FederationRecoveryBarrier::new(
            runtime_config.federation_id(),
            scheduled_sequence,
            scheduled_anchor_id,
            requested_after,
        )?;
        self.clear_recovery_checkpoint_request().await;
        match consensus.submit_aleph_bft_recovery_barrier(barrier) {
            Ok(true) => {}
            Ok(false) => {
                self.request_recovery_checkpoint().await;
                return Ok(false);
            }
            Err(err) => {
                self.request_recovery_checkpoint().await;
                return Err(err.into());
            }
        }
        drop(consensus);
        drop(_application);
        self.mark_local_consensus_activity().await;
        #[cfg(any(test, feature = "test-utils"))]
        self.finalize_unit_locally_for_test().await?;
        Ok(true)
    }

    async fn checkpoint_candidate_covers_recovery_need(
        &self,
        public_config: &cdk::federation::FederationConfig,
        requested_after: u64,
        current_boundary: Option<&FederationCheckpointBoundary>,
        scheduled_sequence: u64,
        scheduled_anchor_id: Option<FederationCheckpointId>,
    ) -> Result<bool, cdk::Error> {
        let db = self.active_mint()?.localstore();
        for kind in [
            FederationCheckpointKind::Scheduled,
            FederationCheckpointKind::Recovery,
        ] {
            if let Some(checkpoint) = db
                .get_federation_checkpoint(FederationCheckpointSelector::Latest(kind))
                .await?
            {
                checkpoint.validate_against_validated_config(public_config)?;
                if checkpoint_covers_current_recovery_need(
                    &checkpoint,
                    requested_after,
                    current_boundary,
                    scheduled_sequence,
                    scheduled_anchor_id,
                ) {
                    return Ok(true);
                }
            }
            if let Some(quorum) = db
                .get_federation_checkpoint_quorum(FederationCheckpointSelector::Latest(kind))
                .await?
            {
                let verified = quorum.verify_against_validated_config(public_config)?;
                if checkpoint_covers_current_recovery_need(
                    verified.checkpoint(),
                    requested_after,
                    current_boundary,
                    scheduled_sequence,
                    scheduled_anchor_id,
                ) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub async fn capture_recovery_checkpoint_for_finalized_items_under_application_lock(
        &self,
        finalized_items: &[FederationAlephBftFinalizedItem],
    ) -> Result<Option<FederationCheckpoint>, cdk::Error> {
        #[cfg(feature = "prometheus")]
        let started_at = std::time::Instant::now();
        let result = self
            .capture_recovery_checkpoint_for_finalized_items_under_application_lock_inner(
                finalized_items,
            )
            .await;
        #[cfg(feature = "prometheus")]
        cdk_prometheus::METRICS.record_federation_performance_operation(
            cdk_prometheus::FederationPerformanceOperation::RecoveryCheckpointCapture,
            cdk_prometheus::FederationPerformanceOutcome::from_success(result.is_ok()),
            started_at.elapsed().as_secs_f64(),
        );
        result
    }

    async fn capture_recovery_checkpoint_for_finalized_items_under_application_lock_inner(
        &self,
        finalized_items: &[FederationAlephBftFinalizedItem],
    ) -> Result<Option<FederationCheckpoint>, cdk::Error> {
        let Some(barrier) = finalized_items
            .iter()
            .filter(|item| item.status == FederationAlephBftFinalizedItemStatus::Accepted)
            .filter_map(|item| item.item.as_recovery_barrier())
            .max_by_key(|barrier| barrier.requested_after_finalized_item_index)
        else {
            return Ok(None);
        };
        let Some(boundary) = self
            .current_checkpoint_boundary_under_application_lock()
            .await?
        else {
            return Ok(None);
        };
        if boundary.finalized_next_item_index <= barrier.requested_after_finalized_item_index {
            return Ok(None);
        }

        let mint = self.active_mint()?;
        let runtime_config = mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        let public_config = runtime_config.public_config();
        boundary.validate_against_validated_config(public_config)?;
        let db = mint.localstore();
        let latest_scheduled_quorum = db
            .get_federation_checkpoint_quorum(FederationCheckpointSelector::Latest(
                FederationCheckpointKind::Scheduled,
            ))
            .await?;
        let latest_scheduled = match latest_scheduled_quorum.as_ref() {
            Some(quorum) => {
                crate::verify_checkpoint_quorum_with_metrics(
                    quorum,
                    public_config,
                    runtime_config.member_id(),
                    crate::CheckpointQuorumVerificationContext::Capture,
                )?;
                Some(&quorum.checkpoint)
            }
            None => None,
        };
        if latest_scheduled.is_some_and(|checkpoint| {
            boundary
                .committed_frontier()
                .ensure_covers(&checkpoint.committed_frontier())
                .is_err()
        }) {
            return Ok(None);
        }
        if latest_scheduled
            .is_some_and(|checkpoint| checkpoint_matches_boundary(checkpoint, &boundary))
        {
            return Ok(None);
        }
        let (scheduled_sequence, scheduled_anchor_id) = match latest_scheduled {
            Some(checkpoint) => (
                checkpoint.scheduled_checkpoint_sequence,
                Some(checkpoint.id()?),
            ),
            None => (0, None),
        };
        if self
            .checkpoint_candidate_covers_recovery_need(
                public_config,
                barrier.requested_after_finalized_item_index,
                Some(&boundary),
                scheduled_sequence,
                scheduled_anchor_id,
            )
            .await?
        {
            return Ok(None);
        }
        if barrier.scheduled_checkpoint_sequence != scheduled_sequence
            || barrier.scheduled_anchor_id != scheduled_anchor_id
        {
            let has_current_anchor_barrier = finalized_items
                .iter()
                .filter(|item| item.status == FederationAlephBftFinalizedItemStatus::Accepted)
                .filter_map(|item| item.item.as_recovery_barrier())
                .filter(|barrier| {
                    barrier.scheduled_checkpoint_sequence == scheduled_sequence
                        && barrier.scheduled_anchor_id == scheduled_anchor_id
                })
                .max_by_key(|barrier| barrier.requested_after_finalized_item_index)
                .is_some();
            if !has_current_anchor_barrier {
                self.request_recovery_checkpoint().await;
                return Ok(None);
            }
        }
        if let Some(quorum) = db
            .get_federation_checkpoint_quorum(FederationCheckpointSelector::Latest(
                FederationCheckpointKind::Recovery,
            ))
            .await?
        {
            crate::verify_checkpoint_quorum_with_metrics(
                &quorum,
                public_config,
                runtime_config.member_id(),
                crate::CheckpointQuorumVerificationContext::Capture,
            )?;
            if boundary
                .committed_frontier()
                .ensure_covers(&quorum.checkpoint.committed_frontier())
                .is_err()
            {
                return Ok(None);
            }
            if quorum.checkpoint.scheduled_checkpoint_sequence == scheduled_sequence
                && quorum.checkpoint.scheduled_anchor_id == scheduled_anchor_id
                && checkpoint_matches_boundary(&quorum.checkpoint, &boundary)
            {
                return Ok(None);
            }
        }
        if let Some(candidate) = db
            .get_federation_checkpoint(FederationCheckpointSelector::Latest(
                FederationCheckpointKind::Recovery,
            ))
            .await?
        {
            candidate.validate_against_validated_config(public_config)?;
            if candidate.scheduled_checkpoint_sequence == scheduled_sequence
                && candidate.scheduled_anchor_id == scheduled_anchor_id
                && checkpoint_matches_boundary(&candidate, &boundary)
            {
                return Ok(Some(candidate));
            }
        }

        let batch_base_finalized_index = latest_scheduled
            .map(|checkpoint| checkpoint.finalized_next_item_index)
            .unwrap_or(0);
        let expected_batch_items = boundary
            .finalized_next_item_index
            .checked_sub(batch_base_finalized_index)
            .ok_or(FederationCheckpointError::Invalid {
                reason: "recovery checkpoint finalized frontier regressed",
            })?;
        if expected_batch_items > cdk::federation::FEDERATION_MAX_CHECKPOINT_BATCH_FINALIZED_ITEMS {
            return Err(FederationCheckpointError::Invalid {
                reason: "recovery checkpoint batch exceeds the finalized-item maximum",
            }
            .into());
        }
        let batch_item_limit = usize::try_from(expected_batch_items)
            .expect("bounded checkpoint finalized-item count fits in usize");
        let batch_finalized_items = db
            .get_federation_aleph_bft_finalized_items(FederationIndexRange::page(
                batch_base_finalized_index,
                boundary.finalized_next_item_index,
                batch_item_limit,
            ))
            .await?;
        if batch_finalized_items.len() != batch_item_limit {
            return Err(FederationCheckpointError::Invalid {
                reason: "recovery checkpoint batch has missing finalized items",
            }
            .into());
        }
        let batch_canonical_bytes =
            cdk::federation::federation_checkpoint_batch_canonical_bytes(&batch_finalized_items)?;
        if batch_canonical_bytes > cdk::federation::FEDERATION_MAX_CHECKPOINT_BATCH_CANONICAL_BYTES
        {
            return Err(FederationCheckpointError::Invalid {
                reason: "recovery checkpoint batch exceeds the canonical byte maximum",
            }
            .into());
        }

        #[cfg(any(test, feature = "test-utils"))]
        if self
            .components
            .faults
            .suppress_next_recovery_checkpoint_capture
            .swap(false, Ordering::AcqRel)
        {
            return Ok(None);
        }

        #[cfg(feature = "prometheus")]
        let checkpoint_started_at = std::time::Instant::now();
        let floor = db
            .get_federation_materialized_state_floor(
                &boundary.recovery_checkpoint_for_validated_config(
                    public_config,
                    latest_scheduled,
                    FederationMaterializedStateDigest::from_bytes([0; 32]),
                )?,
            )
            .await?;
        let materialized_state_digest =
            materialized_state_digest_with_metrics(mint, runtime_config.member_id(), floor).await?;
        let checkpoint = boundary.recovery_checkpoint_for_validated_config(
            public_config,
            latest_scheduled,
            materialized_state_digest,
        )?;
        self.persist_signed_checkpoint_candidate(
            &db,
            runtime_config,
            &checkpoint,
            None,
            #[cfg(feature = "prometheus")]
            checkpoint_started_at,
        )
        .await?;
        Ok(Some(checkpoint))
    }

    pub async fn fetch_checkpoint(
        &self,
        checkpoint_id: FederationCheckpointId,
    ) -> Result<FederationCheckpointFetchResponse, cdk::Error> {
        let mint = self.active_mint()?;
        let runtime_config = mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        let public_config = runtime_config.public_config();
        let db = mint.localstore();
        let checkpoint = db
            .get_federation_checkpoint(FederationCheckpointSelector::Id(checkpoint_id))
            .await?;
        if let Some(checkpoint) = checkpoint.as_ref() {
            checkpoint.validate_against_validated_config(public_config)?;
            if checkpoint.id()? != checkpoint_id {
                return Err(FederationCheckpointError::Invalid {
                    reason: "stored checkpoint does not match its lookup id",
                }
                .into());
            }
        }
        // Serving a stored proof is not a trust transition. The fetching peer verifies the full
        // quorum before persistence, catch-up, or promotion.
        let quorum = db
            .get_federation_checkpoint_quorum(FederationCheckpointSelector::Id(checkpoint_id))
            .await?;
        Ok(FederationCheckpointFetchResponse {
            version: FEDERATION_REST_API_VERSION,
            federation_id: runtime_config.federation_id(),
            member_id: runtime_config.member_id(),
            checkpoint,
            quorum,
        })
    }

    pub async fn persist_checkpoint_candidate(
        &self,
        checkpoint: &FederationCheckpoint,
    ) -> Result<(), cdk::Error> {
        let _application = self.components.operation.lock().await;
        let mint = self.active_mint()?;
        let runtime_config = mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        checkpoint.validate_against_validated_config(runtime_config.public_config())?;
        let mut tx = mint.localstore().begin_transaction().await?;
        tx.add_federation_checkpoint_candidate(checkpoint).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn local_checkpoint_signature(
        &self,
        checkpoint_id: FederationCheckpointId,
    ) -> Result<FederationCheckpointSignatureResponse, cdk::Error> {
        let mint = self.active_mint()?;
        let runtime_config = mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        let public_config = runtime_config.public_config();
        let db = mint.localstore();
        let checkpoint = db
            .get_federation_checkpoint(FederationCheckpointSelector::Id(checkpoint_id))
            .await?;
        let signature = match checkpoint.as_ref() {
            Some(checkpoint) => {
                checkpoint.validate_against_validated_config(public_config)?;
                db.get_federation_checkpoint_signatures(checkpoint_id)
                    .await?
                    .into_iter()
                    .find(|signature| signature.signer == runtime_config.member_id())
            }
            None => None,
        };
        if let (Some(checkpoint), Some(signature)) = (checkpoint.as_ref(), signature.as_ref()) {
            let member = public_config.member(runtime_config.member_id()).ok_or(
                FederationError::UnknownMember {
                    member_id: runtime_config.member_id(),
                },
            )?;
            verify_checkpoint_signature_with_metrics(
                signature,
                checkpoint,
                member,
                runtime_config.member_id(),
                crate::CheckpointSignatureVerificationContext::Publish,
            )?;
        }
        Ok(FederationCheckpointSignatureResponse {
            version: FEDERATION_REST_API_VERSION,
            federation_id: runtime_config.federation_id(),
            member_id: runtime_config.member_id(),
            signature,
        })
    }

    pub async fn persist_checkpoint_quorum(
        &self,
        quorum: &FederationCheckpointQuorum,
    ) -> Result<FederationCheckpointQuorumResponse, cdk::Error> {
        let _application = self.components.operation.lock().await;
        let mint = self.active_mint()?;
        let runtime_config = mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        let verified_quorum = crate::verify_checkpoint_quorum_with_metrics(
            quorum,
            runtime_config.public_config(),
            runtime_config.member_id(),
            crate::CheckpointQuorumVerificationContext::Promotion,
        )?;
        let checkpoint = verified_quorum.checkpoint();
        let checkpoint_id = checkpoint.id()?;
        let db = mint.localstore();
        let mut tx = db.begin_transaction().await?;
        tx.add_federation_checkpoint_quorum(quorum).await?;
        tx.commit().await?;
        let frontier = db.get_federation_checkpoint_frontier().await?;
        let locally_reached = !frontier.materialized_state_audit_mismatch
            && frontier.ensure_covers_checkpoint(checkpoint).is_ok();
        let should_promote = if locally_reached {
            match db
                .get_federation_checkpoint_quorum(FederationCheckpointSelector::Trusted)
                .await?
            {
                Some(current) => {
                    let verified_current = crate::verify_checkpoint_quorum_with_metrics(
                        &current,
                        runtime_config.public_config(),
                        runtime_config.member_id(),
                        crate::CheckpointQuorumVerificationContext::Promotion,
                    )?;
                    if verified_current.checkpoint().covers(checkpoint) {
                        false
                    } else {
                        checkpoint.validate_promotion_from(Some(verified_current.checkpoint()))?;
                        true
                    }
                }
                None => true,
            }
        } else {
            false
        };
        if should_promote {
            #[cfg(feature = "prometheus")]
            let promotion_started_at = std::time::Instant::now();
            let mut tx = db.begin_transaction().await?;
            tx.promote_verified_federation_checkpoint(&verified_quorum)
                .await?;
            tx.commit().await?;
            #[cfg(feature = "prometheus")]
            {
                let member = runtime_config.member_id().to_string();
                cdk_prometheus::METRICS.record_federation_checkpoint_work(
                    &member,
                    cdk_prometheus::FederationCheckpointWork::CheckpointsPromoted,
                    1,
                );
                cdk_prometheus::METRICS.record_federation_checkpoint_duration(
                    &member,
                    cdk_prometheus::FederationCheckpointOperation::CheckpointPromotion,
                    promotion_started_at.elapsed().as_secs_f64(),
                );
            }
        }
        if should_promote && checkpoint.kind == FederationCheckpointKind::Recovery {
            self.clear_recovery_checkpoint_request().await;
        }
        if should_promote {
            self.prune_history_after_promotion().await;
        }
        Ok(FederationCheckpointQuorumResponse {
            version: FEDERATION_REST_API_VERSION,
            federation_id: runtime_config.federation_id(),
            member_id: runtime_config.member_id(),
            checkpoint_id,
        })
    }

    pub async fn persist_checkpoint_signature(
        &self,
        checkpoint_id: FederationCheckpointId,
        signature: &FederationCheckpointSignature,
    ) -> Result<Option<FederationCheckpointQuorum>, cdk::Error> {
        let application = self.components.operation.lock().await;
        let mint = self.active_mint()?;
        let runtime_config = mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        let public_config = runtime_config.public_config();
        let db = mint.localstore();
        let checkpoint = db
            .get_federation_checkpoint(FederationCheckpointSelector::Id(checkpoint_id))
            .await?
            .ok_or(FederationCheckpointError::Invalid {
                reason: "cannot store a signature for an unknown checkpoint",
            })?;
        checkpoint.validate_against_validated_config(public_config)?;
        if checkpoint.id()? != checkpoint_id || signature.checkpoint_id != checkpoint_id {
            return Err(FederationCheckpointError::Invalid {
                reason: "checkpoint signature lookup binding mismatch",
            }
            .into());
        }
        let member =
            public_config
                .member(signature.signer)
                .ok_or(FederationError::UnknownMember {
                    member_id: signature.signer,
                })?;
        verify_checkpoint_signature_with_metrics(
            signature,
            &checkpoint,
            member,
            runtime_config.member_id(),
            crate::CheckpointSignatureVerificationContext::Formation,
        )?;
        let mut tx = db.begin_transaction().await?;
        tx.add_federation_checkpoint_signature(signature).await?;
        tx.commit().await?;

        let signatures = db
            .get_federation_checkpoint_signatures(checkpoint_id)
            .await?;
        if signatures.len() < usize::from(public_config.threshold_params.consensus_threshold) {
            return Ok(None);
        }
        let quorum = FederationCheckpointQuorum::new(checkpoint, signatures);
        crate::verify_checkpoint_quorum_with_metrics(
            &quorum,
            public_config,
            runtime_config.member_id(),
            crate::CheckpointQuorumVerificationContext::Formation,
        )?;
        drop(application);
        self.persist_checkpoint_quorum(&quorum).await?;
        Ok(Some(quorum))
    }
}

pub fn checkpoint_covers_current_recovery_need(
    checkpoint: &FederationCheckpoint,
    requested_after: u64,
    current_boundary: Option<&FederationCheckpointBoundary>,
    scheduled_sequence: u64,
    scheduled_anchor_id: Option<FederationCheckpointId>,
) -> bool {
    if checkpoint.kind == FederationCheckpointKind::Recovery
        && (checkpoint.scheduled_checkpoint_sequence != scheduled_sequence
            || checkpoint.scheduled_anchor_id != scheduled_anchor_id)
    {
        return false;
    }
    checkpoint.finalized_next_item_index >= requested_after
        || current_boundary.is_some_and(|boundary| {
            let checkpoint_frontier = checkpoint.committed_frontier();
            let boundary_frontier = boundary.committed_frontier();
            checkpoint_frontier.journal == boundary_frontier.journal
                && checkpoint_frontier.application == boundary_frontier.application
        })
}

#[cfg(all(test, feature = "prometheus"))]
mod performance_instrumentation_tests {
    use std::collections::HashSet;

    use super::ScheduledCheckpointCaptureOutcome;

    #[test]
    fn scheduled_capture_outcomes_have_distinct_fixed_work_labels() {
        let labels = ScheduledCheckpointCaptureOutcome::ALL
            .into_iter()
            .map(ScheduledCheckpointCaptureOutcome::work)
            .collect::<HashSet<_>>();

        assert_eq!(labels.len(), ScheduledCheckpointCaptureOutcome::ALL.len());
    }
}
