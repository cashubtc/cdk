//! Member-local Bark wallet runtime and bounded readiness reporting.

use core::fmt;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::Duration;

use bark::actions::lightning::receive::minimum_lightning_receive_cltv_delta;
use bark::custody::{KeySourceDescriptor, KeySourceKind, VtxoCustody, VtxoKeyLocator};
use bark::federation::FederationWallet;
use bark::{OpenWalletArgs, Wallet, WalletProperties};
use bitcoin::secp256k1::PublicKey;
use cdk_bitcoin_wallet::{FederatedBdkWallet, FederatedWalletConfig, FederatedWalletScope};
use cdk_common::federation::{
    FederationConfig, FederationJournalEntry, FederationOperationId, FederationOperationStatus,
    MemberId, FEDERATION_MAX_DERIVATION_INDEX,
};
use cdk_common::mint::{MeltPaymentRequest, MeltQuote};
use cdk_common::{CurrencyUnit, MeltQuoteState};
use cdk_federation_bark::{
    ark_server_commitment, federation_bark_next_actor, federation_bark_recovery_application,
    federation_bark_signer_set_for_attempt, validate_federation_bark_operation,
    FederationBarkActionId, FederationBarkActionKind, FederationBarkActionPlan,
    FederationBarkActionRecord, FederationBarkActionStatus, FederationBarkActionTransition,
    FederationBarkArtifact, FederationBarkDigest, FederationBarkFrostApplicationConfig,
    FederationBarkMemberObservation, FederationBarkOperation, FederationBarkOperatorStatus,
    FederationBarkPolicyConfig, FederationBarkProjectionSnapshot, FederationBarkProtocolStatus,
    FederationBarkReceiveSecretCoverage, FederationBarkSemanticPhase, FederationBarkVtxoLocator,
    FederationBarkVtxoState, FederationBarkVtxoStatusCount, FederationBarkVtxoTransition,
    FEDERATION_BARK_OPERATOR_STATUS_VERSION,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock};

mod codec;
mod incoming;
mod maintenance;
mod onchain_recovery;
mod outgoing;

use crate::projection_index::{BarkProjectionCache, IndexedBarkProjection};
use crate::{
    CdkFrostVtxoCustody, Error, FederatedBarkCustodyClient, FederatedBarkLimits,
    FederatedBarkLocalConfig, FederatedBarkMaintenanceControls, FederatedBarkReceiveSecretStore,
    FederatedBarkScope, ValidatedFederatedBarkConfig,
};

/// Keep one long-poll below the payment observer's durable attempt lease.
///
/// The Ark server normally wakes this immediately from its payment-update
/// channel. Bounding it prevents abandoned invoices or stalled server calls
/// from monopolizing a federation worker; the coordinator reconnects quickly.
const BARK_PAYMENT_UPDATE_WAIT: Duration = Duration::from_secs(4);

/// Whether member-local Bark state can serve an accepted frontier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederatedBarkReadiness {
    /// Local projection is valid and at or beyond the requested frontier.
    Ready,
    /// Local projection is valid but has not replayed the requested frontier.
    BehindConsensus,
    /// Local state or a required dependency is unavailable.
    Degraded,
}

impl FederatedBarkReadiness {
    /// Stable operator and metrics label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::BehindConsensus => "behind_consensus",
            Self::Degraded => "degraded",
        }
    }
}

/// Bounded reason for degraded operation; never an external error message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederatedBarkDegradedReason {
    /// Bark's member-local execution wallet is unavailable.
    WalletUnavailable,
    /// Deterministic accepted-state projection is invalid.
    ProjectionInvalid,
    /// The selected participant set cannot satisfy the operation.
    ParticipantsUnavailable,
    /// Failed outgoing value requires accepted revocation or emergency exit.
    RecoveryRequired,
    /// Bark's independently scoped on-chain fee reserve cannot fund recovery.
    RecoveryFeeReserveInsufficient,
}

impl FederatedBarkDegradedReason {
    /// Stable redacted operator label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WalletUnavailable => "wallet_unavailable",
            Self::ProjectionInvalid => "projection_invalid",
            Self::ParticipantsUnavailable => "participants_unavailable",
            Self::RecoveryRequired => "recovery_required",
            Self::RecoveryFeeReserveInsufficient => "recovery_fee_reserve_insufficient",
        }
    }
}

/// Public, redacted runtime status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederatedBarkRuntimeStatus {
    /// Current readiness for the requested frontier.
    pub readiness: FederatedBarkReadiness,
    /// Highest locally replayed accepted frontier.
    pub local_frontier: u64,
    /// Bounded degraded reason, if any.
    pub degraded_reason: Option<FederatedBarkDegradedReason>,
}

/// Consensus transitions produced by one accepted incoming claim execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FederatedBarkReceiveClaimOutcome {
    /// The preimage boundary and spendable output were both proven locally.
    Claimed {
        /// Point-of-no-return transition for the accepted inputs.
        preimage_disclosed: FederationBarkActionTransition,
        /// Exact locally verified result finalized after the disclosure
        /// transition itself is accepted.
        result: Box<FederatedBarkReceiveClaimResult>,
    },
    /// The point of no return is durable but the Ark result is ambiguous.
    RecoveryRequired {
        /// Transition that prevents the receive from reverting to unpaid.
        preimage_disclosed: FederationBarkActionTransition,
        /// Custody requires a new consensus-authorized signing attempt.
        /// Disclosure must be accepted before advancing that attempt.
        signer_unavailable: bool,
    },
}

/// Consensus-selected execution fields for an exact receive-claim proposal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FederatedBarkReceiveClaimProposal {
    /// Member authorized to execute the accepted attempt.
    pub actor: MemberId,
    /// Sorted eligible FROST signer set.
    pub signer_set: Vec<MemberId>,
    /// Non-zero custody attempt.
    pub attempt: u32,
    /// Consensus-allocated locator for the claimed output.
    pub output_locator: FederationBarkVtxoLocator,
}

/// Consensus-selected non-economic fields for a pure outgoing plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FederatedBarkSendProposal {
    /// Member authorized to execute the accepted first attempt.
    pub actor: MemberId,
    /// Sorted eligible FROST signer set.
    pub signer_set: Vec<MemberId>,
    /// Non-zero custody attempt.
    pub attempt: u32,
    /// Absolute outgoing HTLC expiry derived from Bark's live Ark view.
    pub expires_at: u32,
}

/// One selected member's terminal check for an accepted outgoing Lightning payment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FederatedBarkSendTerminalStatus {
    /// Bark has not observed a terminal result yet.
    Pending,
    /// The Ark server returned typed `NotFound`, so a selected fallback may
    /// submit the exact idempotent request fixed by accepted HTLC state.
    Missing,
    /// Bark verified the invoice preimage and constructed the exact success
    /// transition authorized by the accepted send plan.
    Succeeded(Box<FederationBarkActionTransition>),
    /// Bark reported terminal failure and constructed this member's independent
    /// failure observation. Federation failure still requires threshold
    /// matching observations.
    Failed(FederationBarkMemberObservation),
}

