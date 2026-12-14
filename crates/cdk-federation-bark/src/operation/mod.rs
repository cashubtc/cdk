//! Stable federation-domain operations for Bark custody and Lightning actions.
//!
//! These types deliberately contain no Bark wallet checkpoints or member-local
//! database state. They are the bounded, canonical facts ordered by federation
//! consensus before a Bark or Ark side effect may occur.

use bitcoin::hashes::sha256::Hash as Sha256Hash;
use bitcoin::hashes::Hash;
use cdk_common::federation::canonical::{append_hash_bytes, canonical_json_bytes};
use cdk_common::federation::{
    FederationConfig, FederationError, FederationJournalEntry, FederationOperationId,
    FederationOperationStatus, MemberId, Result,
};
use cdk_common::Amount;
use serde::{Deserialize, Serialize};

mod authorization;
mod envelope;
mod ids;
mod plan;
mod receive;
#[cfg(test)]
mod tests;
mod transition;

use crate::{FederationBarkEvidenceCertificate, FederationBarkEvidencePhase};

pub use self::authorization::{
    FederationBarkAuthorizationReference, FederationBarkCustodyProtocol,
    FederationBarkFrostAuthorization,
};
pub use self::envelope::{
    federation_bark_application_id, federation_bark_application_operation,
    validate_federation_bark_application_operation, validate_federation_bark_operation,
};
pub use self::ids::{
    FederationBarkActionId, FederationBarkDigest, FederationBarkExternalId, FederationBarkVtxoId,
    FederationBarkVtxoLocator,
};
pub use self::plan::{
    federation_bark_refresh_requires_recovery, FederationBarkActionPlan,
    FederationBarkActionPlanPayload, FederationBarkExitRequest, FederationBarkRefreshRequest,
};
pub use self::receive::{
    federation_bark_description_hash, federation_bark_mailbox_scope,
    federation_bark_receive_htlc_package_hash, federation_bark_receive_request_hash,
    FederationBarkCertifiedReceiveHtlcs, FederationBarkReceiveIntent,
    FederationBarkReceivePrepared, FederationBarkReceiveProof,
    FederationBarkReceiveSecretAcknowledgement,
};
pub(crate) use self::receive::{validate_receive_core_fields, ReceiveCoreFields};
pub use self::transition::FederationBarkActionTransition;

/// Current nested Bark operation format.
///
/// Same-action recovery plans reuse reservations. Older formats are rejected.
pub const FEDERATION_BARK_OPERATION_VERSION: u16 = 2;
/// Current typed Bark participant-authorization format.
pub const FEDERATION_BARK_AUTHORIZATION_VERSION: u16 = 1;
/// Maximum canonical size of one nested Bark operation.
pub const FEDERATION_MAX_BARK_OPERATION_BYTES: usize = 512 * 1024;
/// Maximum raw bytes in one typed Bark artifact.
pub const FEDERATION_MAX_BARK_ARTIFACT_BYTES: usize = 64 * 1024;
/// Maximum aggregate raw artifact bytes in one operation.
pub const FEDERATION_MAX_BARK_ARTIFACT_AGGREGATE_BYTES: usize = 512 * 1024;
/// Maximum entries in each bounded Bark collection.
pub const FEDERATION_MAX_BARK_COLLECTION_ENTRIES: usize = 64;
/// Maximum canonical size of one participant authorization reference.
pub const FEDERATION_MAX_BARK_AUTHORIZATION_BYTES: usize = 16 * 1024;
/// Maximum VTXOs in one refresh round.
///
/// Bark's round-attempt authorization repeats every serialized input VTXO.
/// Keeping this below the general collection bound ensures one accepted plan
/// cannot create an authorization that exceeds the fixed 16 KiB participant
/// boundary.
pub const FEDERATION_MAX_BARK_REFRESH_INPUTS: usize = 8;
/// Aggregate serialized input-VTXO budget for one refresh round.
///
/// The remaining authorization space is reserved for the round challenge,
/// output request, signer context, and canonical FROST authorization fields.
pub const FEDERATION_MAX_BARK_REFRESH_INPUT_ARTIFACT_BYTES: usize = 12 * 1024;
/// Maximum canonical BOLT11 invoice bytes retained in an operation.
pub const FEDERATION_MAX_BARK_INVOICE_BYTES: usize = 64 * 1024;
/// Maximum UTF-8 bytes in a direct federated Bark invoice description.
pub const FEDERATION_MAX_BARK_DESCRIPTION_BYTES: usize = 4 * 1024;
/// Frozen v1 emergency-exit drain fee rate (10 sat/vB).
pub const FEDERATION_BARK_EXIT_FEE_RATE_SAT_PER_KWU: u64 = 2_500;
/// Largest accepted outgoing HTLC extension beyond the earliest input expiry.
///
/// The Ark server chooses the lower bound from its live tip and advertised
/// send delta. This two-week upper bound keeps an actor-proposed absolute
/// height bounded without consulting external state during deterministic
/// replay.
pub const FEDERATION_MAX_BARK_LIGHTNING_SEND_EXPIRY_EXTENSION_BLOCKS: u32 = 2_016;

