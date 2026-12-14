//! Local peer status and materialized-state snapshot helpers.

#[cfg(feature = "prometheus")]
use std::collections::BTreeMap;

#[cfg(feature = "federation-bdk")]
use cdk::federation::FederationWalletRecoveryStatus;
use cdk::federation::{
    FederationAlephBftBackupStatus, FederationCheckpointKind, FederationCheckpointQuorumSummary,
    FederationCheckpointStatus, FederationCheckpointSummary, FederationError,
    FederationLocalStatusResponse, FederationMaterializedStateRowFingerprint,
    FederationMaterializedStateSnapshot, FederationOperationStatus, FederationPeerStatus,
    FEDERATION_REST_API_VERSION,
};
use cdk_common::database::mint::FederationCheckpointSelector;

use super::mint_state::FederationNode;
use crate::payments::observation::payment_observation_report_summaries;

#[doc(hidden)]
pub async fn local_peer_status(state: &FederationNode) -> anyhow::Result<FederationPeerStatus> {
    let mut status = local_peer_order_status(state).await?;
    let frontier = state
        .mint
        .localstore()
        .get_federation_checkpoint_frontier()
        .await?;
    status.application_digest = Some(frontier.application_digest);
    status.latest_audited_checkpoint_id = frontier.latest_audited_checkpoint_id;
    status.materialized_state_digest = frontier.latest_materialized_state_digest;
    if let Some(runtime_config) = state.mint.federation_config() {
        if let Ok(attestation) = runtime_config.sign_time_attestation(cdk::util::unix_time()) {
            status.time_attestation = Some(attestation);
        }
    }
    Ok(status)
}

#[doc(hidden)]
pub async fn local_peer_order_status(
    state: &FederationNode,
) -> anyhow::Result<FederationPeerStatus> {
    Ok(local_peer_order_status_with_latest_operation_status(state)
        .await?
        .0)
}

#[doc(hidden)]
pub async fn local_peer_order_status_with_latest_operation_status(
    state: &FederationNode,
) -> anyhow::Result<(FederationPeerStatus, Option<FederationOperationStatus>)> {
    let runtime_config =
        state
            .mint
            .federation_config()
            .ok_or(FederationError::RuntimeUnavailable {
                component: "mint configuration",
            })?;
    let tip = state.mint.localstore().get_federation_journal_tip().await?;
    let (mut status, latest_operation_status) = match tip {
        Some(tip) => {
            let operation_count = tip
                .index
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("federation journal index overflow"))?;
            (
                FederationPeerStatus::new(
                    runtime_config.federation_id(),
                    runtime_config.member_id(),
                    operation_count,
                    Some(tip.index),
                    tip.order_digest,
                ),
                Some(tip.status),
            )
        }
        None => (
            FederationPeerStatus::new(
                runtime_config.federation_id(),
                runtime_config.member_id(),
                0,
                None,
                cdk::federation::FederationJournalDigest::genesis(),
            ),
            None,
        ),
    };
    let next_item_index = local_finalized_item_cursor(state).await?;
    let recovery_cursor = state
        .federation
        .consensus()
        .ok_or(FederationError::RuntimeUnavailable {
            component: "AlephBFT consensus",
        })?
        .lock()
        .await
        .aleph_bft_recovery_cursor()?;
    status = status
        .with_aleph_bft_next_item_index(next_item_index)
        .with_aleph_bft_next_unit_index_by_member(recovery_cursor.next_unit_index_by_member)
        .with_aleph_bft_session(recovery_cursor.session);
    Ok((status, latest_operation_status))
}