/// Result of driving one already accepted refresh plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FederatedBarkRefreshOutcome {
    /// The Ark round remains unconfirmed and must be retried by the same plan.
    Pending,
    /// Exact confirmed replacement value ready for consensus admission.
    Completed(Box<FederationBarkActionTransition>),
}

/// Result of driving one already accepted emergency-exit plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FederatedBarkExitOutcome {
    /// Registration or publication is still pending.
    Pending,
    /// Exact final-drain publication ready for consensus admission.
    Published(Box<FederationBarkActionTransition>),
}

/// Exact cryptographic claim result retained between the two ordered result
/// transitions. Fields remain private so callers cannot forge terminal value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FederatedBarkReceiveClaimResult {
    plan_operation_id: FederationOperationId,
    custody_operation_id: FederationOperationId,
    action_id: FederationBarkActionId,
    quote: String,
    payment_hash: FederationBarkDigest,
    attempt: u32,
    signer_set: Vec<MemberId>,
    input_transitions: Vec<FederationBarkVtxoTransition>,
    output_transitions: Vec<FederationBarkVtxoTransition>,
    artifacts: Vec<FederationBarkArtifact>,
    result_hash: FederationBarkDigest,
    amount: cdk_common::Amount,
}

impl FederatedBarkReceiveClaimResult {
    /// Exact output value already validated by Bark while executing the claim.
    #[must_use]
    pub const fn amount(&self) -> cdk_common::Amount {
        self.amount
    }
}

#[derive(Debug, Clone)]
struct AcceptedCustodyAttempt {
    entry: FederationJournalEntry,
    actor: MemberId,
    attempt: u32,
    /// Attempt whose custody session holds this attempt's Ark round.
    round_attempt: u32,
    signer_set: Vec<MemberId>,
}

struct ExitTransitionAuthorization<'a> {
    phase: FederationBarkSemanticPhase,
    attempt: u32,
    signer_set: &'a [MemberId],
}

/// Maximum entries retained in the in-memory freshly-cosigned send set before
/// pruning stale entries from abandoned/restarted actions.
const MAX_FRESHLY_COSIGNED_SENDS: usize = 4_096;

/// Per-action lock map for incoming Bark quotes and receive intents.
///
/// Serializes operations targeting the same incoming invoice (`action_id`) while
/// allowing operations on different invoices to proceed concurrently. Entries
/// are removed automatically when the last handle for an `action_id` is dropped,
/// preventing unbounded map growth.
#[derive(Debug, Default)]
pub(crate) struct BarkIncomingLockMap {
    locks: std::sync::Mutex<HashMap<FederationBarkActionId, Weak<Mutex<()>>>>,
}

impl BarkIncomingLockMap {
    /// Obtain the per-action mutex slot for `action_id`.
    pub(crate) fn slot(&self, action_id: FederationBarkActionId) -> BarkIncomingLockSlot<'_> {
        let mutex = {
            let mut locks = self
                .locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing) = locks.get(&action_id).and_then(Weak::upgrade) {
                existing
            } else {
                let created = Arc::new(Mutex::new(()));
                locks.insert(action_id, Arc::downgrade(&created));
                created
            }
        };
        BarkIncomingLockSlot {
            map: self,
            action_id,
            mutex,
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

/// Scoped handle keeping one per-action incoming lock alive and cleaning up its
/// map entry when no other waiter holds a handle.
#[derive(Debug)]
pub(crate) struct BarkIncomingLockSlot<'a> {
    map: &'a BarkIncomingLockMap,
    action_id: FederationBarkActionId,
    mutex: Arc<Mutex<()>>,
}

impl BarkIncomingLockSlot<'_> {
    pub(crate) fn mutex(&self) -> &Mutex<()> {
        &self.mutex
    }
}

impl Drop for BarkIncomingLockSlot<'_> {
    fn drop(&mut self) {
        let mut locks = self
            .map
            .locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let is_last_owner = Arc::strong_count(&self.mutex) == 1
            && locks
                .get(&self.action_id)
                .is_some_and(|weak| weak.as_ptr() == Arc::as_ptr(&self.mutex));
        if is_last_owner {
            locks.remove(&self.action_id);
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct RuntimeHealth {
    local_frontier: u64,
    degraded_reason: Option<FederatedBarkDegradedReason>,
}

/// Restricted member-local Bark execution runtime.
pub struct FederatedBarkRuntime {
    scope: FederatedBarkScope,
    member_id: MemberId,
    federation: FederationConfig,
    application: FederationBarkFrostApplicationConfig,
    limits: FederatedBarkLimits,
    maintenance: FederatedBarkMaintenanceControls,
    bark_wallet: Wallet,
    wallet: FederationWallet,
    custody: Arc<CdkFrostVtxoCustody>,
    recovery_signer: Arc<dyn FederatedBarkCustodyClient>,
    receive_secrets: Arc<FederatedBarkReceiveSecretStore>,
    recovery_wallet: Arc<FederatedBdkWallet>,
    pub(crate) recovery_advance: Mutex<()>,
    incoming_locks: BarkIncomingLockMap,
    next_receive_locator_hint: std::sync::Mutex<u32>,
    projection_cache: BarkProjectionCache,
    freshly_cosigned_sends: std::sync::Mutex<HashSet<FederationBarkActionId>>,
    health: RwLock<RuntimeHealth>,
}

impl fmt::Debug for FederatedBarkRuntime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FederatedBarkRuntime")
            .field("scope", &self.scope)
            .field("limits", &self.limits)
            .field("bark_wallet", &"<member-local Bark wallet>")
            .field("wallet", &"<member-local Bark projection>")
            .field("receive_secrets", &"<encrypted member-local store>")
            .field("health", &"<bounded runtime status>")
            .finish()
    }
}