const BARK_OPERATION_HASH_DOMAIN: &[u8] = b"cdk/federation/bark-operation/v1";
const BARK_AUTHORIZATION_HASH_DOMAIN: &[u8] = b"cdk/federation/bark-authorization/v1";
const BARK_SIGNING_SLOT_DOMAIN: &[u8] = b"cdk/federation/bark-signing-slot/v1";
const BARK_SESSION_ID_DOMAIN: &[u8] = b"cdk/federation/bark-session-id/v1";
const BARK_CUSTODY_TRANSCRIPT_DOMAIN: &[u8] = b"cdk/federation/bark-custody-transcript/v1";
const BARK_ACTION_ID_DOMAIN: &[u8] = b"cdk/federation/bark-action-id/v1";
const BARK_RECEIVE_ALLOCATION_DOMAIN: &[u8] = b"cdk/federation/bark-receive-allocation/v1";
const BARK_DESCRIPTION_DOMAIN: &[u8] = b"cdk/federation/bark-description/v1";
const BARK_MAILBOX_SCOPE_DOMAIN: &[u8] = b"cdk/federation/bark-mailbox-scope/v1";
const BARK_RECEIVE_REQUEST_DOMAIN: &[u8] = b"cdk/federation/bark-receive-request/v1";
const BARK_RECEIVE_RESULT_DOMAIN: &[u8] = b"cdk/federation/bark-receive-result/v1";
const BARK_RECEIVE_HTLC_PACKAGE_DOMAIN: &[u8] = b"cdk/federation/bark-receive-htlc-package/v1";
const BARK_RECEIVE_EXTERNAL_ID_DOMAIN: &[u8] = b"cdk/federation/bark-receive-external-id/v1";
const BARK_SEND_REQUEST_DOMAIN: &str = "cdk/federation/bark-send-request/v1";
const BARK_SEND_EXTERNAL_ID_DOMAIN: &[u8] = b"cdk/federation/bark-send-external-id/v1";
const BARK_REVOCATION_EXTERNAL_ID_DOMAIN: &[u8] = b"cdk/federation/bark-revocation-external-id/v1";
const BARK_REFRESH_EXTERNAL_ID_DOMAIN: &[u8] = b"cdk/federation/bark-refresh-external-id/v1";
const BARK_EXIT_EXTERNAL_ID_DOMAIN: &[u8] = b"cdk/federation/bark-exit-external-id/v1";
const BARK_SIGNING_ATTEMPT_RESULT_DOMAIN: &[u8] = b"cdk/federation/bark-signing-attempt-result/v1";
const BARK_REFRESH_REQUEST_DOMAIN: &str = "cdk/federation/bark-refresh-request/v1";
const BARK_EXIT_REQUEST_DOMAIN: &str = "cdk/federation/bark-exit-request/v1";
const BARK_EXIT_ALLOCATION_QUOTE_PREFIX: &str = "bark-exit-";
const BARK_CPFP_ALLOCATION_QUOTE_PREFIX: &str = "bark-cpfp-";

/// Commit to the exact bounded transcript presented to a Bark custody method.
pub fn federation_bark_custody_transcript_hash(bytes: &[u8]) -> Result<FederationBarkDigest> {
    if bytes.is_empty() || bytes.len() > FEDERATION_MAX_BARK_AUTHORIZATION_BYTES {
        return Err(invalid_bark(
            "Bark custody transcript is empty or oversized",
        ));
    }
    domain_hash(BARK_CUSTODY_TRANSCRIPT_DOMAIN, bytes)
}

/// Validate the bounded absolute expiry proposed from Bark's live server view.
pub fn validate_federation_bark_lightning_send_expiry(
    minimum_input_expiry: u32,
    proposed_expiry: u32,
) -> Result<()> {
    let maximum_expiry = minimum_input_expiry
        .checked_add(FEDERATION_MAX_BARK_LIGHTNING_SEND_EXPIRY_EXTENSION_BLOCKS)
        .ok_or_else(|| invalid_bark("Bark Lightning send expiry bound overflows"))?;
    if minimum_input_expiry == 0 || proposed_expiry == 0 || proposed_expiry > maximum_expiry {
        return Err(invalid_bark(
            "Bark Lightning send expiry is outside its accepted bound",
        ));
    }
    Ok(())
}

/// Deterministic address-allocation label for an emergency-exit destination.
#[must_use]
pub fn federation_bark_exit_allocation_quote(action_id: FederationBarkActionId) -> String {
    format!("{BARK_EXIT_ALLOCATION_QUOTE_PREFIX}{action_id}")
}

/// Deterministic internal-change allocation label for one exit CPFP parent.
#[must_use]
pub fn federation_bark_cpfp_allocation_quote(
    action_id: FederationBarkActionId,
    parent_txid: bitcoin::Txid,
) -> String {
    format!("{BARK_CPFP_ALLOCATION_QUOTE_PREFIX}{action_id}-{parent_txid}")
}

/// Select the deterministic threshold-sized Bark signer window for one
/// consensus-authorized custody attempt.
///
/// Attempt one starts at the first canonical member. Each later attempt moves
/// the same fixed-size window forward by one member, wrapping at the end. The
/// schedule depends only on accepted public configuration and never on a
/// member's local health view. One pass over the roster is deliberately
/// bounded; a later retry requires an explicit recovery protocol rather than
/// silently cycling back to an old signer set.
pub fn federation_bark_signer_set_for_attempt(
    config: &FederationConfig,
    attempt: u32,
) -> Result<Vec<MemberId>> {
    let application = crate::federation_bark_application(config)?
        .ok_or_else(|| invalid_bark("accepted Bark application is missing"))?;
    let members = config.members.keys().copied().collect::<Vec<_>>();
    let threshold = usize::from(application.threshold());
    let attempt_index = usize::try_from(
        attempt
            .checked_sub(1)
            .ok_or_else(|| invalid_bark("Bark signing attempt must be non-zero"))?,
    )
    .map_err(|_| invalid_bark("Bark signing attempt does not fit this platform"))?;
    if members.is_empty()
        || threshold == 0
        || threshold > members.len()
        || attempt_index >= members.len()
    {
        return Err(invalid_bark(
            "Bark signing attempt is outside the deterministic roster pass",
        ));
    }
    let mut signer_set = (0..threshold)
        .map(|offset| members[(attempt_index + offset) % members.len()])
        .collect::<Vec<_>>();
    signer_set.sort_unstable();
    Ok(signer_set)
}

/// Select the next deterministic execution actor after an accepted actor.
///
/// This rotates once through the canonical member roster. It changes only who
/// may drive an already accepted action; the plan, external id, inputs,
/// outputs, fees, and package commitments remain unchanged.
pub fn federation_bark_next_actor(
    config: &FederationConfig,
    current_actor: MemberId,
) -> Result<MemberId> {
    let members = config.members.keys().copied().collect::<Vec<_>>();
    federation_bark_next_actor_from_candidates(&members, current_actor)
}

