//! Federated Cashu mint node.
//!
//! Owns everything a federation member runs besides its HTTP surface: the
//! AlephBFT consensus session, peer synchronization and catch-up,
//! checkpoints, the federation peer client, DKG execution and the payment and
//! custody workers. `cdk-axum` serves this node's routes.
//!
//! Modules are grouped by domain (`consensus`, `sync`, `dkg`, `custody`,
//! `payments`, `node`, `network`, `setup`).

/// Member-local configuration, degraded states and errors of Bark custody.
#[cfg(feature = "federation-bark")]
pub use cdk_bark::{
    Error as FederatedBarkError, FederatedBarkDegradedReason, FederatedBarkLocalConfig,
    FederatedBarkReceiveSecretAcceptedRef,
};
/// Member-local configuration of the joint on-chain wallet.
#[cfg(feature = "federation-bdk")]
pub use cdk_bitcoin_wallet::FederatedBdkLocalConfig;
/// Random number generator used for DKG messages.
pub use cdk_frost::rand_core::OsRng;

#[doc(hidden)]
pub use cdk::federation::latency;

#[doc(hidden)]
pub mod consensus;
#[doc(hidden)]
pub mod custody;
#[doc(hidden)]
pub mod dkg;
#[doc(hidden)]
pub mod network;
#[doc(hidden)]
pub mod node;
#[doc(hidden)]
pub mod payments;
pub mod setup;
#[doc(hidden)]
pub mod sync;
#[cfg(feature = "test-utils")]
#[doc(hidden)]
pub mod test_support;

