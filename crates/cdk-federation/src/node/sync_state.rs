//! Synchronization status state machine and catch-up suffix verification helpers.

use cdk::federation::{redact_federation_operator_message, FederationAlephBftError, MemberId};
#[cfg(any(test, feature = "test-utils"))]
use cdk::federation::{
    FederationAlephBftFinalizedItem, FederationError, FederationJournalCatchUpResponse,
    FederationJournalEntry,
};

#[cfg(any(test, feature = "test-utils"))]
pub fn catch_up_response_suffix_for_local_journal(
    local_entries: &[FederationJournalEntry],
    local_next_index: u64,
    response: &FederationJournalCatchUpResponse,
) -> Result<Option<FederationJournalCatchUpResponse>, cdk::Error> {
    if response.from_index >= local_next_index {
        return Ok(Some(response.clone()));
    }

    let local_base_index = local_entries
        .first()
        .map_or(local_next_index, |entry| entry.index);
    let mut suffix_start = 0usize;
    for entry in &response.entries {
        if entry.index >= local_next_index {
            break;
        }
        let offset = entry
            .index
            .checked_sub(local_base_index)
            .and_then(|offset| usize::try_from(offset).ok())
            .ok_or_else(|| {
                cdk::Error::Federation(FederationError::CatchUpIndexMismatch {
                    expected: local_base_index,
                    found: entry.index,
                })
            })?;
        let local_entry = local_entries.get(offset).ok_or_else(|| {
            cdk::Error::Federation(FederationError::CatchUpIndexMismatch {
                expected: entry.index,
                found: local_next_index,
            })
        })?;
        entry.ensure_matches_journal_entry(local_entry)?;
        suffix_start = suffix_start.saturating_add(1);
    }

    if suffix_start >= response.entries.len() {
        return Ok(None);
    }

    let mut suffix = response.clone();
    suffix.from_index = local_next_index;
    suffix.entries = response.entries[suffix_start..].to_vec();
    Ok(Some(suffix))
}

#[cfg(any(test, feature = "test-utils"))]
pub fn aleph_bft_finalized_item_suffix_for_local(
    local_items: &[FederationAlephBftFinalizedItem],
    local_next_item_index: u64,
    response: &FederationJournalCatchUpResponse,
) -> Result<Vec<FederationAlephBftFinalizedItem>, cdk::Error> {
    let local_base_item_index = local_items
        .first()
        .map_or(local_next_item_index, |item| item.accepted_item_index);
    let mut suffix = Vec::new();
    for peer_item in &response.aleph_bft_finalized_items {
        if peer_item.accepted_item_index < local_next_item_index {
            let local_index = peer_item
                .accepted_item_index
                .checked_sub(local_base_item_index)
                .and_then(|index| usize::try_from(index).ok())
                .ok_or_else(|| {
                    cdk::Error::from(FederationAlephBftError::RecoveryItemIndexMismatch {
                        reason: "finalized item precedes the retained base",
                        accepted_item_index: peer_item.accepted_item_index,
                    })
                })?;
            let local_item = local_items.get(local_index).ok_or_else(|| {
                cdk::Error::from(FederationAlephBftError::RecoveryItemIndexMismatch {
                    reason: "missing local finalized item for catch-up overlap",
                    accepted_item_index: peer_item.accepted_item_index,
                })
            })?;
            local_item.ensure_matches(peer_item)?;
        } else {
            suffix.push(peer_item.clone());
        }
    }

    if suffix.is_empty() && !response.aleph_bft_finalized_items_complete {
        return Err(cdk::Error::from(
            FederationAlephBftError::RecoveryItemIndexMismatch {
                reason: "AlephBFT catch-up made no finalized-item progress",
                accepted_item_index: local_next_item_index,
            },
        ));
    }

    Ok(suffix)
}

#[cfg(any(test, feature = "test-utils"))]
pub fn ensure_catch_up_entries_match_recovered_journal(
    recovered_entries: &[FederationJournalEntry],
    response_to_apply: Option<&FederationJournalCatchUpResponse>,
) -> Result<(), cdk::Error> {
    match response_to_apply {
        Some(response) => {
            if response.entries.len() != recovered_entries.len() {
                return Err(cdk::Error::from(
                    FederationAlephBftError::RecoveryCountMismatch {
                        reason: "finalized-item catch-up entry count differs from the response",
                        expected: response.entries.len(),
                        found: recovered_entries.len(),
                    },
                ));
            }
            for (recovered_entry, response_entry) in
                recovered_entries.iter().zip(response.entries.iter())
            {
                response_entry.ensure_matches_journal_entry(recovered_entry)?;
            }
        }
        None => {
            if !recovered_entries.is_empty() {
                return Err(cdk::Error::from(
                    FederationAlephBftError::RecoveryCountMismatch {
                        reason:
                            "finalized-item catch-up recovered entries without response entries",
                        expected: 0,
                        found: recovered_entries.len(),
                    },
                ));
            }
        }
    }

    Ok(())
}