/// Select the next deterministic execution actor after `current_actor` from
/// an explicit candidate subset (for example, members that acknowledged a
/// receive preimage).
pub fn federation_bark_next_actor_from_candidates(
    candidates: &[MemberId],
    current_actor: MemberId,
) -> Result<MemberId> {
    let mut members = candidates.to_vec();
    members.sort_unstable();
    members.dedup();
    if members.is_empty() {
        return Err(invalid_bark("Bark actor failover has no candidates"));
    }
    if members.len() == 1 && members[0] == current_actor {
        return Err(invalid_bark("Bark actor failover requires another member"));
    }
    match members.iter().position(|member| *member == current_actor) {
        Some(current_index) => Ok(members[(current_index + 1) % members.len()]),
        None => Ok(members
            .iter()
            .copied()
            .find(|member| *member > current_actor)
            .unwrap_or(members[0])),
    }
}

/// Return whether one accepted action head authorizes the exact custody attempt.
#[must_use]
pub const fn federation_bark_custody_attempt_is_current(
    kind: FederationBarkActionKind,
    phase: FederationBarkSemanticPhase,
    signing_retry_phase: Option<FederationBarkSemanticPhase>,
    current_attempt: u32,
    authorization_attempt: u32,
) -> bool {
    if current_attempt != authorization_attempt {
        return false;
    }
    let effective_phase = match signing_retry_phase {
        Some(phase) => phase,
        None => phase,
    };
    match kind {
        FederationBarkActionKind::IncomingClaim => matches!(
            effective_phase,
            FederationBarkSemanticPhase::ClaimPlanned
                | FederationBarkSemanticPhase::ReceivePreimageDisclosed
        ),
        FederationBarkActionKind::LightningSend => {
            matches!(effective_phase, FederationBarkSemanticPhase::SendPlanned)
        }
        FederationBarkActionKind::FailedSendRevocation => matches!(
            effective_phase,
            FederationBarkSemanticPhase::RevocationPlanned
        ),
        FederationBarkActionKind::Refresh => {
            matches!(effective_phase, FederationBarkSemanticPhase::RefreshPlanned)
        }
        FederationBarkActionKind::EmergencyExit => {
            matches!(effective_phase, FederationBarkSemanticPhase::ExitRegistered)
        }
    }
}

/// Only currency unit admitted by the v1 Bark backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederationBarkUnit {
    /// Bitcoin satoshis.
    Sat,
}

/// Exact input value reserved by one accepted Bark action plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkVtxoInput {
    /// Canonical VTXO identifier.
    pub vtxo_id: FederationBarkVtxoId,
    /// Exact consensus-owned custody locator.
    pub locator: FederationBarkVtxoLocator,
    /// Accepted value in satoshis.
    pub amount: Amount,
}

/// Exact output value and locator allocated by one Bark action plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkVtxoOutput {
    /// Consensus-owned destination locator.
    pub locator: FederationBarkVtxoLocator,
    /// Exact output value in satoshis.
    pub amount: Amount,
    /// Commitment to the canonical output policy or VTXO template.
    pub artifact_hash: FederationBarkDigest,
}

/// Consensus-authoritative lifecycle state of one Bark VTXO.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederationBarkVtxoState {
    /// The VTXO was observed but is not yet safe to spend.
    Observed,
    /// The VTXO is accepted as spendable federation collateral.
    Spendable,
    /// An accepted action plan exclusively reserved the VTXO.
    Reserved,
    /// The accepted plan may have spent the VTXO externally.
    PendingSpend,
    /// The VTXO was terminally spent.
    Spent,
    /// The VTXO is committed to an emergency exit.
    Exiting,
    /// The emergency exit is sufficiently confirmed.
    Exited,
}

impl FederationBarkVtxoState {
    /// Stable operator and metrics label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Observed => "observed",
            Self::Spendable => "spendable",
            Self::Reserved => "reserved",
            Self::PendingSpend => "pending_spend",
            Self::Spent => "spent",
            Self::Exiting => "exiting",
            Self::Exited => "exited",
        }
    }
}

/// Exact VTXO state mutation proven by one accepted Bark transition.
///
/// The canonical VTXO bytes are carried once in the transition's artifact set
/// and selected by `artifact_hash`. This mapping lets the CDK projection remain
/// independent of Bark's internal serialization and database schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkVtxoTransition {
    /// Canonical VTXO identifier.
    pub vtxo_id: FederationBarkVtxoId,
    /// Consensus-owned custody locator.
    pub locator: FederationBarkVtxoLocator,
    /// Exact VTXO value in satoshis.
    pub amount: Amount,
    /// Absolute block height at which the VTXO expires.
    pub expiry_height: u32,
    /// Required prior state, or `None` when this transition creates the row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_state: Option<FederationBarkVtxoState>,
    /// New authoritative state.
    pub new_state: FederationBarkVtxoState,
    /// Hash of the canonical `Vtxo` artifact in this transition.
    pub artifact_hash: FederationBarkDigest,
}

/// Stable category of a bounded canonical Bark artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederationBarkArtifactKind {
    /// Canonical VTXO bytes.
    Vtxo,
    /// Canonical Ark request bytes.
    ArkRequest,
    /// Canonical Ark result bytes.
    ArkResult,
    /// Canonical BOLT11 invoice bytes.
    Invoice,
    /// Canonical transaction bytes.
    Transaction,
    /// Canonical payment or chain proof bytes.
    Proof,
}

/// Bounded exact artifact needed to validate or rebuild Bark state.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkArtifact {
    /// Artifact category.
    pub kind: FederationBarkArtifactKind,
    /// Canonical artifact commitment.
    pub hash: FederationBarkDigest,
    /// Exact canonical bytes, hex-encoded on the wire.
    #[serde(with = "cdk_common::federation::hex_serde::bytes")]
    pub bytes: Vec<u8>,
}

/// Side-effecting Bark action fixed before execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederationBarkActionKind {
    /// Pay one outgoing BOLT11 invoice.
    LightningSend,
    /// Claim incoming HTLC VTXOs with the protected preimage.
    IncomingClaim,
    /// Revoke failed outgoing HTLC VTXOs.
    FailedSendRevocation,
    /// Refresh expiring federation VTXOs.
    Refresh,
    /// Exit Bark custody into the accepted federated on-chain wallet.
    EmergencyExit,
}