impl FederatedBarkRuntime {
    /// Validate all bindings and open a fresh or existing FROST-custodied Bark wallet.
    pub async fn open(
        federation_enabled: bool,
        federation: &FederationConfig,
        member_id: MemberId,
        local: FederatedBarkLocalConfig,
        custody_client: Arc<dyn FederatedBarkCustodyClient>,
    ) -> Result<Arc<Self>, Error> {
        let validated =
            ValidatedFederatedBarkConfig::validate(federation_enabled, federation, &local)?;
        if !federation.members.contains_key(&member_id) {
            return Err(Error::InvalidPublicConfig);
        }
        let receive_secrets = Arc::new(FederatedBarkReceiveSecretStore::open(
            &local.receive_secret_store.database_path,
            Arc::clone(&local.receive_secret_store.encryption_key),
        )?);
        let recovery_application = federation_bark_recovery_application(federation)
            .map_err(|_| Error::InvalidPublicConfig)?
            .ok_or(Error::InvalidPublicConfig)?;
        if recovery_application.network() != validated.network() {
            return Err(Error::InvalidPublicConfig);
        }
        let frost_wallet = federation
            .frost_wallet
            .as_ref()
            .ok_or(Error::InvalidPublicConfig)?;
        let descriptors = recovery_application
            .descriptors(federation, &frost_wallet.root)
            .map_err(|_| Error::InvalidPublicConfig)?;
        let recovery_scope = FederatedWalletScope::new(
            federation.federation_id.to_bytes(),
            recovery_application.application_id().to_bytes(),
            recovery_application.root_key_epoch(),
            recovery_application.application_key_epoch(),
            recovery_application
                .descriptor_commitment(federation, &frost_wallet.root)
                .map_err(|_| Error::InvalidPublicConfig)?,
        )
        .map_err(|_| Error::InvalidPublicConfig)?;
        let recovery_config = FederatedWalletConfig::new(
            recovery_scope,
            descriptors.external,
            descriptors.internal,
            recovery_application.network(),
        )
        .map_err(|_| Error::InvalidPublicConfig)?;
        let recovery_wallet = Arc::new(
            FederatedBdkWallet::open_with_observation_source(
                recovery_config,
                local.recovery.chain_source.clone(),
                &local.recovery.storage_root,
                local.recovery.observation_source.clone(),
            )
            .map_err(|_| Error::WalletOpenFailed)?,
        );
        let recovery_signer = Arc::clone(&custody_client);
        let custody = Arc::new(CdkFrostVtxoCustody::with_client(
            validated.clone(),
            federation.clone(),
            custody_client,
        ));
        validated.validate_descriptor(&custody.descriptor())?;
        let wallet_custody: Arc<dyn VtxoCustody> = custody.clone();
        let expected_operational_fingerprint = local.operational_seed.fingerprint();
        let expected_descriptor = custody.descriptor();
        let expected_server = validated.ark_server_public_key();
        let limits = local.limits;
        let maintenance = local.maintenance;
        let wallet = Wallet::open_with_custody(
            validated.network(),
            local.operational_seed,
            wallet_custody,
            local.bark,
            OpenWalletArgs {
                run_daemon: false,
                datadir: Some(local.data_directory),
                create_if_not_exists: local.create_if_missing,
                create_without_server: false,
                ..OpenWalletArgs::default()
            },
        )
        .await
        .map_err(|_| Error::WalletOpenFailed)?;
        let properties = wallet
            .properties()
            .await
            .map_err(|_| Error::WalletPropertiesUnavailable)?;
        validate_wallet_properties(
            &properties,
            validated.network(),
            expected_operational_fingerprint,
            &expected_descriptor,
            expected_server,
        )?;
        let ark_info = wallet
            .require_ark_info()
            .await
            .map_err(|_| Error::ArkCapabilityMismatch)?;
        let safe_receive_cltv_delta = minimum_lightning_receive_cltv_delta(
            ark_info.vtxo_exit_delta,
            ark_info.htlc_expiry_delta,
            wallet.config(),
        )
        .map_err(|_| Error::ArkCapabilityMismatch)?;
        let minimum_outgoing_fee_bound = validated
            .policy()
            .maximum_outgoing_fee(cdk_common::Amount::from(limits.minimum_sat()))
            .map_err(|_| Error::ArkCapabilityMismatch)?;
        if ark_info.network != validated.network()
            || ark_info.server_pubkey != expected_server
            || ark_info.ln_receive_anti_dos_required
            || ark_info.fees.lightning_receive.base_fee != bitcoin::Amount::ZERO
            || ark_info.fees.lightning_receive.ppm.0 != 0
            || u32::from(ark_info.max_user_invoice_cltv_delta)
                < validated
                    .policy()
                    .minimum_incoming_cltv_delta
                    .max(u32::from(safe_receive_cltv_delta))
            || u32::from(ark_info.htlc_send_expiry_delta)
                < validated.policy().minimum_outgoing_cltv_delta
            || ark_info.fees.lightning_send.base_fee.to_sat()
                > validated.policy().maximum_outgoing_base_fee_sat
            || ark_info.fees.lightning_send.min_fee.to_sat() > u64::from(minimum_outgoing_fee_bound)
            || ark_info
                .fees
                .lightning_send
                .ppm_expiry_table
                .iter()
                .any(|entry| entry.ppm.0 > u64::from(validated.policy().maximum_outgoing_fee_ppm))
            || ark_info
                .max_vtxo_amount
                .is_some_and(|maximum| maximum.to_sat() < limits.maximum_sat())
        {
            return Err(Error::ArkCapabilityMismatch);
        }
        let bark_wallet = wallet.clone();
        let wallet = FederationWallet::new(&wallet)
            .await
            .map_err(|_| Error::FederationFacadeUnavailable)?;
        Ok(Arc::new(Self {
            scope: validated.scope(),
            member_id,
            federation: federation.clone(),
            application: validated.application().clone(),
            limits,
            maintenance,
            bark_wallet,
            wallet,
            custody,
            recovery_signer,
            receive_secrets,
            recovery_wallet,
            recovery_advance: Mutex::new(()),
            incoming_locks: BarkIncomingLockMap::default(),
            next_receive_locator_hint: std::sync::Mutex::new(0),
            projection_cache: BarkProjectionCache::default(),
            freshly_cosigned_sends: std::sync::Mutex::new(HashSet::new()),
            health: RwLock::new(RuntimeHealth {
                local_frontier: 0,
                degraded_reason: None,
            }),
        }))
    }