#[doc(hidden)]
pub async fn local_peer_status_with_materialized_rows(
    state: &FederationNode,
) -> anyhow::Result<(
    FederationPeerStatus,
    Vec<FederationMaterializedStateRowFingerprint>,
)> {
    let mut status = local_peer_status(state).await?;
    #[cfg(feature = "prometheus")]
    let digest_started_at = std::time::Instant::now();
    let snapshot = materialized_state_snapshot(state).await?;
    let digest = snapshot.digest()?;
    #[cfg(feature = "prometheus")]
    cdk_prometheus::METRICS.record_federation_checkpoint_duration(
        &status.member_id.to_string(),
        cdk_prometheus::FederationCheckpointOperation::MaterializedStateDigest,
        digest_started_at.elapsed().as_secs_f64(),
    );
    // This digest describes the current full-row snapshot, not the older checkpoint
    // audit cached in `local_peer_status`. Exact cross-member comparison is therefore
    // only meaningful while writes are quiesced: the snapshot and frontier reads are
    // deliberately bounded but are not one atomic database observation.
    status.latest_audited_checkpoint_id = None;
    status.materialized_state_digest = Some(digest);
    let materialized_state_rows = snapshot.row_fingerprints()?;
    Ok((status, materialized_state_rows))
}

#[doc(hidden)]
pub async fn local_finalized_item_cursor(state: &FederationNode) -> anyhow::Result<u64> {
    if let Some(status) = state.federation_aleph_bft_status().await {
        return Ok(status.next_item_index);
    }

    #[cfg(any(test, feature = "test-utils"))]
    return Ok(0);

    #[cfg(not(any(test, feature = "test-utils")))]
    return Err(FederationError::RuntimeUnavailable {
        component: "AlephBFT consensus status",
    }
    .into());
}

#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub async fn materialized_state_digest(
    state: &FederationNode,
    _entries: &[cdk::federation::FederationJournalEntry],
) -> anyhow::Result<cdk::federation::FederationMaterializedStateDigest> {
    Ok(materialized_state_snapshot(state).await?.digest()?)
}

#[doc(hidden)]
pub async fn materialized_state_snapshot(
    state: &FederationNode,
) -> anyhow::Result<FederationMaterializedStateSnapshot> {
    Ok(state.mint.federation_materialized_state_snapshot().await?)
}

#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub fn federation_completed_operation_uuid(
    operation_id: cdk::federation::FederationOperationId,
) -> uuid::Uuid {
    let bytes = operation_id.to_bytes();
    let mut uuid = [0_u8; 16];
    uuid.copy_from_slice(&bytes[..16]);
    uuid::Uuid::from_bytes(uuid)
}