impl FederationBarkActionKind {
    /// Stable operator and metrics label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LightningSend => "lightning_send",
            Self::IncomingClaim => "incoming_claim",
            Self::FailedSendRevocation => "failed_send_revocation",
            Self::Refresh => "refresh",
            Self::EmergencyExit => "emergency_exit",
        }
    }

    /// Phase an accepted plan of this kind puts its action in.
    #[must_use]
    pub const fn planned_phase(self) -> FederationBarkSemanticPhase {
        match self {
            Self::LightningSend => FederationBarkSemanticPhase::SendPlanned,
            Self::IncomingClaim => FederationBarkSemanticPhase::ClaimPlanned,
            Self::FailedSendRevocation => FederationBarkSemanticPhase::RevocationPlanned,
            Self::Refresh => FederationBarkSemanticPhase::RefreshPlanned,
            Self::EmergencyExit => FederationBarkSemanticPhase::ExitPlanned,
        }
    }
}

/// Semantic Bark state fixed by an action plan or accepted transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederationBarkSemanticPhase {
    /// Receive intent accepted.
    ReceiveIntent,
    /// Canonical invoice accepted.
    ReceivePrepared,
    /// Outgoing Lightning plan accepted.
    SendPlanned,
    /// Incoming claim plan accepted.
    ClaimPlanned,
    /// Failed-send revocation plan accepted.
    RevocationPlanned,
    /// Refresh plan accepted.
    RefreshPlanned,
    /// Emergency-exit plan accepted.
    ExitPlanned,
    /// A higher deterministic signer attempt was accepted.
    SigningAttemptAdvanced,
    /// Incoming HTLC VTXOs are available for claim.
    ReceiveHtlcsReady,
    /// The receive preimage was disclosed after claim authorization.
    ReceivePreimageDisclosed,
    /// Incoming value became spendable under federation custody.
    ReceiveClaimed,
    /// Outgoing HTLC package was co-signed.
    SendHtlcsCosigned,
    /// Outgoing payment succeeded.
    PaymentSucceeded,
    /// Outgoing payment terminally failed but may still require recovery.
    PaymentFailed,
    /// Failed outgoing VTXOs were safely revoked.
    RevocationCompleted,
    /// Refresh produced accepted replacement VTXOs.
    RefreshCompleted,
    /// Emergency exit was registered.
    ExitRegistered,
    /// Emergency exit was published.
    ExitPublished,
    /// Emergency exit was sufficiently confirmed.
    ExitConfirmed,
    /// Bounded member evidence was recorded.
    Observation,
}

impl FederationBarkSemanticPhase {
    /// Complete fixed phase domain for bounded metrics.
    pub const ALL: [Self; 20] = [
        Self::ReceiveIntent,
        Self::ReceivePrepared,
        Self::SendPlanned,
        Self::ClaimPlanned,
        Self::RevocationPlanned,
        Self::RefreshPlanned,
        Self::ExitPlanned,
        Self::SigningAttemptAdvanced,
        Self::ReceiveHtlcsReady,
        Self::ReceivePreimageDisclosed,
        Self::ReceiveClaimed,
        Self::SendHtlcsCosigned,
        Self::PaymentSucceeded,
        Self::PaymentFailed,
        Self::RevocationCompleted,
        Self::RefreshCompleted,
        Self::ExitRegistered,
        Self::ExitPublished,
        Self::ExitConfirmed,
        Self::Observation,
    ];

    /// Stable operator and metrics label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReceiveIntent => "receive_intent",
            Self::ReceivePrepared => "receive_prepared",
            Self::SendPlanned => "send_planned",
            Self::ClaimPlanned => "claim_planned",
            Self::RevocationPlanned => "revocation_planned",
            Self::RefreshPlanned => "refresh_planned",
            Self::ExitPlanned => "exit_planned",
            Self::SigningAttemptAdvanced => "signing_attempt_advanced",
            Self::ReceiveHtlcsReady => "receive_htlcs_ready",
            Self::ReceivePreimageDisclosed => "receive_preimage_disclosed",
            Self::ReceiveClaimed => "receive_claimed",
            Self::SendHtlcsCosigned => "send_htlcs_cosigned",
            Self::PaymentSucceeded => "payment_succeeded",
            Self::PaymentFailed => "payment_failed",
            Self::RevocationCompleted => "revocation_completed",
            Self::RefreshCompleted => "refresh_completed",
            Self::ExitRegistered => "exit_registered",
            Self::ExitPublished => "exit_published",
            Self::ExitConfirmed => "exit_confirmed",
            Self::Observation => "observation",
        }
    }

    /// Whether an action may move directly from this phase to `next`.
    ///
    /// This is the Bark action lifecycle. Signing retries are covered by
    /// [`Self::allows_signing_retry`].
    #[must_use]
    pub const fn may_advance_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::ReceiveIntent, Self::ReceivePrepared)
                | (Self::ClaimPlanned, Self::ReceivePreimageDisclosed)
                | (Self::ReceivePreimageDisclosed, Self::ReceiveClaimed)
                | (Self::SendPlanned, Self::SendHtlcsCosigned)
                | (
                    Self::SendHtlcsCosigned,
                    Self::PaymentSucceeded | Self::PaymentFailed
                )
                | (Self::PaymentFailed, Self::RevocationPlanned)
                | (Self::RevocationPlanned, Self::RevocationCompleted)
                | (Self::RefreshPlanned, Self::ExitPlanned)
                | (Self::RefreshPlanned, Self::RefreshCompleted)
                | (Self::ExitPlanned, Self::ExitRegistered)
                | (Self::ExitRegistered, Self::ExitPublished)
                | (Self::ExitPublished, Self::ExitConfirmed)
        )
    }

    /// Whether the action can never leave this phase: no transition leads
    /// out of it and no signing retry is allowed in it.
    #[must_use]
    pub const fn is_final(self) -> bool {
        matches!(
            self,
            Self::ReceiveClaimed
                | Self::PaymentSucceeded
                | Self::RevocationCompleted
                | Self::RefreshCompleted
                | Self::ExitConfirmed
        )
    }

    /// Whether custody work in this phase may move to a new signing attempt.
    #[must_use]
    pub const fn allows_signing_retry(self) -> bool {
        matches!(
            self,
            Self::ReceiveIntent
                | Self::ReceivePrepared
                | Self::ReceiveHtlcsReady
                | Self::ClaimPlanned
                | Self::ReceivePreimageDisclosed
                | Self::SendPlanned
                | Self::SendHtlcsCosigned
                | Self::PaymentFailed
                | Self::RevocationPlanned
                | Self::RefreshPlanned
                | Self::ExitPlanned
                | Self::ExitRegistered
                | Self::ExitPublished
        )
    }

    /// Stable v1 numeric code used by action and session derivation.
    #[must_use]
    pub const fn code(self) -> u16 {
        match self {
            Self::ReceiveIntent => 1,
            Self::ReceivePrepared => 2,
            Self::SendPlanned => 3,
            Self::ClaimPlanned => 4,
            Self::RevocationPlanned => 5,
            Self::RefreshPlanned => 6,
            Self::ExitPlanned => 7,
            Self::SigningAttemptAdvanced => 8,
            Self::ReceiveHtlcsReady => 9,
            Self::ReceivePreimageDisclosed => 10,
            Self::ReceiveClaimed => 11,
            Self::SendHtlcsCosigned => 12,
            Self::PaymentSucceeded => 14,
            Self::PaymentFailed => 15,
            Self::RevocationCompleted => 16,
            Self::RefreshCompleted => 17,
            Self::ExitRegistered => 18,
            Self::ExitPublished => 19,
            Self::ExitConfirmed => 20,
            Self::Observation => 21,
        }
    }
}