    /// Acquire a per-action incoming lock slot so operations for distinct
    /// invoices run concurrently while same-invoice operations serialize.
    pub(crate) fn incoming_lock(
        &self,
        action_id: FederationBarkActionId,
    ) -> BarkIncomingLockSlot<'_> {
        self.incoming_locks.slot(action_id)
    }

    /// Reserve a monotonically increasing receive-destination locator index
    /// hint for concurrent incoming quote creations on this member.
    ///
    /// Consensus remains the sole uniqueness authority via
    /// `FederationBarkConflictKey::Locator`; this hint prevents concurrent
    /// `fresh_intent` and `receive_claim_proposal` calls on the same member
    /// from proposing identical indices.
    pub(crate) fn reserve_next_receive_locator_index(
        &self,
        projection_next_index: u32,
    ) -> Result<u32, Error> {
        let mut hint = self
            .next_receive_locator_hint
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let allocated = (*hint).max(projection_next_index);
        if allocated > FEDERATION_MAX_DERIVATION_INDEX {
            return Err(Error::InvoicePreparationFailed);
        }
        *hint = allocated.saturating_add(1);
        Ok(allocated)
    }

    /// Return the cached indexed projection when it matches `frontier`.
    pub(crate) async fn cached_projection(
        &self,
        frontier: Option<u64>,
    ) -> Option<Arc<IndexedBarkProjection>> {
        self.projection_cache.get_if_frontier(frontier).await
    }

    /// Store a freshly loaded indexed projection in the runtime cache.
    pub(crate) async fn store_cached_projection(
        &self,
        projection: Arc<IndexedBarkProjection>,
    ) -> Arc<IndexedBarkProjection> {
        self.projection_cache.store(projection).await
    }

    /// Drop the cached indexed Bark projection so the next read reloads from storage.
    pub async fn invalidate_projection_cache(&self) {
        self.projection_cache.invalidate().await;
    }

    /// Record that this process just finalized `SendHtlcsCosigned` for
    /// `action_id` so the immediately following initiation pass may skip the
    /// guaranteed-`Missing` initial terminal probe.
    pub(crate) fn mark_send_htlcs_freshly_cosigned(&self, action_id: FederationBarkActionId) {
        let mut set = self
            .freshly_cosigned_sends
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if set.len() >= MAX_FRESHLY_COSIGNED_SENDS {
            set.clear();
        }
        set.insert(action_id);
    }

    /// Consume the one-shot freshly-cosigned marker for `action_id`.
    ///
    /// Returns `true` at most once per live `SendHtlcsCosigned` finalization in
    /// this process; after any restart or retry it returns `false`, preserving
    /// probe-before-initiate recovery safety.
    pub(crate) fn take_send_htlcs_freshly_cosigned(
        &self,
        action_id: FederationBarkActionId,
    ) -> bool {
        self.freshly_cosigned_sends
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&action_id)
    }

    /// Immutable accepted runtime scope.
    #[must_use]
    pub const fn scope(&self) -> FederatedBarkScope {
        self.scope
    }

    /// Startup-validated satoshi payment limits.
    #[must_use]
    pub const fn limits(&self) -> FederatedBarkLimits {
        self.limits
    }

    /// Member-local automation switches; consensus safety bounds remain fixed.
    #[must_use]
    pub const fn maintenance_controls(&self) -> FederatedBarkMaintenanceControls {
        self.maintenance
    }

    /// Accepted Bitcoin network for all Bark invoices and VTXOs.
    #[must_use]
    pub fn network(&self) -> bitcoin::Network {
        self.bark_application().network()
    }

    /// Accepted conservative Bark fee and expiry policy.
    #[must_use]
    pub fn policy(&self) -> &FederationBarkPolicyConfig {
        self.bark_application().policy()
    }

    fn bark_application(&self) -> &FederationBarkFrostApplicationConfig {
        &self.application
    }

    /// Local federation member represented by this runtime.
    #[must_use]
    pub const fn member_id(&self) -> MemberId {
        self.member_id
    }

    /// Advance the signer window while retaining this accepted execution actor.
    pub fn advance_signing_attempt(
        &self,
        action: &FederationBarkActionRecord,
        accepted_plan: &FederationJournalEntry,
    ) -> Result<FederationBarkActionTransition, Error> {
        self.next_signing_attempt(action, accepted_plan, None)
    }

    /// Build the next signer attempt for this actor, optionally recording the
    /// earlier refresh round it finishes.
    fn next_signing_attempt(
        &self,
        action: &FederationBarkActionRecord,
        accepted_plan: &FederationJournalEntry,
        resumed_round_attempt: Option<u32>,
    ) -> Result<FederationBarkActionTransition, Error> {
        self.advance_attempt_inner(action, accepted_plan, action.actor, resumed_round_attempt)
    }

    /// Transfer execution to the next canonical actor and signer attempt.
    ///
    /// The transition retains the accepted plan and external identity. The
    /// predecessor conflict key ensures that actor and signer retries cannot
    /// both fork the same action head.
    pub fn advance_actor_attempt(
        &self,
        action: &FederationBarkActionRecord,
        accepted_plan: &FederationJournalEntry,
    ) -> Result<FederationBarkActionTransition, Error> {
        let next_actor = federation_bark_next_actor(&self.federation, action.actor)
            .map_err(|_| Error::InvalidCustodyAuthorization)?;
        self.advance_attempt_inner(action, accepted_plan, next_actor, None)
    }

    /// Advance an accepted action to the next canonical execution actor from an
    /// explicit candidate subset (such as members holding a receive preimage).
    pub fn advance_actor_attempt_from_candidates(
        &self,
        action: &FederationBarkActionRecord,
        accepted_plan: &FederationJournalEntry,
        candidates: &[MemberId],
    ) -> Result<FederationBarkActionTransition, Error> {
        let next_actor = cdk_federation_bark::federation_bark_next_actor_from_candidates(
            candidates,
            action.actor,
        )
        .map_err(|_| Error::InvalidCustodyAuthorization)?;
        self.advance_attempt_inner(action, accepted_plan, next_actor, None)
    }

    fn advance_attempt_inner(
        &self,
        action: &FederationBarkActionRecord,
        accepted_plan: &FederationJournalEntry,
        expected_actor: MemberId,
        resumed_round_attempt: Option<u32>,
    ) -> Result<FederationBarkActionTransition, Error> {
        let plan = accepted_plan_entry(accepted_plan, None, Error::InvalidCustodyAuthorization)?;
        if action.action_id != plan.action_id
            || expected_actor != self.member_id
            || action.plan_operation_id != Some(accepted_plan.operation_id)
        {
            return Err(Error::InvalidCustodyAuthorization);
        }
        let attempt = action
            .attempt
            .checked_add(1)
            .ok_or(Error::InvalidCustodyAuthorization)?;
        let signer_set = federation_bark_signer_set_for_attempt(&self.federation, attempt)
            .map_err(|_| Error::InvalidCustodyAuthorization)?;
        FederationBarkActionTransition::signing_attempt_advanced_resuming_round(
            accepted_plan.operation_id,
            action.latest_operation_id,
            &plan,
            self.member_id,
            attempt,
            signer_set,
            resumed_round_attempt,
        )
        .map_err(|_| Error::InvalidCustodyAuthorization)
    }

    /// Encrypted member-local receive-secret store.
    #[must_use]
    pub fn receive_secret_store(&self) -> Arc<FederatedBarkReceiveSecretStore> {
        Arc::clone(&self.receive_secrets)
    }

    /// Bark-owned threshold recovery wallet; never the CDK payment wallet.
    #[must_use]
    pub fn recovery_wallet(&self) -> Arc<FederatedBdkWallet> {
        Arc::clone(&self.recovery_wallet)
    }

    /// Deterministic member selected to originate routine Bark maintenance.
    pub fn maintenance_actor(&self) -> Result<MemberId, Error> {
        self.federation
            .members
            .keys()
            .next()
            .copied()
            .ok_or(Error::InvalidPublicConfig)
    }

    /// Accepted custody signature threshold for maintenance observations.
    #[must_use]
    pub const fn signature_threshold(&self) -> u16 {
        self.federation.threshold_params.signature_threshold
    }

    /// Read the member-local chain height without exposing source details.
    pub async fn chain_tip_height(&self) -> Result<u32, Error> {
        self.wallet
            .chain_tip_height()
            .await
            .map_err(|_| Error::InvalidChainSource)
    }

    /// Read Bark's standard outgoing expiry from the current chain tip and
    /// the Ark server's advertised send delta.
    pub async fn lightning_send_expiry_height(&self) -> Result<u32, Error> {
        self.wallet
            .lightning_send_expiry_height()
            .await
            .map_err(|_| Error::InvalidChainSource)
    }

    /// Purely derive one accepted locator without database or network I/O.
    pub fn derive_public_key(&self, index: u32) -> Result<PublicKey, Error> {
        self.wallet
            .derive_locator(VtxoKeyLocator { index })
            .map(|derived| derived.public_key)
            .map_err(|_| Error::PublicKeyDerivationFailed)
    }

    fn validate_send_quote<'a>(
        &self,
        quote: &'a MeltQuote,
    ) -> Result<
        (
            &'a cdk_common::Bolt11Invoice,
            cdk_common::Amount,
            cdk_common::Amount,
        ),
        Error,
    > {
        let MeltPaymentRequest::Bolt11 { bolt11 } = &quote.request else {
            return Err(Error::SendPlanInvalid);
        };
        if quote.unit != CurrencyUnit::Sat || !send_quote_state_is_replayable(quote.state) {
            return Err(Error::SendPlanInvalid);
        }
        bolt11
            .check_signature()
            .map_err(|_| Error::SendPlanInvalid)?;
        if bolt11.network() != self.network() {
            return Err(Error::SendPlanInvalid);
        }
        let amount = cdk_common::Amount::from(quote.amount().value());
        let fee = cdk_common::Amount::from(quote.fee_reserve().value());
        let expected_msat = u64::from(amount)
            .checked_mul(1_000)
            .ok_or(Error::SendPlanInvalid)?;
        if amount == cdk_common::Amount::ZERO
            || bolt11.amount_milli_satoshis() != Some(expected_msat)
            || fee
                != self
                    .policy()
                    .maximum_outgoing_fee(amount)
                    .map_err(|_| Error::SendPlanInvalid)?
        {
            return Err(Error::SendPlanInvalid);
        }
        Ok((bolt11, amount, fee))
    }

    /// Return readiness relative to one accepted frontier.
    pub async fn status(&self, required_frontier: u64) -> FederatedBarkRuntimeStatus {
        let health = *self.health.read().await;
        let readiness = match health.degraded_reason {
            Some(_) => FederatedBarkReadiness::Degraded,
            None if health.local_frontier < required_frontier => {
                FederatedBarkReadiness::BehindConsensus
            }
            None => FederatedBarkReadiness::Ready,
        };
        FederatedBarkRuntimeStatus {
            readiness,
            local_frontier: health.local_frontier,
            degraded_reason: health.degraded_reason,
        }
    }

    /// Build a bounded operator view from accepted state and local ledgers.
    ///
    /// The result deliberately excludes invoices, payment hashes, protocol
    /// record identifiers, cryptographic material, endpoints, and paths.
    pub async fn operator_status(
        &self,
        accepted_frontier: u64,
        projection: &FederationBarkProjectionSnapshot,
        protocols: FederationBarkProtocolStatus,
        chain_tip_height: Option<u32>,
    ) -> Result<FederationBarkOperatorStatus, Error> {
        let runtime = self.status(accepted_frontier).await;
        let application = self.bark_application();
        let refresh_margin_blocks = application.policy().refresh_before_expiry_blocks;
        let ark_server_scope = ark_server_commitment(&application.ark_server_public_key())
            .map_err(|_| Error::InvalidPublicConfig)?;

        let states = [
            FederationBarkVtxoState::Observed,
            FederationBarkVtxoState::Spendable,
            FederationBarkVtxoState::Reserved,
            FederationBarkVtxoState::PendingSpend,
            FederationBarkVtxoState::Spent,
            FederationBarkVtxoState::Exiting,
            FederationBarkVtxoState::Exited,
        ];
        let vtxos = states
            .into_iter()
            .map(|state| {
                let mut count = 0_u64;
                let mut value_sat = 0_u64;
                for vtxo in projection.vtxos.iter().filter(|vtxo| vtxo.state == state) {
                    count = count.saturating_add(1);
                    value_sat = value_sat.saturating_add(u64::from(vtxo.amount));
                }
                FederationBarkVtxoStatusCount {
                    state,
                    count,
                    value_sat,
                }
            })
            .collect();

        let live_vtxos = projection
            .vtxos
            .iter()
            .filter(|vtxo| !bark_vtxo_state_is_terminal(vtxo.state))
            .collect::<Vec<_>>();
        let earliest_expiry_height = live_vtxos.iter().map(|vtxo| vtxo.expiry_height).min();
        let (expiring_vtxo_count, expiring_value_sat) = match chain_tip_height {
            Some(tip) => {
                let deadline = tip.saturating_add(refresh_margin_blocks);
                let mut count = 0_u64;
                let mut value_sat = 0_u64;
                for vtxo in live_vtxos
                    .iter()
                    .filter(|vtxo| vtxo.expiry_height <= deadline)
                {
                    count = count.saturating_add(1);
                    value_sat = value_sat.saturating_add(u64::from(vtxo.amount));
                }
                (Some(count), Some(value_sat))
            }
            None => (None, None),
        };

        let action_values = projection.vtxos.iter().fold(
            BTreeMap::<FederationBarkActionId, u64>::new(),
            |mut values, vtxo| {
                if !bark_vtxo_state_is_terminal(vtxo.state) {
                    if let Some(action_id) = vtxo.reservation_action_id {
                        let value = values.entry(action_id).or_default();
                        *value = value.saturating_add(u64::from(vtxo.amount));
                    }
                }
                values
            },
        );
        let mut ambiguous_action_count = 0_u64;
        let mut ambiguous_value_sat = 0_u64;
        let mut recovery_required_action_count = 0_u64;
        let mut recovery_required_value_sat = 0_u64;
        let mut signer_retry_action_count = 0_u64;
        let mut actions = Vec::new();
        for action in projection.actions.iter().filter(|action| {
            !action.phase.is_final() && action.phase != FederationBarkSemanticPhase::Observation
        }) {
            let value_sat = action_values.get(&action.action_id).copied().unwrap_or(0);
            let effective_phase = action.effective_phase();
            if bark_action_phase_is_ambiguous(effective_phase) {
                ambiguous_action_count = ambiguous_action_count.saturating_add(1);
                ambiguous_value_sat = ambiguous_value_sat.saturating_add(value_sat);
            }
            if bark_action_phase_requires_recovery(effective_phase) {
                recovery_required_action_count = recovery_required_action_count.saturating_add(1);
                recovery_required_value_sat = recovery_required_value_sat.saturating_add(value_sat);
            }
            if action.phase == FederationBarkSemanticPhase::SigningAttemptAdvanced {
                signer_retry_action_count = signer_retry_action_count.saturating_add(1);
            }
            actions.push(FederationBarkActionStatus {
                action_id: action.action_id,
                kind: action.action_kind,
                phase: action.phase,
                signing_retry_phase: action.signing_retry_phase,
                actor: action.actor,
                local_actor: action.actor == self.member_id,
                attempt: action.attempt,
                age_operations: accepted_frontier.saturating_sub(action.origin_operation_index),
                value_sat,
            });
        }
        actions.sort_by_key(|action| action.action_id);

        let mut receive_intents = BTreeMap::new();
        for transition in &projection.transitions {
            if let FederationBarkOperation::ReceiveIntent(intent) = &transition.operation {
                receive_intents.insert(intent.action_id, intent);
            }
        }
        let mut receive_secrets = FederationBarkReceiveSecretCoverage {
            minimum_acknowledgements: if receive_intents.is_empty() {
                0
            } else {
                u64::MAX
            },
            ..Default::default()
        };
        for (action_id, intent) in receive_intents {
            receive_secrets.accepted_actions = receive_secrets.accepted_actions.saturating_add(1);
            let acknowledgement_count =
                usize_to_u64_saturating(intent.secret_acknowledgements.len());
            receive_secrets.minimum_acknowledgements = receive_secrets
                .minimum_acknowledgements
                .min(acknowledgement_count);
            receive_secrets.maximum_acknowledgements = receive_secrets
                .maximum_acknowledgements
                .max(acknowledgement_count);
            let local_acknowledged = intent
                .secret_acknowledgements
                .iter()
                .any(|acknowledgement| acknowledgement.member == self.member_id);
            if local_acknowledged {
                receive_secrets.acknowledged_by_local_member = receive_secrets
                    .acknowledged_by_local_member
                    .saturating_add(1);
            }
            let retained = self.receive_secrets.status(action_id)?.is_some();
            if retained {
                receive_secrets.locally_retained =
                    receive_secrets.locally_retained.saturating_add(1);
            }
            let terminal = projection
                .actions
                .iter()
                .find(|action| action.action_id == action_id)
                .is_some_and(|action| {
                    action.phase.is_final()
                        || action.phase == FederationBarkSemanticPhase::Observation
                });
            if local_acknowledged && !terminal && !retained {
                receive_secrets.missing_acknowledged_nonterminal = receive_secrets
                    .missing_acknowledged_nonterminal
                    .saturating_add(1);
            }
        }

        Ok(FederationBarkOperatorStatus {
            version: FEDERATION_BARK_OPERATOR_STATUS_VERSION,
            readiness: runtime.readiness.as_str().to_string(),
            degraded_reason: runtime
                .degraded_reason
                .map(FederatedBarkDegradedReason::as_str)
                .map(str::to_string),
            accepted_frontier,
            local_frontier: runtime.local_frontier,
            projection_lag_operations: accepted_frontier.saturating_sub(runtime.local_frontier),
            root_key_epoch: self.scope.root_key_epoch(),
            application_key_epoch: self.scope.application_key_epoch(),
            network: self.network().to_string(),
            ark_server_scope,
            ark_source_scope: "shared_protocol_server".to_string(),
            ark_source_correlated_warning: true,
            chain_source_scope: "undeclared".to_string(),
            chain_source_correlated_warning: true,
            chain_tip_height,
            refresh_margin_blocks,
            vtxos,
            expiring_vtxo_count,
            expiring_value_sat,
            earliest_expiry_height,
            ambiguous_action_count,
            ambiguous_value_sat,
            recovery_required_action_count,
            recovery_required_value_sat,
            signer_retry_action_count,
            actions,
            protocols,
            receive_secrets,
        })
    }

    /// Fail closed unless this member can serve the required accepted frontier.
    pub async fn ensure_ready(&self, required_frontier: u64) -> Result<(), Error> {
        match self.status(required_frontier).await.readiness {
            FederatedBarkReadiness::Ready => Ok(()),
            FederatedBarkReadiness::BehindConsensus | FederatedBarkReadiness::Degraded => {
                Err(Error::NotReady)
            }
        }
    }

    /// Return the current bounded degradation reason.
    pub async fn degraded_reason(&self) -> Option<FederatedBarkDegradedReason> {
        self.health.read().await.degraded_reason
    }

    /// Advance the member-local replay frontier monotonically.
    pub async fn record_projection_frontier(&self, frontier: u64) {
        let mut health = self.health.write().await;
        health.local_frontier = health.local_frontier.max(frontier);
    }

    /// Mark the runtime degraded with a bounded, non-sensitive reason.
    pub async fn mark_degraded(&self, reason: FederatedBarkDegradedReason) {
        self.health.write().await.degraded_reason = Some(reason);
    }

    /// Clear one recovery condition without masking a different degradation.
    pub async fn clear_degraded(&self, reason: FederatedBarkDegradedReason) {
        let mut health = self.health.write().await;
        if health.degraded_reason == Some(reason) {
            health.degraded_reason = None;
        }
    }
}