pub fn aleph_bft_catch_up_recovery_mismatch(reason: &'static str) -> cdk::Error {
    FederationAlephBftError::RecoveryMismatch { reason }.into()
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FederationSyncStatus {
    #[default]
    Healthy,
    AwaitingQuorum {
        operation_count: u64,
    },
    Lagging {
        peer: MemberId,
        local_operation_count: u64,
        peer_operation_count: u64,
    },
    CatchingUp {
        peer: MemberId,
    },
    Halted {
        reason: String,
    },
    /// The member still holds federation state, but the history it needs to
    /// catch up lies below every peer's retention floor. It stays halted
    /// until an operator resets it (`cdk-mintd federation reset-member`),
    /// after which it rejoins by state transfer.
    ResetRequired {
        /// The member's local journal frontier when it halted.
        journal_next_index: u64,
    },
}

impl FederationSyncStatus {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Healthy)
    }

    pub fn state_name(&self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::AwaitingQuorum { .. } => "awaiting_quorum",
            Self::Lagging { .. } => "lagging",
            Self::CatchingUp { .. } => "catching_up",
            Self::Halted { .. } => "halted",
            Self::ResetRequired { .. } => "reset_required",
        }
    }

    pub fn peer(&self) -> Option<MemberId> {
        match self {
            Self::Lagging { peer, .. } | Self::CatchingUp { peer } => Some(*peer),
            Self::Healthy
            | Self::AwaitingQuorum { .. }
            | Self::Halted { .. }
            | Self::ResetRequired { .. } => None,
        }
    }

    pub fn local_operation_count(&self) -> Option<u64> {
        match self {
            Self::Lagging {
                local_operation_count,
                ..
            } => Some(*local_operation_count),
            Self::ResetRequired { journal_next_index } => Some(*journal_next_index),
            Self::Healthy
            | Self::AwaitingQuorum { .. }
            | Self::CatchingUp { .. }
            | Self::Halted { .. } => None,
        }
    }

    pub fn peer_operation_count(&self) -> Option<u64> {
        match self {
            Self::Lagging {
                peer_operation_count,
                ..
            } => Some(*peer_operation_count),
            Self::Healthy
            | Self::AwaitingQuorum { .. }
            | Self::CatchingUp { .. }
            | Self::Halted { .. }
            | Self::ResetRequired { .. } => None,
        }
    }

    pub fn operation_count(&self) -> Option<u64> {
        match self {
            Self::AwaitingQuorum { operation_count } => Some(*operation_count),
            Self::Healthy
            | Self::Lagging { .. }
            | Self::CatchingUp { .. }
            | Self::Halted { .. }
            | Self::ResetRequired { .. } => None,
        }
    }

    pub fn not_ready_message(&self) -> String {
        match self {
            Self::Healthy => "federation member is healthy".to_string(),
            Self::AwaitingQuorum { operation_count } => format!(
                "federation member is awaiting a quorum-compatible peer view: operation_count={operation_count}"
            ),
            Self::Lagging {
                peer,
                local_operation_count,
                peer_operation_count,
            } => format!(
                "federation member is lagging behind peer {peer}: local_operations={local_operation_count}, peer_operations={peer_operation_count}"
            ),
            Self::CatchingUp { peer } => {
                format!("federation member is catching up from peer {peer}")
            }
            Self::Halted { reason } => {
                format!(
                    "federation member is halted: {}",
                    redact_federation_operator_message(reason)
                )
            }
            Self::ResetRequired { journal_next_index } => format!(
                "federation member is halted: its history (local journal at {journal_next_index}) \
                 is below every peer's retention floor; stop it, run \
                 `cdk-mintd federation reset-member --confirm-wipe` and start it again \
                 to rejoin by state transfer"
            ),
        }
    }

    /// Whether the member waits for an operator reset.
    pub fn is_reset_required(&self) -> bool {
        matches!(self, Self::ResetRequired { .. })
    }

    /// Whether the member is in a terminal halted state (`Halted` or `ResetRequired`).
    pub fn is_halted(&self) -> bool {
        matches!(self, Self::Halted { .. } | Self::ResetRequired { .. })
    }
}