/// Conservative status reported by one federation member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederationBarkObservationStatus {
    /// External state remains pending or ambiguous.
    Pending,
    /// Exact external request is known to have been accepted.
    Accepted,
    /// External operation is terminally successful.
    Succeeded,
    /// External operation is terminally failed.
    Failed,
    /// Recovery is required before a terminal Cashu observation is safe.
    RecoveryRequired,
}

/// Bounded member evidence used by Bark transition and payment policies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkMemberObservation {
    /// Nested operation format.
    pub version: u16,
    /// Stable action lineage.
    pub action_id: FederationBarkActionId,
    /// Cashu quote bound to the action, when quote-scoped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    /// Reporting federation member.
    pub observer: MemberId,
    /// Monotonic source-scoped observation epoch.
    pub observation_epoch: u64,
    /// Commitment to the configured Ark or chain source scope.
    pub source_scope: FederationBarkDigest,
    /// Payment hash when the evidence is payment-scoped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payment_hash: Option<FederationBarkDigest>,
    /// Conservative observed status.
    pub status: FederationBarkObservationStatus,
    /// Exact observed value.
    pub amount: Amount,
    /// Exact observed fee.
    pub fee: Amount,
    /// Commitment to the bounded evidence artifact.
    pub result_hash: FederationBarkDigest,
}

impl FederationBarkMemberObservation {
    fn validate(&self) -> Result<()> {
        ensure_version(self.version)?;
        ensure_optional_quote(self.quote.as_deref())?;
        if self.observation_epoch == 0 {
            return Err(invalid_bark("Bark observation epoch must be non-zero"));
        }
        Ok(())
    }
}

/// Stable nested Bark journal operation family.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum FederationBarkOperation {
    /// Accept a receive secret, locator, amounts, and policy before invoice creation.
    ReceiveIntent(FederationBarkReceiveIntent),
    /// Accept the exact idempotent invoice preparation result.
    ReceivePrepared(FederationBarkReceivePrepared),
    /// Accept one exact send, claim, revocation, refresh, or exit plan.
    ActionPlan(FederationBarkActionPlan),
    /// Accept one exact semantic action transition.
    ActionTransition(FederationBarkActionTransition),
    /// Accept bounded member-local Ark or chain evidence.
    MemberObservation(FederationBarkMemberObservation),
    /// Accept a quorum certificate over independently verified Bark evidence.
    EvidenceCertificate(FederationBarkEvidenceCertificate),
}

/// Stable family-level Bark operation kind used in authorization references.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederationBarkOperationKind {
    /// Receive intent.
    ReceiveIntent,
    /// Prepared receive invoice.
    ReceivePrepared,
    /// Exact action plan.
    ActionPlan,
    /// Semantic action transition.
    ActionTransition,
    /// Member observation.
    MemberObservation,
    /// Independent-member evidence certificate.
    EvidenceCertificate,
}

/// Typed Bark semantic reservation used by the generic federation journal.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum FederationBarkConflictKey {
    /// A Cashu quote may bind only one initial Bark action.
    Quote {
        /// Cashu quote identifier.
        quote: String,
    },
    /// A BOLT11 payment hash may belong to only one receive or send lineage.
    PaymentHash {
        /// Exact payment hash.
        payment_hash: FederationBarkDigest,
    },
    /// One VTXO may be reserved by only one accepted plan.
    VtxoReservation {
        /// Reserved VTXO.
        vtxo_id: FederationBarkVtxoId,
    },
    /// One derivation locator may be allocated only once.
    Locator {
        /// Reserved destination locator.
        locator: FederationBarkVtxoLocator,
    },
    /// One action phase and attempt may contain only one exact payload.
    ActionPhase {
        /// Stable action lineage.
        action_id: FederationBarkActionId,
        /// Semantic phase.
        phase: FederationBarkSemanticPhase,
        /// Custody attempt where applicable.
        attempt: Option<u32>,
    },
    /// One action predecessor may admit only one next transition.
    Predecessor {
        /// Stable action lineage owning the predecessor edge.
        action_id: FederationBarkActionId,
        /// Exact predecessor operation.
        operation_id: FederationOperationId,
    },
    /// One accepted external-execution identity may bind only one request/result.
    ExternalId {
        /// Stable federation-internal execution identifier.
        external_id: FederationBarkExternalId,
    },
    /// One deterministic custody slot and attempt may bind one signer context.
    SigningAttempt {
        /// Stable action lineage.
        action_id: FederationBarkActionId,
        /// Semantic phase using custody.
        phase: FederationBarkSemanticPhase,
        /// Accepted attempt.
        attempt: u32,
    },
    /// One observer may submit one source-scoped view per epoch.
    Observation {
        /// Stable action lineage.
        action_id: FederationBarkActionId,
        /// Reporting member.
        observer: MemberId,
        /// Source-scoped epoch.
        observation_epoch: u64,
    },
    /// One evidence phase per action may accept only one exact certificate.
    EvidenceCertificate {
        /// Stable action lineage.
        action_id: FederationBarkActionId,
        /// Independently verified evidence family.
        phase: FederationBarkEvidencePhase,
    },
}