const fn send_quote_state_is_replayable(state: MeltQuoteState) -> bool {
    matches!(
        state,
        MeltQuoteState::Unpaid
            | MeltQuoteState::Pending
            | MeltQuoteState::Paid
            | MeltQuoteState::Failed
    )
}

const fn bark_vtxo_state_is_terminal(state: FederationBarkVtxoState) -> bool {
    matches!(
        state,
        FederationBarkVtxoState::Spent | FederationBarkVtxoState::Exited
    )
}

const fn bark_action_phase_is_ambiguous(phase: FederationBarkSemanticPhase) -> bool {
    matches!(
        phase,
        FederationBarkSemanticPhase::ReceivePreimageDisclosed
            | FederationBarkSemanticPhase::SendHtlcsCosigned
    )
}

const fn bark_action_phase_requires_recovery(phase: FederationBarkSemanticPhase) -> bool {
    matches!(
        phase,
        FederationBarkSemanticPhase::PaymentFailed
            | FederationBarkSemanticPhase::RevocationPlanned
            | FederationBarkSemanticPhase::ExitPlanned
            | FederationBarkSemanticPhase::ExitRegistered
            | FederationBarkSemanticPhase::ExitPublished
    )
}

fn usize_to_u64_saturating(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

fn bark_operation(entry: &FederationJournalEntry) -> Option<FederationBarkOperation> {
    validate_federation_bark_operation(&entry.envelope.operation).ok()
}

pub(crate) fn accepted_plan(
    entry: &FederationJournalEntry,
    expected_kind: Option<FederationBarkActionKind>,
    error: Error,
) -> Result<FederationBarkActionPlan, Error> {
    accepted_plan_entry(entry, expected_kind, error)
}

fn accepted_plan_entry(
    entry: &FederationJournalEntry,
    expected_kind: Option<FederationBarkActionKind>,
    error: Error,
) -> Result<FederationBarkActionPlan, Error> {
    if entry.status() != FederationOperationStatus::Applied {
        return Err(error);
    }
    let Some(FederationBarkOperation::ActionPlan(plan)) = bark_operation(entry) else {
        return Err(error);
    };
    if expected_kind.is_some_and(|kind| plan.kind() != kind) {
        return Err(error);
    }
    Ok(plan)
}

pub(crate) fn accepted_transition(
    entry: &FederationJournalEntry,
    phase: FederationBarkSemanticPhase,
    error: Error,
) -> Result<FederationBarkActionTransition, Error> {
    if entry.status() != FederationOperationStatus::Applied {
        return Err(error);
    }
    let Some(FederationBarkOperation::ActionTransition(transition)) = bark_operation(entry) else {
        return Err(error);
    };
    if transition.phase != phase {
        return Err(error);
    }
    Ok(transition)
}

fn classify_custody_error(
    error: &anyhow::Error,
    signer_unavailable: bool,
    fallback: Error,
) -> Error {
    if signer_unavailable
        || matches!(
            error.downcast_ref::<Error>(),
            Some(Error::CustodySignerUnavailable)
        )
    {
        Error::CustodySignerUnavailable
    } else {
        fallback
    }
}

fn classify_refresh_execution_error(error: anyhow::Error, signer_unavailable: bool) -> Error {
    let reason = refresh_failure_reason(&error);
    classify_custody_error(
        &error,
        signer_unavailable,
        Error::RefreshExecutionFailed { reason },
    )
}

/// Map a Bark refresh failure to a fixed description.
///
/// Bark's messages can carry endpoints, transactions, and unlock preimages, so
/// only known constant messages are recognized and none is passed through.
fn refresh_failure_reason(error: &anyhow::Error) -> &'static str {
    error
        .chain()
        .find_map(|cause| match cause.to_string().as_str() {
            "failed to lock input VTXOs" => Some("inputs are locked by another Bark round"),
            "maintenance input is unavailable" => Some("an input is no longer available"),
            "accepted refresh plan is not canonical" => {
                Some("Ark terms differ from the accepted plan")
            }
            "accepted refresh has multiple persisted round states" => {
                Some("several persisted rounds match the accepted plan")
            }
            "accepted refresh round was canceled" | "round canceled" => Some("round was canceled"),
            "events stream broke" | "error on event stream" => Some("round event stream failed"),
            "error checking funding tx confirmations" => {
                Some("round funding transaction could not be checked")
            }
            "error forfeiting VTXOs after round" => {
                Some("finished round could not exchange its inputs")
            }
            "error after having signed and sent forfeit signatures to server" => {
                Some("forfeits were sent but the new VTXO is still locked")
            }
            message
                if message.starts_with("round failed: ")
                    || message.starts_with("accepted refresh round failed: ") =>
            {
                Some("round failed")
            }
            _ => None,
        })
        .unwrap_or("unclassified Bark error")
}