pub use self::consensus::aleph_bft_network::CdkAlephBftNetworkInboundQueue;
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub use self::consensus::aleph_bft_session::{
    federation_aleph_bft_live_session_startup_decision,
    halt_federation_aleph_bft_generation_for_test,
    rotate_federation_aleph_bft_live_session_to_next_empty_with_transport,
    start_federation_aleph_bft_live_session_with_config,
    start_federation_aleph_bft_live_session_with_options_and_transport,
    start_federation_aleph_bft_live_session_with_transport, FederationAlephBftLiveSessionOptions,
    FederationAlephBftLiveSessionStartupDecision,
};
pub use self::consensus::aleph_bft_session::{
    halt_current_federation_aleph_bft_session,
    start_federation_aleph_bft_live_session_with_replay_target_and_transport,
    stop_current_federation_aleph_bft_session_for_catch_up, AlephBftSessionSupervisor,
};
#[cfg(feature = "federation-bdk")]
pub use self::custody::broadcast::FederationTransactionBroadcaster;
#[cfg(feature = "federation-bdk")]
pub use self::custody::wallet_liveness::FederationWalletLivenessWorker;
#[doc(hidden)]
pub use self::dkg::admission::{
    federation_dkg_member_admission, run_federation_dkg_cpu_task,
    run_federation_dkg_cpu_task_with_admission, FederationDkgAdmissionState,
    FederationDkgMemberAdmission, FederationDkgMemberRateLimit, FEDERATION_DKG_CPU_ADMISSION,
};
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub use self::dkg::driver::{
    complete_federation_dkg_ceremony, federation_dkg_readiness_required,
    prepare_federation_dkg_participant_state, run_federation_dkg_driver_tick,
    run_federation_dkg_readiness_round, FederationDkgDeliveryTracker,
};
pub use self::dkg::driver::{
    frost_storage_key, spawn_federation_dkg_driver, FederationDkgAutoStartConfig,
    FederationDkgDriverRunConfig, FederationDkgDriverRunOutcome, FederationDkgDriverTickOutcome,
    FederationDkgSecretShareTransportPolicy,
};
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub use self::network::peer_client::FederationRestPeerClient;
#[cfg(feature = "iroh")]
pub use self::network::transport::federation_transport_with_iroh_node;
pub use self::network::transport::{default_federation_transport, FederationTransport};
#[doc(hidden)]
pub use self::node::alerts::{
    federation_invalid_operation_alert_salt, FederationInvalidOperationAlertEvent,
    FederationInvalidOperationAlertTracker, FederationInvalidOperationBucket,
    FederationInvalidOperationBucketState, FederationInvalidOperationSource,
    FederationInvalidOperationSourceKind, FEDERATION_INVALID_OPERATION_ALERT_THRESHOLD,
};
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub use self::node::bootstrap::create_federation_runtime_state;
#[doc(hidden)]
pub use self::node::bootstrap::{
    checkpoint_is_exact_startup_frontier, create_federation_runtime_state_with_wallet,
    historical_entries_referenced_by_finalized_items, FederationCheckpointStartupVerifier,
    FederationRuntimeState,
};
#[cfg(feature = "federation-bdk")]
#[doc(hidden)]
pub use self::node::bootstrap::{
    initialize_accepted_federation_onchain_wallets, initialize_federation_onchain_wallets,
    reconcile_federation_onchain_wallets,
};
pub use self::node::construction::{
    FederationNodeConfig, FederationNodeMode, PreparedFederationNode,
};
#[doc(hidden)]
pub use self::node::mint_state::{
    accepted_federation_journal_entries, federation_submit_response_with_entry,
    is_retryable_federation_apply_error, is_retryable_federation_database_error, FederationNode,
};
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub use self::node::mint_state::{
    should_overlay_local_status_after_aleph_bft_recovery, stale_local_aleph_bft_entries_to_retry,
};
#[doc(hidden)]
pub use self::node::notifications::{
    FederationOperationNotificationState, FederationOperationNotificationStats,
    FederationOperationNotifications, FederationOperationNotifier,
    FederationOperationWaitRegistration, FederationOperationWaiter,
};
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub use self::node::retry::{
    federation_aleph_bft_channel_capacity, FEDERATION_ALEPH_BFT_CHANNEL_CAPACITY_OVERRIDE,
    FEDERATION_ALEPH_BFT_INBOUND_BYTE_BUDGET_OVERRIDE,
    FEDERATION_APPLY_RETRY_BUDGET_OVERRIDE_MILLIS,
};
#[doc(hidden)]
pub use self::node::retry::{
    federation_aleph_bft_inbound_byte_budget, federation_apply_retry_budget,
    retry_transient_storage, validate_federation_submit_response,
    FederationAlephBftLiveSessionState, FederationAlephBftLiveSessionTaskHandle,
    FederationAlephBftNetworkInboundHandle, FederationAlephBftNetworkInboundState,
    FederationConsensusHandle, FederationDkgMemberAdmissionHandle,
    FederationInvalidOperationAlertHandle, FederationNotificationHandle,
    FederationRestAdmissionHandle, FederationSequenceHandle, FederationSyncHandle,
    TransientRetryFailure, FEDERATION_ALEPH_BFT_CHANNEL_CAPACITY,
    FEDERATION_ALEPH_BFT_INBOUND_BYTE_BUDGET, FEDERATION_APPLY_RETRY_BUDGET,
    FEDERATION_APPLY_RETRY_INITIAL_DELAY, FEDERATION_APPLY_RETRY_MAX_DELAY,
};
pub use self::node::runtime::{
    apply_federation_journal_entry_for_replay, FederationFinalityMode, FederationMemberContext,
    FederationMembership, FederationNodeRuntime,
};
pub use self::node::services::{FederationServices, RunningFederationServices};
#[cfg(feature = "prometheus")]
pub use self::node::status::u64_to_i64_saturating;
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub use self::node::status::{federation_completed_operation_uuid, materialized_state_digest};
#[doc(hidden)]
pub use self::node::status::{
    local_finalized_item_cursor, local_peer_order_status,
    local_peer_order_status_with_latest_operation_status, local_peer_status,
    local_peer_status_with_materialized_rows, materialized_state_snapshot, usize_to_u64_saturating,
};
#[doc(hidden)]
pub use self::node::sync_state::{
    aleph_bft_catch_up_recovery_mismatch, FederationSyncState, FederationSyncStatus,
};
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub use self::node::sync_state::{
    aleph_bft_finalized_item_suffix_for_local, catch_up_response_suffix_for_local_journal,
    ensure_catch_up_entries_match_recovered_journal, FederationSyncTransitionStats,
};
#[doc(hidden)]
pub use self::payments::observation::payment_observation_report_summaries;
pub use self::payments::observation::FederationPaymentObserver;
#[cfg(feature = "prometheus")]
#[doc(hidden)]
pub use self::sync::checkpoint_metrics::{
    record_checkpoint_quorum_verification_performance,
    record_checkpoint_signature_verification_performance,
};
#[doc(hidden)]
pub use self::sync::checkpoint_metrics::{
    verify_checkpoint_quorum_with_metrics, CheckpointQuorumVerificationContext,
    CheckpointSignatureVerificationContext,
};
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub use self::sync::sync_config::{
    federation_peer_sync_disabled_value, federation_peer_sync_initial_delay,
    federation_peer_sync_interval, federation_reconnect_backoff_delay,
    FederationPeerReconnectBackoff,
};
pub use self::sync::sync_config::{FederationPeerSyncConfig, FederationPeerSyncConfigError};
pub use self::sync::sync_loop::spawn_federation_peer_sync_loop_with_config;
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub use self::sync::sync_loop::{
    exchange_checkpoint_round, run_federation_peer_sync_round,
    run_federation_peer_sync_round_with_backoff,
};

/// Bark operation codecs and the Bark payment drivers this node runs.
#[doc(hidden)]
#[cfg(feature = "federation-bark")]
pub use cdk_bark::{
    advance_federated_bark_melt_quote, advance_federated_bark_melt_quote_from_evidence_delivery,
    advance_federated_bark_mint_quote, advance_federated_bark_mint_quote_from_evidence_delivery,
    advance_federated_bark_receive_intent, bark_application, bark_federation_operation,
    bark_operation, federated_bark_quote_id, federation_bark_ready_indexed_projection,
    federation_bark_recovery_indexed_projection, prepare_federated_bark_mint_quote,
    reconcile_federation_bark_runtime, retry_federated_bark_maintenance_action,
    submit_federated_bark_melt_with_plan,
};

pub(crate) const FEDERATION_DISABLE_PEER_SYNC_ENV_VAR: &str = "CDK_FEDERATION_DISABLE_PEER_SYNC";