/// Converts a count to `u64`, saturating on platforms where `usize` is wider.
pub fn usize_to_u64_saturating(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

/// Converts a `u64` to `i64`, saturating at `i64::MAX`.
#[cfg(feature = "prometheus")]
pub fn u64_to_i64_saturating(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

impl FederationNode {
    /// Assemble the complete local operator status snapshot and update Prometheus gauges.
    pub async fn local_status_response(
        &self,
        include_materialized_rows: bool,
    ) -> anyhow::Result<FederationLocalStatusResponse> {
        let (peer_status, materialized_state_rows) = if include_materialized_rows {
            local_peer_status_with_materialized_rows(self).await?
        } else {
            (local_peer_status(self).await?, Vec::new())
        };
        let sync_status = self.federation_sync_status().await.unwrap_or_default();
        let checkpoint = federation_checkpoint_status(self).await?;
        let payment_observation_reports = payment_observation_report_summaries(self).await?;
        let pending_mempool_items = self.federation.pending_mempool_len().await;
        let notification_stats = self.federation_operation_notification_stats();
        let aleph_bft_status = self.federation_aleph_bft_status().await;
        let aleph_bft_live_session_active = self.federation_aleph_bft_live_session_active().await;
        let aleph_bft_network_inbound_active =
            self.federation_aleph_bft_network_inbound_active().await;
        let invalid_operation_alerts = self.federation_invalid_operation_alert_summaries().await;
        #[cfg(feature = "federation-bdk")]
        let onchain_wallets = self.federation_onchain_wallet_statuses().await;
        #[cfg(not(feature = "federation-bdk"))]
        let onchain_wallets = Vec::new();
        #[cfg(feature = "federation-bdk")]
        let wallet_recovery = federation_wallet_recovery_status(self).await?;
        #[cfg(not(feature = "federation-bdk"))]
        let wallet_recovery = None;
        #[cfg(feature = "federation-bdk")]
        let wallet_liveness = match self
            .mint
            .federation_config()
            .and_then(|runtime| runtime.public_config().frost_wallet.as_ref())
            .is_some()
            .then(|| self.federation.wallet_liveness.clone())
        {
            Some(worker) => Some(worker.status().await),
            None => None,
        };
        #[cfg(not(feature = "federation-bdk"))]
        let wallet_liveness = None;
        #[cfg(feature = "federation-bdk")]
        let wallet_operator =
            federation_wallet_operator_status(self, wallet_liveness.as_ref()).await?;
        #[cfg(not(feature = "federation-bdk"))]
        let wallet_operator = None;
        #[cfg(feature = "federation-bark")]
        let application_operators = {
            let mut application_operators = std::collections::BTreeMap::new();
            if let Some(bark) = federation_bark_operator_status(self).await? {
                #[cfg(feature = "prometheus")]
                record_bark_operator_metrics(&peer_status.member_id.to_string(), &bark);
                application_operators.insert("bark".to_owned(), serde_json::to_value(bark)?);
            }
            application_operators
        };
        #[cfg(not(feature = "federation-bark"))]
        let application_operators = std::collections::BTreeMap::<String, serde_json::Value>::new();
        let response = FederationLocalStatusResponse {
            version: FEDERATION_REST_API_VERSION,
            peer_status,
            sync_state: sync_status.state_name().to_string(),
            sync_ready: sync_status.is_ready(),
            sync_message: sync_status.not_ready_message(),
            sync_peer: sync_status.peer(),
            sync_local_operation_count: sync_status.local_operation_count(),
            sync_peer_operation_count: sync_status.peer_operation_count(),
            sync_operation_count: sync_status.operation_count(),
            pending_mempool_items: usize_to_u64_saturating(pending_mempool_items),
            pending_response_waiters: usize_to_u64_saturating(
                notification_stats.pending_response_waiters,
            ),
            response_cache_items: usize_to_u64_saturating(notification_stats.response_cache_items),
            response_cache_lookups: notification_stats.response_cache_lookups,
            response_cache_hits: notification_stats.response_cache_hits,
            response_cache_hit_rate_bps: response_cache_hit_rate_bps(
                notification_stats.response_cache_hits,
                notification_stats.response_cache_lookups,
            ),
            duplicate_submissions: notification_stats.duplicate_submissions,
            duplicate_pending_waiter_joins: notification_stats.duplicate_pending_waiter_joins,
            checkpoint,
            payment_observation_reports,
            aleph_bft_status,
            aleph_bft_live_session_active,
            aleph_bft_network_inbound_active,
            materialized_state_rows,
            invalid_operation_alerts,
            onchain_wallets,
            wallet_recovery,
            wallet_liveness,
            wallet_operator,
            application_operators,
        };
        #[cfg(feature = "prometheus")]
        record_federation_local_status_metrics(&response);
        Ok(response)
    }
}

#[cfg(feature = "federation-bark")]
async fn federation_bark_operator_status(
    state: &FederationNode,
) -> anyhow::Result<Option<cdk::federation::FederationBarkOperatorStatus>> {
    let Some(runtime) = state.federation.bark_runtime() else {
        return Ok(None);
    };
    let projection = state.mint.federation_bark_projection_snapshot().await?;
    let accepted_frontier = projection.frontier().unwrap_or(0);
    let protocols = match state.federation.frost_signing() {
        Some(signing) => {
            signing
                .operator_protocol_status(runtime.scope().root_key_epoch())
                .await?
        }
        None => cdk::federation::FederationBarkProtocolStatus::default(),
    };
    let chain_tip_height = runtime.chain_tip_height().await.ok();
    Ok(Some(
        runtime
            .operator_status(accepted_frontier, &projection, protocols, chain_tip_height)
            .await?,
    ))
}

async fn federation_checkpoint_status(
    state: &FederationNode,
) -> Result<FederationCheckpointStatus, cdk::Error> {
    let db = state.mint.localstore();
    let frontier = db.get_federation_checkpoint_frontier().await?;
    let latest_scheduled_checkpoint = db
        .get_federation_checkpoint(FederationCheckpointSelector::Latest(
            FederationCheckpointKind::Scheduled,
        ))
        .await?
        .as_ref()
        .map(FederationCheckpointSummary::from_checkpoint)
        .transpose()?;
    let latest_scheduled_quorum = db
        .get_federation_checkpoint_quorum(FederationCheckpointSelector::Latest(
            FederationCheckpointKind::Scheduled,
        ))
        .await?
        .as_ref()
        .map(FederationCheckpointQuorumSummary::from_stored_quorum)
        .transpose()?;
    let latest_recovery_quorum = db
        .get_federation_checkpoint_quorum(FederationCheckpointSelector::Latest(
            FederationCheckpointKind::Recovery,
        ))
        .await?
        .as_ref()
        .map(FederationCheckpointQuorumSummary::from_stored_quorum)
        .transpose()?;
    let trusted_checkpoint = db
        .get_federation_checkpoint_quorum(FederationCheckpointSelector::Trusted)
        .await?
        .as_ref()
        .map(FederationCheckpointQuorumSummary::from_stored_quorum)
        .transpose()?;
    let trusted_journal_next_index = trusted_checkpoint
        .as_ref()
        .map_or(0, |trusted| trusted.checkpoint.frontier.journal.next_index);
    let active_session_backup = match db.get_federation_aleph_bft_active_session().await? {
        Some(session) => {
            let metadata = db.get_federation_aleph_bft_backup_metadata(session).await?;
            Some(FederationAlephBftBackupStatus {
                session,
                chunk_count: metadata.chunk_count,
                total_bytes: metadata.total_bytes,
            })
        }
        None => None,
    };

    Ok(FederationCheckpointStatus {
        lag_from_trusted_checkpoint: frontier
            .journal_next_index
            .saturating_sub(trusted_journal_next_index),
        frontier,
        latest_scheduled_checkpoint,
        latest_scheduled_quorum,
        latest_recovery_quorum,
        trusted_checkpoint,
        retained_recovery_floor: Default::default(),
        active_session_backup,
    })
}

#[cfg(feature = "federation-bdk")]
async fn federation_wallet_operator_status(
    state: &FederationNode,
    liveness: Option<&cdk::federation::FederationWalletLivenessStatus>,
) -> Result<Option<cdk::federation::FederationWalletOperatorStatus>, cdk::Error> {
    let Some(runtime) = state.mint.effective_federation_config().await? else {
        return Ok(None);
    };
    let Some(wallet) = runtime.public_config().frost_wallet.as_ref() else {
        return Ok(None);
    };
    let addresses = state.mint.federation_address_allocation_state().await?;
    let chain = state.mint.federation_chain_observation_state().await?;
    let transactions = state.mint.federation_transaction_state().await?;
    let default_liveness = cdk::federation::FederationWalletLivenessStatus::default();
    Ok(Some(
        cdk::federation::FederationWalletOperatorStatus::from_states(
            wallet,
            &addresses,
            &chain,
            &transactions,
            liveness.unwrap_or(&default_liveness),
        )?,
    ))
}

#[cfg(feature = "federation-bdk")]
async fn federation_wallet_recovery_status(
    state: &FederationNode,
) -> Result<Option<FederationWalletRecoveryStatus>, cdk::Error> {
    let Some(runtime) = state.mint.federation_config() else {
        return Ok(None);
    };
    if runtime.public_config().frost_wallet.is_none() {
        return Ok(None);
    }
    let addresses = state.mint.federation_address_allocation_state().await?;
    let chain = state.mint.federation_chain_observation_state().await?;
    let transactions = state.mint.federation_transaction_state().await?;
    Ok(Some(FederationWalletRecoveryStatus::from_states(
        &addresses,
        &chain,
        &transactions,
    )?))
}

fn response_cache_hit_rate_bps(hits: u64, lookups: u64) -> u64 {
    if lookups == 0 {
        return 0;
    }

    let bounded_hits = hits.min(lookups);
    let rate = u128::from(bounded_hits) * 10_000 / u128::from(lookups);
    u64::try_from(rate).unwrap_or(10_000)
}

#[cfg(feature = "prometheus")]
fn record_federation_local_status_metrics(response: &FederationLocalStatusResponse) {
    const SYNC_STATES: &[&str] = &[
        "healthy",
        "awaiting_quorum",
        "lagging",
        "catching_up",
        "halted",
    ];
    const PAYMENT_REPORT_STATUSES: &[&str] =
        &["empty", "awaiting_quorum", "quorum_reached", "conflicting"];
    const PAYMENT_REPORT_ACTIONS: &[&str] = &["none", "inspect"];
    const BROADCAST_HEALTH: &[&str] = &[
        "idle",
        "awaiting_authorization",
        "broadcasting",
        "confirming",
        "degraded",
    ];

    let member = response.peer_status.member_id.to_string();
    cdk_prometheus::METRICS.set_federation_consensus_operation_count(
        &member,
        u64_to_i64_saturating(response.peer_status.operation_count),
    );
    cdk_prometheus::METRICS.set_federation_pending_mempool_items(
        &member,
        u64_to_i64_saturating(response.pending_mempool_items),
    );
    cdk_prometheus::METRICS.set_federation_sync_ready(&member, response.sync_ready);
    for state in SYNC_STATES {
        cdk_prometheus::METRICS.set_federation_sync_state(
            &member,
            state,
            *state == response.sync_state,
        );
    }
    cdk_prometheus::METRICS.set_federation_checkpoint_lag_operations(
        &member,
        u64_to_i64_saturating(response.checkpoint.lag_from_trusted_checkpoint),
    );
    for status in PAYMENT_REPORT_STATUSES {
        for action in PAYMENT_REPORT_ACTIONS {
            cdk_prometheus::METRICS
                .set_federation_payment_observation_report_count(&member, status, action, 0);
        }
    }

    let mut report_counts = BTreeMap::<(String, String), i64>::new();
    for report in &response.payment_observation_reports {
        let status = report.status.to_string();
        let action = report.recommended_action.to_string();
        *report_counts.entry((status, action)).or_insert(0) += 1;
    }
    for ((status, action), count) in report_counts {
        cdk_prometheus::METRICS
            .set_federation_payment_observation_report_count(&member, &status, &action, count);
    }

    if let Some(wallet) = &response.wallet_operator {
        for utxo in &wallet.utxos {
            cdk_prometheus::METRICS.set_federation_wallet_utxos(
                &member,
                &utxo.state.to_string(),
                u64_to_i64_saturating(utxo.count),
                u64_to_i64_saturating(utxo.value_sat),
            );
        }
        for phase in &wallet.operation_phases {
            cdk_prometheus::METRICS.set_federation_wallet_operation_phase(
                &member,
                &phase.phase.to_string(),
                u64_to_i64_saturating(phase.count),
            );
        }
        cdk_prometheus::METRICS.set_federation_wallet_revealed_count(
            &member,
            "external",
            u64_to_i64_saturating(wallet.external_revealed_count),
        );
        cdk_prometheus::METRICS.set_federation_wallet_revealed_count(
            &member,
            "internal",
            u64_to_i64_saturating(wallet.internal_revealed_count),
        );
        cdk_prometheus::METRICS.set_federation_wallet_liveness(
            &member,
            u64_to_i64_saturating(wallet.pending_batches),
            u64_to_i64_saturating(wallet.signing_attempts),
            u64_to_i64_saturating(wallet.signing_failures),
        );
        for health in BROADCAST_HEALTH {
            cdk_prometheus::METRICS.set_federation_wallet_broadcast_health(
                &member,
                health,
                *health == wallet.broadcast_health.to_string(),
            );
        }
        cdk_prometheus::METRICS.set_federation_wallet_broadcast_failures(
            &member,
            u64_to_i64_saturating(wallet.broadcast_failures),
        );
    }
}

#[cfg(all(feature = "prometheus", feature = "federation-bark"))]
fn record_bark_operator_metrics(
    member: &str,
    bark: &cdk::federation::FederationBarkOperatorStatus,
) {
    for readiness in ["ready", "behind_consensus", "degraded"] {
        cdk_prometheus::METRICS.set_federation_bark_readiness(
            member,
            readiness,
            readiness == bark.readiness,
        );
    }
    cdk_prometheus::METRICS.set_federation_bark_projection_lag(
        member,
        u64_to_i64_saturating(bark.projection_lag_operations),
    );
    for vtxo in &bark.vtxos {
        cdk_prometheus::METRICS.set_federation_bark_vtxos(
            member,
            vtxo.state.as_str(),
            u64_to_i64_saturating(vtxo.count),
            u64_to_i64_saturating(vtxo.value_sat),
        );
    }
    let mut action_phases = BTreeMap::<&'static str, (u64, u64)>::new();
    for phase in cdk::federation::FederationBarkSemanticPhase::ALL {
        action_phases.insert(phase.as_str(), (0, 0));
    }
    for action in &bark.actions {
        let phase = action.phase.as_str();
        let (count, max_age) = action_phases.entry(phase).or_default();
        *count = count.saturating_add(1);
        *max_age = (*max_age).max(action.age_operations);
    }
    for (phase, (count, max_age)) in action_phases {
        cdk_prometheus::METRICS.set_federation_bark_action_phase(
            member,
            phase,
            u64_to_i64_saturating(count),
            u64_to_i64_saturating(max_age),
        );
    }
    cdk_prometheus::METRICS.set_federation_bark_exposure(
        member,
        "expiring",
        bark.expiring_vtxo_count
            .map(u64_to_i64_saturating)
            .unwrap_or(-1),
        bark.expiring_value_sat
            .map(u64_to_i64_saturating)
            .unwrap_or(-1),
    );
    cdk_prometheus::METRICS.set_federation_bark_exposure(
        member,
        "ambiguous",
        u64_to_i64_saturating(bark.ambiguous_action_count),
        u64_to_i64_saturating(bark.ambiguous_value_sat),
    );
    cdk_prometheus::METRICS.set_federation_bark_exposure(
        member,
        "recovery_required",
        u64_to_i64_saturating(bark.recovery_required_action_count),
        u64_to_i64_saturating(bark.recovery_required_value_sat),
    );
    cdk_prometheus::METRICS.set_federation_bark_exposure(
        member,
        "signer_retry",
        u64_to_i64_saturating(bark.signer_retry_action_count),
        0,
    );
    for (protocol, count) in [
        ("frost", bark.protocols.ordinary_frost_nonterminal),
        ("virtual_musig2", bark.protocols.virtual_musig2_nonterminal),
        ("threshold_dh", bark.protocols.threshold_dh_nonterminal),
        ("aggregate_result", bark.protocols.aggregate_results_cached),
    ] {
        cdk_prometheus::METRICS.set_federation_bark_protocol_records(
            member,
            protocol,
            u64_to_i64_saturating(count),
        );
    }
    for (coverage, count) in [
        ("accepted", bark.receive_secrets.accepted_actions),
        (
            "locally_acknowledged",
            bark.receive_secrets.acknowledged_by_local_member,
        ),
        ("locally_retained", bark.receive_secrets.locally_retained),
        (
            "missing_acknowledged_nonterminal",
            bark.receive_secrets.missing_acknowledged_nonterminal,
        ),
    ] {
        cdk_prometheus::METRICS.set_federation_bark_receive_secret_coverage(
            member,
            coverage,
            u64_to_i64_saturating(count),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::response_cache_hit_rate_bps;

    #[test]
    fn response_cache_hit_rate_handles_zero_and_fractional_lookups() {
        assert_eq!(response_cache_hit_rate_bps(0, 0), 0);
        assert_eq!(response_cache_hit_rate_bps(0, 7), 0);
        assert_eq!(response_cache_hit_rate_bps(3, 7), 4285);
        assert_eq!(response_cache_hit_rate_bps(7, 7), 10_000);
        assert_eq!(response_cache_hit_rate_bps(9, 7), 10_000);
    }
}