fn accepted_custody_attempt(
    plan_entry: &FederationJournalEntry,
    authorization_entry: &FederationJournalEntry,
) -> Result<AcceptedCustodyAttempt, Error> {
    let plan = accepted_plan(plan_entry, None, Error::InvalidCustodyAuthorization)?;
    if authorization_entry.status() != FederationOperationStatus::Applied {
        return Err(Error::InvalidCustodyAuthorization);
    }
    let Some(operation) = bark_operation(authorization_entry) else {
        return Err(Error::InvalidCustodyAuthorization);
    };
    let (actor, attempt, round_attempt, signer_set) = match &operation {
        FederationBarkOperation::ActionPlan(authorized_plan)
            if authorization_entry.operation_id == plan_entry.operation_id
                && authorization_entry.index == plan_entry.index
                && authorized_plan == &plan =>
        {
            (
                plan.actor,
                plan.attempt,
                plan.attempt,
                plan.signer_set.clone(),
            )
        }
        FederationBarkOperation::ActionTransition(transition)
            if transition.phase == FederationBarkSemanticPhase::SigningAttemptAdvanced
                && transition.action_id == plan.action_id
                && transition.quote.as_deref() == plan.quote()
                && transition.plan_operation_id == plan_entry.operation_id
                && transition.payment_hash == plan.payment_hash()
                && transition.external_id == plan.external_id =>
        {
            (
                transition.actor,
                transition.attempt,
                transition.custody_round_attempt(),
                transition.signer_set.clone(),
            )
        }
        _ => return Err(Error::InvalidCustodyAuthorization),
    };
    Ok(AcceptedCustodyAttempt {
        entry: authorization_entry.clone(),
        actor,
        attempt,
        round_attempt,
        signer_set,
    })
}