impl FederationBarkOperation {
    pub(crate) fn preserves_action_actor(&self) -> bool {
        matches!(
            self,
            Self::ActionPlan(plan) if plan.certified_receive_htlcs().is_some()
        ) || matches!(
            self,
            Self::ActionTransition(transition)
                if transition.evidence_certificate.is_some()
                    || transition.phase == FederationBarkSemanticPhase::PaymentSucceeded
        )
    }

    /// Return any evidence certificate carried by this Bark operation.
    #[must_use]
    pub fn evidence_certificate(&self) -> Option<&FederationBarkEvidenceCertificate> {
        match self {
            Self::ActionTransition(transition) => transition.evidence_certificate.as_deref(),
            Self::ActionPlan(plan) => plan
                .certified_receive_htlcs()
                .map(|certified| &certified.certificate),
            Self::EvidenceCertificate(certificate) => Some(certificate),
            Self::ReceiveIntent(_) | Self::ReceivePrepared(_) | Self::MemberObservation(_) => None,
        }
    }

    /// Return the family-level kind.
    #[must_use]
    pub const fn kind(&self) -> FederationBarkOperationKind {
        match self {
            Self::ReceiveIntent(_) => FederationBarkOperationKind::ReceiveIntent,
            Self::ReceivePrepared(_) => FederationBarkOperationKind::ReceivePrepared,
            Self::ActionPlan(_) => FederationBarkOperationKind::ActionPlan,
            Self::ActionTransition(_) => FederationBarkOperationKind::ActionTransition,
            Self::MemberObservation(_) => FederationBarkOperationKind::MemberObservation,
            Self::EvidenceCertificate(_) => FederationBarkOperationKind::EvidenceCertificate,
        }
    }

    /// Return the member whose envelope authorization must match this payload.
    #[must_use]
    pub fn claimed_author(&self) -> Option<MemberId> {
        if self.preserves_action_actor() {
            // Certificates and payment preimages provide objective authority;
            // the action keeps the actor selected by its accepted origin.
            return None;
        }
        match self {
            Self::ReceiveIntent(operation) => Some(operation.actor),
            Self::ReceivePrepared(operation) => Some(operation.actor),
            Self::ActionPlan(operation) => Some(operation.actor),
            Self::ActionTransition(operation) => Some(operation.actor),
            Self::MemberObservation(operation) => Some(operation.observer),
            Self::EvidenceCertificate(_) => None,
        }
    }

    /// Return the stable action identifier.
    #[must_use]
    pub const fn action_id(&self) -> FederationBarkActionId {
        match self {
            Self::ReceiveIntent(operation) => operation.action_id,
            Self::ReceivePrepared(operation) => operation.action_id,
            Self::ActionPlan(operation) => operation.action_id,
            Self::ActionTransition(operation) => operation.action_id,
            Self::MemberObservation(operation) => operation.action_id,
            Self::EvidenceCertificate(certificate) => certificate.binding.action_id,
        }
    }

    /// Return the Cashu quote bound to this Bark action lineage.
    #[must_use]
    pub fn quote(&self) -> Option<&str> {
        match self {
            Self::ReceiveIntent(operation) => Some(operation.quote.as_str()),
            Self::ReceivePrepared(operation) => Some(operation.quote.as_str()),
            Self::ActionPlan(operation) => operation.quote(),
            Self::ActionTransition(operation) => operation.quote.as_deref(),
            Self::MemberObservation(operation) => operation.quote.as_deref(),
            Self::EvidenceCertificate(certificate) => Some(certificate.binding.quote.as_str()),
        }
    }

    /// Return the Lightning payment hash bound to this action lineage.
    #[must_use]
    pub const fn payment_hash(&self) -> Option<FederationBarkDigest> {
        match self {
            Self::ReceiveIntent(operation) => Some(operation.payment_hash),
            Self::ReceivePrepared(operation) => Some(operation.payment_hash),
            Self::ActionPlan(operation) => operation.payment_hash(),
            Self::ActionTransition(operation) => operation.payment_hash,
            Self::MemberObservation(operation) => operation.payment_hash,
            Self::EvidenceCertificate(certificate) => Some(certificate.binding.payment_hash),
        }
    }

    /// Return the semantic phase represented by this operation.
    #[must_use]
    pub const fn phase(&self) -> FederationBarkSemanticPhase {
        match self {
            Self::ReceiveIntent(_) => FederationBarkSemanticPhase::ReceiveIntent,
            Self::ReceivePrepared(_) => FederationBarkSemanticPhase::ReceivePrepared,
            Self::ActionPlan(operation) => operation.kind().planned_phase(),
            Self::ActionTransition(operation) => operation.phase,
            Self::MemberObservation(_) => FederationBarkSemanticPhase::Observation,
            Self::EvidenceCertificate(_) => FederationBarkSemanticPhase::Observation,
        }
    }