#[derive(Debug, Clone)]
pub struct FederationSyncState {
    pub status: FederationSyncStatus,
    #[cfg(any(test, feature = "test-utils"))]
    pub transition_stats: FederationSyncTransitionStats,
    status_tx: std::sync::Arc<tokio::sync::watch::Sender<FederationSyncStatus>>,
}

impl Default for FederationSyncState {
    fn default() -> Self {
        let status = FederationSyncStatus::default();
        let (status_tx, _) = tokio::sync::watch::channel(status.clone());
        Self {
            status,
            #[cfg(any(test, feature = "test-utils"))]
            transition_stats: FederationSyncTransitionStats::default(),
            status_tx: std::sync::Arc::new(status_tx),
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FederationSyncTransitionStats {
    pub lagging: u64,
    pub catching_up: u64,
}

impl FederationSyncState {
    pub fn for_aleph_bft() -> Self {
        let status = FederationSyncStatus::AwaitingQuorum { operation_count: 0 };
        let (status_tx, _) = tokio::sync::watch::channel(status.clone());
        Self {
            status,
            #[cfg(any(test, feature = "test-utils"))]
            transition_stats: FederationSyncTransitionStats::default(),
            status_tx: std::sync::Arc::new(status_tx),
        }
    }

    pub fn status(&self) -> FederationSyncStatus {
        self.status.clone()
    }

    pub fn subscribe_status(&self) -> tokio::sync::watch::Receiver<FederationSyncStatus> {
        self.status_tx.subscribe()
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn transition_stats(&self) -> FederationSyncTransitionStats {
        self.transition_stats
    }

    pub fn finish_startup_revalidation(
        &mut self,
        expected: &FederationSyncStatus,
        next: FederationSyncStatus,
    ) {
        if &self.status != expected || self.status.is_reset_required() {
            return;
        }
        self.status = match next {
            FederationSyncStatus::Halted { reason } => FederationSyncStatus::Halted {
                reason: redact_federation_operator_message(&reason),
            },
            status => status,
        };
    }

    pub fn update_status<F>(&mut self, update: F)
    where
        F: FnOnce(&mut Self),
    {
        update(self);
        let _ = self.status_tx.send_if_modified(|current| {
            if *current != self.status {
                *current = self.status.clone();
                true
            } else {
                false
            }
        });
    }

    pub fn mark_lagging(
        &mut self,
        peer: MemberId,
        local_operation_count: u64,
        peer_operation_count: u64,
    ) {
        if self.status.is_reset_required() {
            return;
        }
        #[cfg(any(test, feature = "test-utils"))]
        {
            self.transition_stats.lagging = self.transition_stats.lagging.saturating_add(1);
        }
        self.status = FederationSyncStatus::Lagging {
            peer,
            local_operation_count,
            peer_operation_count,
        };
    }

    pub fn mark_awaiting_quorum(&mut self, operation_count: u64) {
        match self.status {
            FederationSyncStatus::Lagging { .. }
            | FederationSyncStatus::CatchingUp { .. }
            | FederationSyncStatus::Halted { .. }
            | FederationSyncStatus::ResetRequired { .. } => return,
            FederationSyncStatus::Healthy | FederationSyncStatus::AwaitingQuorum { .. } => {}
        }
        self.status = FederationSyncStatus::AwaitingQuorum { operation_count };
    }

    pub fn mark_catching_up(&mut self, peer: MemberId) {
        if self.status.is_reset_required() {
            return;
        }
        #[cfg(any(test, feature = "test-utils"))]
        {
            self.transition_stats.catching_up = self.transition_stats.catching_up.saturating_add(1);
        }
        self.status = FederationSyncStatus::CatchingUp { peer };
    }

    pub fn mark_healthy(&mut self) {
        if self.status.is_reset_required() {
            return;
        }
        self.status = FederationSyncStatus::Healthy;
    }

    pub fn mark_healthy_after_replay(&mut self) {
        if matches!(self.status, FederationSyncStatus::AwaitingQuorum { .. }) {
            self.status = FederationSyncStatus::Healthy;
        }
    }

    pub fn mark_halted(&mut self, reason: String) {
        if self.status.is_reset_required() {
            return;
        }
        let reason = redact_federation_operator_message(&reason);
        self.status = FederationSyncStatus::Halted { reason };
    }

    /// Halt until an operator resets the member. Nothing but a restart
    /// after the reset clears it.
    pub fn mark_reset_required(&mut self, journal_next_index: u64) {
        self.status = FederationSyncStatus::ResetRequired { journal_next_index };
    }
}