fn validate_maintenance_transition_binding(
    federation: &FederationConfig,
    plan_entry: &FederationJournalEntry,
    plan: &FederationBarkActionPlan,
    transition: &FederationBarkActionTransition,
) -> Result<(), Error> {
    let expected_signers = federation_bark_signer_set_for_attempt(federation, transition.attempt)
        .map_err(|_| Error::MaintenanceReconciliationFailed)?;
    let commitment = FederationBarkOperation::ActionPlan(plan.clone())
        .commitment()
        .map_err(|_| Error::MaintenanceReconciliationFailed)?;
    if transition.action_id != plan.action_id
        || transition.quote.is_some()
        || transition.plan_operation_id != plan_entry.operation_id
        || transition.payment_hash.is_some()
        || transition.attempt < plan.attempt
        || transition.signer_set != expected_signers
        || transition.external_id != plan.external_id
        || transition.request_hash != commitment
    {
        return Err(Error::MaintenanceReconciliationFailed);
    }
    Ok(())
}

fn validate_send_transition_binding(
    federation: &FederationConfig,
    accepted_plan: &FederationJournalEntry,
    plan: &FederationBarkActionPlan,
    transition: &FederationBarkActionTransition,
) -> Result<(), Error> {
    let expected_signers = federation_bark_signer_set_for_attempt(federation, transition.attempt)
        .map_err(|_| Error::SendReconciliationFailed)?;
    if transition.action_id != plan.action_id
        || transition.quote.as_deref() != plan.quote()
        || transition.plan_operation_id != accepted_plan.operation_id
        || transition.payment_hash != plan.payment_hash()
        || transition.attempt < plan.attempt
        || transition.signer_set != expected_signers
        || transition.external_id != plan.external_id
    {
        return Err(Error::SendReconciliationFailed);
    }
    Ok(())
}