    /// Return the canonical result commitment, if this record carries a result.
    #[must_use]
    pub const fn result_hash(&self) -> Option<FederationBarkDigest> {
        match self {
            Self::ReceivePrepared(operation) => Some(operation.result_hash),
            Self::ActionTransition(operation) => Some(operation.result_hash),
            Self::MemberObservation(operation) => Some(operation.result_hash),
            Self::EvidenceCertificate(certificate) => Some(certificate.binding.evidence_digest),
            Self::ReceiveIntent(_) | Self::ActionPlan(_) => None,
        }
    }

    /// Derive semantic conflict keys from typed fields only.
    #[must_use]
    pub fn conflict_keys(&self) -> Vec<FederationBarkConflictKey> {
        match self {
            Self::ReceiveIntent(operation) => vec![
                FederationBarkConflictKey::Quote {
                    quote: operation.quote.clone(),
                },
                FederationBarkConflictKey::PaymentHash {
                    payment_hash: operation.payment_hash,
                },
                FederationBarkConflictKey::Locator {
                    locator: operation.destination,
                },
                FederationBarkConflictKey::ActionPhase {
                    action_id: operation.action_id,
                    phase: FederationBarkSemanticPhase::ReceiveIntent,
                    attempt: None,
                },
            ],
            Self::ReceivePrepared(operation) => vec![
                FederationBarkConflictKey::ActionPhase {
                    action_id: operation.action_id,
                    phase: FederationBarkSemanticPhase::ReceivePrepared,
                    attempt: None,
                },
                FederationBarkConflictKey::ExternalId {
                    external_id: operation.external_id,
                },
            ],
            Self::ActionPlan(operation) => {
                let phase = self.phase();
                let mut keys =
                    Vec::with_capacity(operation.inputs.len() + operation.outputs().len() + 6);
                if matches!(operation.kind(), FederationBarkActionKind::LightningSend) {
                    if let Some(quote) = operation.quote() {
                        keys.push(FederationBarkConflictKey::Quote {
                            quote: quote.to_string(),
                        });
                    }
                    if let Some(payment_hash) = operation.payment_hash() {
                        keys.push(FederationBarkConflictKey::PaymentHash { payment_hash });
                    }
                }
                keys.push(FederationBarkConflictKey::ActionPhase {
                    action_id: operation.action_id,
                    phase,
                    attempt: Some(operation.attempt),
                });
                keys.push(FederationBarkConflictKey::Predecessor {
                    action_id: operation.action_id,
                    operation_id: operation.predecessor_operation_id,
                });
                keys.push(FederationBarkConflictKey::ExternalId {
                    external_id: operation.external_id,
                });
                keys.push(FederationBarkConflictKey::SigningAttempt {
                    action_id: operation.action_id,
                    phase,
                    attempt: operation.attempt,
                });
                if let Some(certified) = operation.certified_receive_htlcs() {
                    keys.push(FederationBarkConflictKey::ActionPhase {
                        action_id: operation.action_id,
                        phase: FederationBarkSemanticPhase::ReceiveHtlcsReady,
                        attempt: Some(operation.attempt),
                    });
                    keys.push(FederationBarkConflictKey::EvidenceCertificate {
                        action_id: operation.action_id,
                        phase: certified.certificate.binding.phase,
                    });
                }
                let reuses_existing_reservations = matches!(
                    operation.kind(),
                    FederationBarkActionKind::FailedSendRevocation
                        | FederationBarkActionKind::EmergencyExit
                );
                if !reuses_existing_reservations {
                    keys.extend(operation.inputs.iter().map(|input| {
                        FederationBarkConflictKey::VtxoReservation {
                            vtxo_id: input.vtxo_id,
                        }
                    }));
                }
                if operation.kind() != FederationBarkActionKind::FailedSendRevocation {
                    keys.extend(operation.outputs().iter().map(|output| {
                        FederationBarkConflictKey::Locator {
                            locator: output.locator,
                        }
                    }));
                }
                if let Some(locator) = operation.revocation_locator() {
                    keys.push(FederationBarkConflictKey::Locator { locator });
                }
                keys
            }
            Self::ActionTransition(operation) => {
                let mut keys = vec![
                    FederationBarkConflictKey::ActionPhase {
                        action_id: operation.action_id,
                        phase: operation.phase,
                        attempt: Some(operation.attempt),
                    },
                    FederationBarkConflictKey::Predecessor {
                        action_id: operation.action_id,
                        operation_id: operation.predecessor_operation_id,
                    },
                ];
                if !operation.signer_set.is_empty() {
                    keys.push(FederationBarkConflictKey::SigningAttempt {
                        action_id: operation.action_id,
                        phase: operation.phase,
                        attempt: operation.attempt,
                    });
                }
                if let Some(certificate) = &operation.evidence_certificate {
                    keys.push(FederationBarkConflictKey::EvidenceCertificate {
                        action_id: operation.action_id,
                        phase: certificate.binding.phase,
                    });
                }
                keys
            }
            Self::MemberObservation(operation) => {
                vec![FederationBarkConflictKey::Observation {
                    action_id: operation.action_id,
                    observer: operation.observer,
                    observation_epoch: operation.observation_epoch,
                }]
            }
            Self::EvidenceCertificate(certificate) => {
                vec![FederationBarkConflictKey::EvidenceCertificate {
                    action_id: certificate.binding.action_id,
                    phase: certificate.binding.phase,
                }]
            }
        }
    }

    /// Validate deterministic operation-local rules and frozen v1 bounds.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::ReceiveIntent(operation) => operation.validate()?,
            Self::ReceivePrepared(operation) => operation.validate()?,
            Self::ActionPlan(operation) => operation.validate()?,
            Self::ActionTransition(operation) => operation.validate()?,
            Self::MemberObservation(operation) => operation.validate()?,
            Self::EvidenceCertificate(certificate) => {
                if certificate.attestations.is_empty()
                    || certificate.attestations.len() > FEDERATION_MAX_BARK_COLLECTION_ENTRIES
                    || certificate
                        .attestations
                        .windows(2)
                        .any(|pair| pair[0].signer >= pair[1].signer)
                {
                    return Err(invalid_bark(
                        "Bark evidence certificate signer set is invalid",
                    ));
                }
            }
        }
        let actual = self.canonical_bytes()?.len();
        if actual > FEDERATION_MAX_BARK_OPERATION_BYTES {
            return Err(FederationError::TooLarge {
                kind: "canonical Bark operation",
                actual,
                max: FEDERATION_MAX_BARK_OPERATION_BYTES,
            });
        }
        Ok(())
    }

    /// Return sorted-key canonical JSON bytes.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        canonical_json_bytes(self)
    }

    /// Commit to the complete canonical nested operation.
    pub fn commitment(&self) -> Result<FederationBarkDigest> {
        domain_hash(BARK_OPERATION_HASH_DOMAIN, &self.canonical_bytes()?)
    }
}