fn next_locator_index(projection: &FederationBarkProjectionSnapshot) -> Result<u32, Error> {
    projection
        .derivation_allocations
        .iter()
        .map(|allocation| allocation.locator.index)
        .max()
        .map_or(Ok(0), |index| {
            index
                .checked_add(1)
                .filter(|index| *index <= FEDERATION_MAX_DERIVATION_INDEX)
                .ok_or(Error::MaintenancePlanInvalid)
        })
}

pub(crate) fn validate_wallet_properties(
    properties: &WalletProperties,
    expected_network: bitcoin::Network,
    expected_operational_fingerprint: bitcoin::bip32::Fingerprint,
    expected_descriptor: &KeySourceDescriptor,
    expected_server: PublicKey,
) -> Result<(), Error> {
    if properties.network != expected_network {
        return Err(Error::ConfigMismatch {
            field: "wallet_network",
        });
    }
    if properties.fingerprint != expected_operational_fingerprint {
        return Err(Error::ConfigMismatch {
            field: "operational_seed",
        });
    }
    let descriptor = properties
        .key_source
        .as_ref()
        .ok_or(Error::StandaloneCustodyForbidden)?;
    if descriptor.kind() != KeySourceKind::Frost {
        return Err(Error::StandaloneCustodyForbidden);
    }
    if descriptor != expected_descriptor {
        return Err(Error::CustodyDescriptorMismatch);
    }
    if properties.server_pubkey != Some(expected_server) {
        return Err(Error::ConfigMismatch {
            field: "ark_server_public_key",
        });
    }
    if properties.server_mailbox_pubkey.is_none() {
        return Err(Error::ConfigMismatch {
            field: "ark_server_mailbox_public_key",
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdk_federation_bark::{FederationBarkObservationStatus, FEDERATION_BARK_OPERATION_VERSION};

    #[test]
    fn accepted_send_quotes_replay_before_and_after_terminal_resolution() {
        assert!(send_quote_state_is_replayable(MeltQuoteState::Unpaid));
        assert!(send_quote_state_is_replayable(MeltQuoteState::Pending));
        assert!(send_quote_state_is_replayable(MeltQuoteState::Paid));
        assert!(send_quote_state_is_replayable(MeltQuoteState::Failed));
        assert!(!send_quote_state_is_replayable(MeltQuoteState::Unknown));
    }

    #[test]
    fn current_application_entries_replay_in_bark_runtime() {
        let operation =
            FederationBarkOperation::MemberObservation(FederationBarkMemberObservation {
                version: FEDERATION_BARK_OPERATION_VERSION,
                action_id: FederationBarkActionId::from_bytes([1; 32]).expect("action ID"),
                quote: Some("current-quote".to_string()),
                observer: MemberId::new(1).expect("member ID"),
                observation_epoch: 1,
                source_scope: FederationBarkDigest::from_bytes([2; 32]).expect("source scope"),
                payment_hash: Some(
                    FederationBarkDigest::from_bytes([3; 32]).expect("payment hash"),
                ),
                status: FederationBarkObservationStatus::Accepted,
                amount: cdk_common::Amount::from(1),
                fee: cdk_common::Amount::ZERO,
                result_hash: FederationBarkDigest::from_bytes([4; 32]).expect("result hash"),
            });
        let wrapped = cdk_federation_bark::federation_bark_application_operation(operation.clone())
            .expect("current Bark wire operation");
        assert!(matches!(
            wrapped,
            cdk_common::federation::FederationOperation::Application(_)
        ));
        let entry = FederationJournalEntry {
            index: 0,
            operation_id: FederationOperationId::from_bytes([5; 32]),
            envelope: cdk_common::federation::FederationOperationEnvelope::new(
                cdk_common::federation::FederationId::from_bytes([6; 32]),
                wrapped,
            ),
            conflict_keys: Vec::new(),
            previous_order_digest: cdk_common::federation::FederationJournalDigest::genesis(),
            order_digest: cdk_common::federation::FederationJournalDigest::from_bytes([7; 32]),
            consensus_evidence: None,
            application: cdk_common::federation::FederationApplicationState::Applied {},
        };

        assert_eq!(bark_operation(&entry), Some(operation));
    }

    #[test]
    fn custody_unavailability_survives_backend_error_wrapping() {
        let opaque_error = anyhow::anyhow!("opaque Bark execution failure");

        assert!(matches!(
            classify_custody_error(&opaque_error, true, Error::SendExecutionFailed),
            Error::CustodySignerUnavailable
        ));
        assert!(matches!(
            classify_custody_error(
                &opaque_error,
                true,
                Error::receive_claim_invalid("opaque Bark claim failure")
            ),
            Error::CustodySignerUnavailable
        ));
        assert!(matches!(
            classify_custody_error(&opaque_error, true, Error::MaintenanceExecutionFailed),
            Error::CustodySignerUnavailable
        ));
        assert!(matches!(
            classify_refresh_execution_error(anyhow::anyhow!("opaque Bark refresh failure"), true),
            Error::CustodySignerUnavailable
        ));
    }

    #[test]
    fn refresh_failures_are_described_without_passing_bark_messages_through() {
        let locked = anyhow::anyhow!("VTXO 0123abcd:0 is locked")
            .context("failed to lock input VTXOs")
            .context("joining round for accepted refresh");
        match classify_refresh_execution_error(locked, false) {
            Error::RefreshExecutionFailed { reason } => {
                assert_eq!(reason, "inputs are locked by another Bark round");
            }
            error => panic!("unexpected refresh error: {error}"),
        }

        let secret = "preimage 00112233445566778899aabbccddeeff";
        match classify_refresh_execution_error(anyhow::anyhow!("round failed: {secret}"), false) {
            Error::RefreshExecutionFailed { reason } => {
                assert_eq!(reason, "round failed");
                assert!(!Error::RefreshExecutionFailed { reason }
                    .to_string()
                    .contains(secret));
            }
            error => panic!("unexpected refresh error: {error}"),
        }

        match classify_refresh_execution_error(anyhow::anyhow!("{secret} leaked"), false) {
            Error::RefreshExecutionFailed { reason } => {
                assert_eq!(reason, "unclassified Bark error");
            }
            error => panic!("unexpected refresh error: {error}"),
        }
    }
}