/// Compact operation metadata returned to routes and workers waiting for a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkOperationRecord {
    /// Accepted operation ID.
    pub operation_id: FederationOperationId,
    /// Accepted journal index.
    pub operation_index: u64,
    /// Local deterministic application status.
    pub status: FederationOperationStatus,
    /// Nested operation kind.
    pub kind: FederationBarkOperationKind,
    /// Stable action lineage.
    pub action_id: FederationBarkActionId,
    /// Semantic phase represented by this record.
    pub phase: FederationBarkSemanticPhase,
    /// Canonical result commitment when present.
    pub result_hash: Option<FederationBarkDigest>,
}

impl FederationBarkOperationRecord {
    /// Extract Bark metadata from one journal entry.
    #[must_use]
    pub fn from_journal_entry(entry: &FederationJournalEntry) -> Option<Self> {
        let operation = validate_federation_bark_operation(&entry.envelope.operation).ok()?;
        Some(Self {
            operation_id: entry.operation_id,
            operation_index: entry.index,
            status: entry.status(),
            kind: operation.kind(),
            action_id: operation.action_id(),
            phase: operation.phase(),
            result_hash: operation.result_hash(),
        })
    }

    /// Find the latest retained record for one exact action phase.
    #[must_use]
    pub fn latest_for_action_phase(
        entries: &[FederationJournalEntry],
        action_id: FederationBarkActionId,
        phase: FederationBarkSemanticPhase,
    ) -> Option<Self> {
        entries
            .iter()
            .filter_map(Self::from_journal_entry)
            .filter(|record| record.action_id == action_id && record.phase == phase)
            .max_by_key(|record| record.operation_index)
    }
}

pub(crate) fn invalid_bark(reason: &'static str) -> FederationError {
    FederationError::ApplicationOperationInvalid { reason }
}

pub(crate) fn ensure_version(version: u16) -> Result<()> {
    if version != FEDERATION_BARK_OPERATION_VERSION {
        return Err(FederationError::VersionMismatch {
            kind: "Bark operation",
            expected: FEDERATION_BARK_OPERATION_VERSION.into(),
            found: version.into(),
        });
    }
    Ok(())
}

pub(crate) fn ensure_quote(quote: &str) -> Result<()> {
    if quote.is_empty() || quote.len() > 256 {
        return Err(invalid_bark("Bark quote identifier is empty or too long"));
    }
    Ok(())
}

pub(crate) fn ensure_optional_quote(quote: Option<&str>) -> Result<()> {
    if let Some(quote) = quote {
        ensure_quote(quote)?;
    }
    Ok(())
}

pub(crate) fn ensure_count(label: &'static str, actual: usize, allow_empty: bool) -> Result<()> {
    if (!allow_empty && actual == 0) || actual > FEDERATION_MAX_BARK_COLLECTION_ENTRIES {
        return Err(FederationError::ApplicationFieldInvalid {
            field: label,
            reason: "count is outside the accepted bound",
        });
    }
    Ok(())
}

pub(crate) fn ensure_members_sorted_unique(members: &[MemberId]) -> Result<()> {
    ensure_strictly_sorted("Bark member set", members)
}

pub(crate) fn ensure_strictly_sorted<T>(label: &'static str, values: &[T]) -> Result<()>
where
    T: Ord,
{
    if values.windows(2).any(|window| window[0] >= window[1]) {
        return Err(FederationError::ApplicationFieldInvalid {
            field: label,
            reason: "must be strictly sorted and unique",
        });
    }
    Ok(())
}

pub(crate) fn checked_sum<I>(amounts: I) -> Result<Amount>
where
    I: IntoIterator<Item = Amount>,
{
    Amount::try_sum(amounts).map_err(|_| invalid_bark("Bark amount sum overflow"))
}

pub(crate) fn validate_artifacts(artifacts: &[FederationBarkArtifact]) -> Result<()> {
    let mut aggregate = 0usize;
    for artifact in artifacts {
        if artifact.bytes.len() > FEDERATION_MAX_BARK_ARTIFACT_BYTES {
            return Err(invalid_bark("one Bark artifact exceeds 64 KiB"));
        }
        aggregate = aggregate
            .checked_add(artifact.bytes.len())
            .ok_or_else(|| invalid_bark("Bark artifact aggregate overflow"))?;
        if Sha256Hash::hash(&artifact.bytes).to_byte_array() != artifact.hash.to_bytes() {
            return Err(invalid_bark("Bark artifact hash mismatch"));
        }
    }
    if aggregate > FEDERATION_MAX_BARK_ARTIFACT_AGGREGATE_BYTES {
        return Err(invalid_bark("Bark artifact aggregate exceeds 512 KiB"));
    }
    Ok(())
}

pub(crate) fn bounded_bark_artifact(
    kind: FederationBarkArtifactKind,
    bytes: Vec<u8>,
) -> Result<FederationBarkArtifact> {
    if bytes.is_empty() || bytes.len() > FEDERATION_MAX_BARK_ARTIFACT_BYTES {
        return Err(invalid_bark("Bark artifact is empty or oversized"));
    }
    crate::encoding::federation_bark_artifact(kind, bytes)
}

pub(crate) fn domain_hash(domain: &[u8], value: &[u8]) -> Result<FederationBarkDigest> {
    let mut transcript = Vec::new();
    append_hash_bytes(&mut transcript, domain);
    append_hash_bytes(&mut transcript, value);
    crate::encoding::federation_bark_digest(&transcript)
}
