//! Error types for federation configuration, consensus, DKG, custody, and transport.

use thiserror::Error;

#[cfg(feature = "federation")]
use super::{
    FederationAddressKeychain, FederationAlephBftError, FederationCheckpointError,
    FederationJournalDigest, FederationOperationId, FederationOperationKind,
    FederationOperationStatus, FederationRestBodyHash, FederationRestMessageKind,
    FederationSetupId,
};
use super::{
    FederationConfigDigest, FederationDkgError, FederationId, FederationPaymentObservationContext,
    MemberId,
};
use crate::nuts::{CurrencyUnit, Id};
use crate::Amount;

/// Errors returned by federation configuration helpers.
#[derive(Debug, Error)]
pub enum FederationError {
    /// A fixed-length federation value has the wrong number of bytes.
    #[error("Invalid {kind} size: expected={expected}, found={found}")]
    InvalidByteLength {
        /// The value being parsed.
        kind: &'static str,
        /// Expected byte length.
        expected: usize,
        /// Actual byte length.
        found: usize,
    },
    /// A federation artifact uses an unsupported version.
    #[error("Unsupported federation {kind} version: expected={expected}, found={found}")]
    VersionMismatch {
        /// The versioned artifact.
        kind: &'static str,
        /// Version supported by this build.
        expected: u64,
        /// Version found.
        found: u64,
    },
    /// A federation artifact exceeds its byte limit.
    #[error("Federation {kind} is too large: {actual} bytes, maximum {max}")]
    TooLarge {
        /// The bounded artifact.
        kind: &'static str,
        /// Bytes found.
        actual: usize,
        /// Maximum bytes.
        max: usize,
    },
    /// A federation Schnorr signature could not be decoded.
    #[error("Invalid federation {context} signature encoding")]
    InvalidSignature {
        /// Stable signed-message context.
        context: &'static str,
    },
    /// Canonical address allocation state or operation is malformed.
    #[error("Federation address allocation is invalid: {reason}")]
    AddressAllocationInvalid {
        /// Stable validation reason without local data.
        reason: &'static str,
    },
    /// One quote was already bound to a different descriptor branch.
    #[error("Federation address allocation conflicts with the existing mapping for quote {quote}")]
    AddressAllocationConflict {
        /// Conflicting quote/allocation key.
        quote: String,
    },
    /// A descriptor branch exhausted its non-hardened BIP32 range.
    #[cfg(feature = "federation")]
    #[error("Federation {keychain} address derivation index is exhausted")]
    AddressDerivationExhausted {
        /// Exhausted external or internal branch.
        keychain: FederationAddressKeychain,
    },
    /// Canonical member chain evidence is malformed or unauthorized.
    #[error("Federation chain observation is invalid: {reason}")]
    ChainObservationInvalid {
        /// Stable validation reason without member-local source details.
        reason: &'static str,
    },
    /// A stored consensus state row is malformed or misplaced.
    #[error("Federation state rows are invalid: {reason}")]
    StateRowsInvalid {
        /// Stable validation reason.
        reason: &'static str,
    },
    /// Durable federation wallet UTXO state violates a safety invariant.
    #[error("Federation chain observation state is invalid: {reason}")]
    ChainObservationStateInvalid {
        /// Stable validation reason without member-local source details.
        reason: &'static str,
    },
    /// A typed application consensus operation or authorization is invalid.
    #[error("Federation application operation is invalid: {reason}")]
    ApplicationOperationInvalid {
        /// Stable validation reason without backend database, endpoint, or secret details.
        reason: &'static str,
    },
    /// A typed federation application state transition failed deterministic validation.
    #[error("invalid federated {application} state: {reason}")]
    ApplicationStateInvalid {
        /// Owning federation application label (e.g. `"Bark"`).
        application: &'static str,
        /// Stable deterministic validation reason.
        reason: String,
    },
    /// An application operation is invalid within one named context.
    #[error("Federation application operation is invalid: {context}: {reason}")]
    ApplicationInvalid {
        /// Application or state the check belongs to.
        context: &'static str,
        /// Which check failed.
        reason: &'static str,
    },
    /// One named field of an application operation is invalid.
    #[error("Federation application operation is invalid: {field} {reason}")]
    ApplicationFieldInvalid {
        /// Which field.
        field: &'static str,
        /// Which check failed.
        reason: &'static str,
    },
    /// An application label is empty, too long or uses unsupported characters.
    #[error("Federation application operation is invalid: application {label} is invalid")]
    ApplicationLabelInvalid {
        /// Which label.
        label: &'static str,
    },
    /// Canonical on-chain intent, batch, or transaction proposal is malformed.
    #[error("Federation on-chain transaction proposal is invalid: {reason}")]
    TransactionProposalInvalid {
        /// Stable validation reason without proposer-local details.
        reason: &'static str,
    },
    /// A finalized operation failed deterministic content validation against
    /// the ordered federation state at the apply boundary. This is a
    /// canonical per-item rejection, never a member halt; genuine local
    /// corruption must use a non-definitive error instead.
    #[error("Federation operation conflicts with ordered state: {reason}")]
    OperationStateInvalid {
        /// Stable validation reason without member-local source details.
        reason: &'static str,
    },
    /// A public or private FROST wallet configuration failed validation.
    #[error("Invalid federation FROST wallet configuration: {reason}")]
    FrostConfigurationInvalid {
        /// Stable validation reason without secret material.
        reason: &'static str,
    },
    /// FROST rejected wallet key material.
    #[cfg(feature = "federation")]
    #[error("Invalid federation FROST wallet configuration: {0}")]
    FrostConfiguration(#[source] cdk_frost::Error),
    /// FROST BIP32 derivation failed.
    #[cfg(feature = "federation")]
    #[error("Invalid federation FROST wallet configuration: {0}")]
    FrostDerivation(#[source] cdk_frost::bip32::Error),
    /// An application-aware FROST signing transport message failed validation.
    #[error("Federation FROST signing request is invalid: {reason}")]
    FrostSigningInvalid {
        /// Stable validation reason without nonce or local storage material.
        reason: &'static str,
    },
    /// FROST rejected a signing message.
    #[cfg(feature = "federation")]
    #[error("Federation FROST signing request is invalid: {0}")]
    FrostSigning(#[source] cdk_frost::Error),
    /// Deterministic wallet proposer or signing-coordinator scheduling is invalid.
    #[error("Federation wallet liveness schedule is invalid: {reason}")]
    WalletLivenessInvalid {
        /// Stable validation reason without local timing or endpoint data.
        reason: &'static str,
    },
    /// Scheduled-checkpoint interval policy is invalid.
    #[error("Federation checkpoint policy is invalid: {reason}")]
    InvalidCheckpointPolicy {
        /// Which policy invariant failed.
        reason: &'static str,
    },
    /// Checkpoint construction, verification or catch-up failed.
    #[cfg(feature = "federation")]
    #[error(transparent)]
    Checkpoint(#[from] FederationCheckpointError),
    /// The dealer-free DKG failed validation.
    #[error(transparent)]
    Dkg(#[from] FederationDkgError),
    /// AlephBFT unit, session, network or recovery validation failed.
    #[cfg(feature = "federation")]
    #[error(transparent)]
    AlephBft(#[from] FederationAlephBftError),
    /// A checkpoint-bound database backup manifest failed validation.
    #[error("Federation database backup manifest is invalid: {reason}")]
    BackupManifestInvalid {
        /// Stable validation reason without secrets or local paths.
        reason: &'static str,
    },
    /// Member IDs are non-zero u16 values.
    #[error("Invalid federation member id: {0}")]
    InvalidMemberId(u16),
    /// Federation mode requires at least two consensus participants.
    #[error(
        "Federation requires at least {minimum} members; found {found}; use standalone mint mode for a one-node deployment"
    )]
    InsufficientMembers {
        /// Configured federation member count.
        found: u16,
        /// Minimum supported federation member count.
        minimum: u16,
    },
    /// Threshold parameters must be non-zero and no greater than the member count.
    #[error(
        "Invalid federation threshold params: members={members}, signature_threshold={signature_threshold}, consensus_threshold={consensus_threshold}"
    )]
    InvalidThresholdParams {
        /// Configured federation member count.
        members: u16,
        /// Configured BLS signature threshold.
        signature_threshold: u16,
        /// Configured consensus threshold.
        consensus_threshold: u16,
    },
    /// A structurally valid threshold tuple does not satisfy the production BFT profile.
    #[error(
        "Unsafe federation threshold profile: members={members}, signature_threshold={signature_threshold}, consensus_threshold={consensus_threshold}, max_faulty={max_faulty}; production requires signature_threshold>={minimum_signature_threshold} and consensus_threshold>={minimum_consensus_threshold}"
    )]
    UnsafeThresholdProfile {
        /// Configured federation member count.
        members: u16,
        /// Configured BLS signature threshold.
        signature_threshold: u16,
        /// Configured consensus threshold.
        consensus_threshold: u16,
        /// Maximum Byzantine members in the advertised BFT model.
        max_faulty: u16,
        /// Minimum safe BLS signature threshold.
        minimum_signature_threshold: u16,
        /// Minimum quorum-intersecting consensus threshold.
        minimum_consensus_threshold: u16,
    },
    /// A real payment observation policy must require a safe member quorum.
    #[error(
        "Invalid federation payment observation quorum for {context}: required={required}, members={members}, consensus_threshold={consensus_threshold}"
    )]
    InvalidPaymentObservationQuorum {
        /// Payment observation context being validated.
        context: FederationPaymentObservationContext,
        /// Required matching observations.
        required: u16,
        /// Configured federation member count.
        members: u16,
        /// Configured consensus threshold.
        consensus_threshold: u16,
    },
    /// A single-member payment observation cannot finalize under the configured policy.
    #[error(
        "Federation payment observation quorum not satisfied for {context}: required={required}, found={found}"
    )]
    PaymentObservationQuorumNotSatisfied {
        /// Payment observation context being checked.
        context: FederationPaymentObservationContext,
        /// Required matching observations.
        required: u16,
        /// Matching observations currently available.
        found: u16,
    },
    /// A consensus step requires more reachable members than are currently online.
    #[error("Federation consensus quorum unavailable: reachable={reachable}, required={required}")]
    ConsensusQuorumUnavailable {
        /// Reachable member count.
        reachable: u16,
        /// Required quorum threshold.
        required: u16,
    },
    /// A required federation runtime component is not active.
    #[error("Federation runtime component is unavailable: {component}")]
    RuntimeUnavailable {
        /// Stable name of the unavailable runtime component.
        component: &'static str,
    },
    /// A custody backend failed while processing an accepted operation or local recovery.
    /// Diagnostic text must already be redacted by the backend boundary.
    #[cfg(feature = "federation")]
    #[error(
        "Federation {backend} backend failed during {phase} (operation {operation}): {reason}",
        operation = .operation_id.map_or_else(|| "unbound".to_string(), |id| id.to_string())
    )]
    BackendFailure {
        /// Stable backend name.
        backend: &'static str,
        /// Stable execution or recovery phase.
        phase: &'static str,
        /// Accepted operation, when the failure is associated with one.
        operation_id: Option<FederationOperationId>,
        /// Safe backend diagnostic, retained for local troubleshooting only.
        reason: String,
    },
    /// The member has not yet validated its local view against a peer quorum.
    #[error(
        "Federation member is awaiting quorum peer validation at operation count {operation_count}"
    )]
    NodeAwaitingQuorum {
        /// Local durable operation count awaiting quorum validation.
        operation_count: u64,
    },
    /// The member is behind a peer and cannot serve authoritative requests.
    #[error(
        "Federation member is lagging behind peer {peer}: local_operations={local_operation_count}, peer_operations={peer_operation_count}"
    )]
    NodeLagging {
        /// Peer whose order is ahead of the local member.
        peer: MemberId,
        /// Local durable operation count.
        local_operation_count: u64,
        /// Peer's advertised durable operation count.
        peer_operation_count: u64,
    },
    /// The member is applying history obtained from a peer.
    #[error("Federation member is catching up from peer {peer}")]
    NodeCatchingUp {
        /// Peer supplying catch-up history.
        peer: MemberId,
    },
    /// The member is halted and cannot serve authoritative requests.
    #[error("Federation member is halted: {reason}")]
    NodeHalted {
        /// Redacted operator-facing halt reason.
        reason: String,
    },
    /// Pending consensus item admission would exceed the configured queue limit.
    #[error("Federation pending consensus mempool full: pending={pending}, max={max}")]
    PendingConsensusMempoolFull {
        /// Number of items already pending.
        pending: usize,
        /// Maximum pending item count.
        max: usize,
    },
    /// Waiting for an accepted operation response would exceed the configured limit.
    #[error("Federation response waiter limit exceeded: waiting={waiting}, max={max}")]
    ResponseWaiterLimitExceeded {
        /// Number of response waiters already registered.
        waiting: usize,
        /// Maximum response waiter count.
        max: usize,
    },
    /// A submitted operation is still pending consensus finalization.
    #[cfg(feature = "federation")]
    #[error(
        "Federation operation {operation_id} is pending AlephBFT finalization after {timeout_ms}ms; retry the exact same request"
    )]
    OperationPendingFinalization {
        /// Pending federation operation ID.
        operation_id: FederationOperationId,
        /// Timeout that elapsed before finalization was observed.
        timeout_ms: u64,
    },
    /// A submitted operation was finalized but rejected by consensus validation.
    #[cfg(feature = "federation")]
    #[error("Federation operation {operation_id} finalized with terminal status {status}")]
    RejectedOperation {
        /// Rejected federation operation ID.
        operation_id: FederationOperationId,
        /// Terminal journal status.
        status: FederationOperationStatus,
    },
    /// A peer returned a submit-operation response for a different operation.
    #[cfg(feature = "federation")]
    #[error("Federation submit-operation response mismatch: expected={expected}, found={found}")]
    SubmitOperationResponseMismatch {
        /// Expected submitted operation ID.
        expected: FederationOperationId,
        /// Operation ID found in the peer response.
        found: FederationOperationId,
    },
    /// A consensus batching or payload limit must be non-zero.
    #[error("Invalid federation consensus limit {field}: value={value}")]
    InvalidConsensusLimit {
        /// Configured limit field.
        field: &'static str,
        /// Invalid value.
        value: u64,
    },
    /// The roster has a different member count than the threshold params.
    #[error("Federation member count mismatch: expected={expected}, found={found}")]
    MemberCountMismatch {
        /// Expected member count.
        expected: u16,
        /// Actual roster size.
        found: usize,
    },
    /// A member was required but is missing.
    #[error("Federation member {member_id} is missing")]
    MissingMember {
        /// Missing member ID.
        member_id: MemberId,
    },
    /// A member exists in one section but not in the federation roster.
    #[error("Unknown federation member {member_id}")]
    UnknownMember {
        /// Unknown member ID.
        member_id: MemberId,
    },
    /// The member ID stored inside a config value does not match its map key.
    #[error("Federation member id mismatch: expected={expected}, found={found}")]
    MemberIdMismatch {
        /// Expected member ID.
        expected: MemberId,
        /// Found member ID.
        found: MemberId,
    },
    /// Trusted-dealer setup received a duplicate member.
    #[error("Duplicate federation member {member_id}")]
    DuplicateMember {
        /// Duplicated member ID.
        member_id: MemberId,
    },
    /// Federation member identity keys must be secp256k1 keys.
    #[error("Federation member {member_id} identity key must be secp256k1")]
    InvalidIdentityKeyKind {
        /// Member with the invalid key kind.
        member_id: MemberId,
    },
    /// The private identity key does not derive to the public roster key.
    #[error("Federation member {member_id} private identity key does not match public roster key")]
    PrivateIdentityMismatch {
        /// Member with the mismatched private key.
        member_id: MemberId,
    },
    /// A federated keyset must contain at least one amount key.
    #[error("Federated keyset {keyset_id} has no aggregate keys")]
    EmptyFederatedKeyset {
        /// Keyset ID being validated.
        keyset_id: Id,
    },
    /// Federated BLS aggregate keysets must use Cashu keyset v3.
    #[error("Federated keyset {keyset_id} must use Cashu keyset v3")]
    InvalidFederatedKeysetVersion {
        /// Keyset ID being validated.
        keyset_id: Id,
    },
    /// Output references a keyset that is not in the public federation config.
    #[error("Unknown federated keyset {keyset_id}")]
    UnknownFederatedKeyset {
        /// Unknown keyset ID.
        keyset_id: Id,
    },
    /// Output references an amount that is not in a federated aggregate keyset.
    #[error("Federated keyset {keyset_id} does not support amount {amount}")]
    UnknownFederatedKeysetAmount {
        /// Keyset ID being validated.
        keyset_id: Id,
        /// Unsupported output amount.
        amount: Amount,
    },
    /// Members must not sign outputs for inactive keysets.
    #[error("Federated keyset {keyset_id} is inactive")]
    InactiveFederatedKeyset {
        /// Inactive keyset ID.
        keyset_id: Id,
    },
    /// Trusted-dealer setup needs at least one amount per keyset.
    #[error("Trusted-dealer keyset for unit {unit} has no amount coefficients")]
    EmptyTrustedDealerKeyset {
        /// Unit of the empty keyset.
        unit: CurrencyUnit,
    },
    /// Trusted-dealer polynomial coefficient count must match the signature threshold.
    #[error(
        "Trusted-dealer coefficient count mismatch for amount {amount}: expected={expected}, found={found}"
    )]
    InvalidTrustedDealerCoefficientCount {
        /// Amount being generated.
        amount: Amount,
        /// Expected coefficient count.
        expected: usize,
        /// Actual coefficient count.
        found: usize,
    },
    /// The keyset ID does not match its aggregate public keys and metadata.
    #[error("Federated keyset id mismatch: expected={expected}, found={found}")]
    KeysetIdMismatch {
        /// Derived keyset ID.
        expected: Id,
        /// Configured keyset ID.
        found: Id,
    },
    /// A federation member did not advertise an aggregate keyset from the roster.
    #[error("Federation member {member_id} did not advertise keyset {keyset_id}")]
    MissingAdvertisedFederatedKeyset {
        /// Member whose advertisement was checked.
        member_id: MemberId,
        /// Missing keyset ID.
        keyset_id: Id,
    },
    /// A federation member advertised keys or metadata that do not match the aggregate keyset.
    #[error("Federation member {member_id} advertised mismatched keyset {keyset_id}")]
    AdvertisedFederatedKeysetMismatch {
        /// Member whose advertisement was checked.
        member_id: MemberId,
        /// Mismatched keyset ID.
        keyset_id: Id,
    },
    /// A federation member did not advertise federation metadata in mint info.
    #[error("Federation member {member_id} did not advertise federation mint info")]
    MissingFederationMintInfo {
        /// Member whose mint-info response was checked.
        member_id: MemberId,
    },
    /// A federation member advertised a public config digest that does not match the wallet config.
    #[error(
        "Federation member {member_id} advertised config digest mismatch: expected={expected}, found={found}"
    )]
    FederationConfigDigestMismatch {
        /// Member whose mint-info response was checked.
        member_id: MemberId,
        /// Expected public config digest.
        expected: FederationConfigDigest,
        /// Advertised public config digest.
        found: FederationConfigDigest,
    },
    /// The configured federation ID does not match the derived roster ID.
    #[error("Federation id mismatch: expected={expected}, found={found}")]
    FederationIdMismatch {
        /// Derived federation ID.
        expected: FederationId,
        /// Configured federation ID.
        found: FederationId,
    },
    /// A keyset has no public shares for a member.
    #[error("Federated keyset {keyset_id} has no public shares for member {member_id}")]
    MissingPublicShares {
        /// Keyset ID being validated.
        keyset_id: Id,
        /// Member missing public shares.
        member_id: MemberId,
    },
    /// A keyset member has no public share for an aggregate amount key.
    #[error(
        "Federated keyset {keyset_id} has no public share for member {member_id} amount {amount}"
    )]
    MissingPublicShareAmount {
        /// Keyset ID being validated.
        keyset_id: Id,
        /// Member missing the share.
        member_id: MemberId,
        /// Amount missing the share.
        amount: Amount,
    },
    /// A public share's signer ID must match the federation member ID.
    #[error(
        "Federated keyset {keyset_id} public share signer mismatch for member {member_id}: signer={signer_id}"
    )]
    PublicShareSignerMismatch {
        /// Keyset ID being validated.
        keyset_id: Id,
        /// Member whose share was checked.
        member_id: MemberId,
        /// Signer ID encoded in the share.
        signer_id: u16,
    },
    /// Public shares did not interpolate to the configured aggregate key.
    #[error("Federated keyset {keyset_id} aggregate key mismatch for amount {amount}")]
    AggregateKeyMismatch {
        /// Keyset ID being validated.
        keyset_id: Id,
        /// Amount whose aggregate key did not match.
        amount: Amount,
    },
    /// A local member could not prove possession of the rotation secret share.
    #[error(
        "Federated keyset {keyset_id} proof-of-possession failed for member {member_id} amount {amount}"
    )]
    KeysetProofOfPossessionFailed {
        /// Keyset ID being activated.
        keyset_id: Id,
        /// Member whose local secret share was checked.
        member_id: MemberId,
        /// Amount whose rotation proof failed.
        amount: Amount,
    },
    /// Private config contains a keyset that is not in the public config.
    #[error("Private federation config has unknown keyset {keyset_id}")]
    UnknownPrivateKeyset {
        /// Unknown keyset ID.
        keyset_id: Id,
    },
    /// Private config is missing secret shares for a public keyset.
    #[error("Private federation config is missing keyset {keyset_id}")]
    MissingPrivateKeyset {
        /// Missing keyset ID.
        keyset_id: Id,
    },
    /// Private config is missing a secret share for a keyset amount.
    #[error("Private federation config is missing keyset {keyset_id} amount {amount}")]
    MissingSecretShare {
        /// Keyset ID being validated.
        keyset_id: Id,
        /// Missing amount.
        amount: Amount,
    },
    /// A secret share's signer ID must match the local federation member.
    #[error(
        "Private federation keyset {keyset_id} secret share signer mismatch for member {member_id}: signer={signer_id}"
    )]
    SecretShareSignerMismatch {
        /// Keyset ID being validated.
        keyset_id: Id,
        /// Local member ID.
        member_id: MemberId,
        /// Signer ID encoded in the secret share.
        signer_id: u16,
    },
    /// A private secret share does not derive to the configured public share.
    #[error("Private federation keyset {keyset_id} share mismatch for member {member_id} amount {amount}")]
    PrivateShareMismatch {
        /// Keyset ID being validated.
        keyset_id: Id,
        /// Local member ID.
        member_id: MemberId,
        /// Amount whose share did not match.
        amount: Amount,
    },
    /// Federated signing requires BLS G1 blinded messages.
    #[error(
        "Federation output for keyset {keyset_id} amount {amount} must use a BLS blinded secret"
    )]
    InvalidFederationBlindedSecret {
        /// Keyset ID being signed.
        keyset_id: Id,
        /// Output amount.
        amount: Amount,
    },
    /// A generated signature share failed verification against the public share.
    #[error(
        "Federation signature share verification failed for keyset {keyset_id} member {member_id} amount {amount}"
    )]
    SignatureShareVerificationFailed {
        /// Keyset ID being signed.
        keyset_id: Id,
        /// Signing member ID.
        member_id: MemberId,
        /// Output amount.
        amount: Amount,
    },
    /// Signature-share provenance referenced a different accepted operation.
    #[cfg(feature = "federation")]
    #[error("Federation signature-share operation mismatch: expected={expected}, found={found}")]
    SignatureShareOperationMismatch {
        /// Operation ID from the accepted journal entry or provenance.
        expected: FederationOperationId,
        /// Operation ID embedded in the signature share set.
        found: FederationOperationId,
    },
    /// Signature creation requires a non-rejected consensus journal entry.
    #[cfg(feature = "federation")]
    #[error("Federation signing requires an accepted journal entry; status={status}")]
    SigningRequiresAcceptedEntry {
        /// Local application status carried by the entry.
        status: FederationOperationStatus,
    },
    /// The accepted operation does not authorize blinded-output signing.
    #[cfg(feature = "federation")]
    #[error("Federation operation {operation_kind} does not authorize blinded-output signing")]
    SigningOperationUnsupported {
        /// Accepted operation kind.
        operation_kind: FederationOperationKind,
    },
    /// Candidate signing outputs do not match the accepted operation.
    #[cfg(feature = "federation")]
    #[error("Federation signing outputs do not match accepted {operation_kind} operation")]
    SigningOutputsMismatch {
        /// Accepted operation kind.
        operation_kind: FederationOperationKind,
    },
    /// The effective federation config changed after signing was authorized.
    #[error("Federation signing config changed: expected={expected}, found={found}")]
    SigningConfigChanged {
        /// Config digest bound when the accepted request was validated.
        expected: FederationConfigDigest,
        /// Config digest presented to the signing primitive.
        found: FederationConfigDigest,
    },
    /// An operation conflicts with an existing quote-scoped operation.
    #[error(
        "Conflicting federation operation for key {conflict_key}: existing={existing_operation_id}, attempted={attempted_operation_id}"
    )]
    ConflictingOperation {
        /// Canonical conflict key.
        conflict_key: String,
        /// Existing operation ID in the journal.
        existing_operation_id: String,
        /// Attempted conflicting operation ID.
        attempted_operation_id: String,
    },
    /// Operation-local balance audit found more liabilities than assets.
    #[cfg(feature = "federation")]
    #[error(
        "Federation operation balance audit failed for {operation_kind}: assets={assets}, liabilities={liabilities}"
    )]
    NegativeBalanceAudit {
        /// Operation kind being audited.
        operation_kind: FederationOperationKind,
        /// Assets available inside the operation-local audit scope.
        assets: Amount,
        /// Liabilities created inside the operation-local audit scope.
        liabilities: Amount,
    },
    /// Operation-local balance audit overflowed while summing amounts.
    #[cfg(feature = "federation")]
    #[error("Federation operation balance audit amount overflow for {operation_kind}")]
    BalanceAuditAmountOverflow {
        /// Operation kind being audited.
        operation_kind: FederationOperationKind,
    },
    /// A consensus operation did not carry durable member authorization.
    #[error("Federation operation is missing member authorization")]
    OperationAuthorizationMissing,
    /// A federation operation had an invalid member identity signature.
    #[error("Federation operation signature verification failed for member {member_id}")]
    OperationSignatureVerificationFailed {
        /// Author whose signature was checked.
        member_id: MemberId,
    },
    /// An operation's claimed member identity did not match its authenticated author.
    #[error(
        "Federation operation author mismatch: author={author}, claimed_member={claimed_member}"
    )]
    OperationAuthorMismatch {
        /// Member that signed the operation.
        author: MemberId,
        /// Member identity claimed inside the operation payload.
        claimed_member: MemberId,
    },
    /// A requested operation ID was not found in the journal.
    #[error("Unknown federation operation {operation_id}")]
    UnknownOperation {
        /// Operation ID that could not be found.
        operation_id: String,
    },
    /// Catch-up response did not start at the next local journal index.
    #[error("Federation catch-up index mismatch: expected={expected}, found={found}")]
    CatchUpIndexMismatch {
        /// Expected journal index.
        expected: u64,
        /// Found journal index.
        found: u64,
    },
    /// Catch-up response did not match the expected journal digest.
    #[cfg(feature = "federation")]
    #[error(
        "Federation catch-up digest mismatch at index {index}: expected={expected}, found={found}"
    )]
    CatchUpDigestMismatch {
        /// Journal index whose digest did not match.
        index: u64,
        /// Expected journal digest.
        expected: FederationJournalDigest,
        /// Found journal digest.
        found: FederationJournalDigest,
    },
    /// Catch-up entry operation ID did not match its envelope.
    #[cfg(feature = "federation")]
    #[error("Federation catch-up operation id mismatch at index {index}: expected={expected}, found={found}")]
    CatchUpOperationIdMismatch {
        /// Journal index whose operation ID did not match.
        index: u64,
        /// Operation ID computed from the entry envelope.
        expected: FederationOperationId,
        /// Operation ID carried by the entry.
        found: FederationOperationId,
    },
    /// Catch-up response did not advance the local journal.
    #[error("Federation catch-up made no progress at index {index}")]
    CatchUpNoProgress {
        /// Journal index that still needs a catch-up entry.
        index: u64,
    },
    /// Stored journal conflict metadata did not match the canonical operation.
    #[error("Federation journal conflict metadata mismatch at index {index}")]
    JournalConflictKeysMismatch {
        /// Journal index whose conflict metadata did not match.
        index: u64,
    },
    /// A journal entry that requires consensus evidence did not include it.
    #[error("Federation journal entry is missing consensus evidence at index {index}")]
    JournalConsensusEvidenceMissing {
        /// Journal index whose consensus evidence was missing.
        index: u64,
    },
    /// A journal rejection payload appeared on a non-rejected operation.
    #[error("Federation journal rejection state mismatch at index {index}")]
    JournalRejectionStateMismatch {
        /// Journal index whose application state was malformed.
        index: u64,
    },
    /// Signed REST request was not addressed to the local member.
    #[error("Federation REST receiver mismatch: expected={expected}, found={found}")]
    RestReceiverMismatch {
        /// Expected receiver member.
        expected: MemberId,
        /// Found receiver member.
        found: MemberId,
    },
    /// Signed REST request body did not match its advertised hash.
    #[cfg(feature = "federation")]
    #[error("Federation REST body hash mismatch: expected={expected}, found={found}")]
    RestBodyHashMismatch {
        /// Advertised body hash.
        expected: FederationRestBodyHash,
        /// Recomputed body hash.
        found: FederationRestBodyHash,
    },
    /// Signed REST request had an invalid member identity signature.
    #[error("Federation REST signature verification failed for member {member_id}")]
    RestSignatureVerificationFailed {
        /// Sender whose signature was checked.
        member_id: MemberId,
    },
    /// Signed REST request was sent to an endpoint for a different message kind.
    #[cfg(feature = "federation")]
    #[error("Federation REST message kind mismatch: expected={expected:?}, found={found:?}")]
    RestMessageKindMismatch {
        /// Expected message kind for the endpoint.
        expected: FederationRestMessageKind,
        /// Found message kind in the signed envelope.
        found: FederationRestMessageKind,
    },
    /// Signed REST request replayed or moved backwards in the member sequence.
    #[error("Federation REST stale sequence from member {member_id}: last={last}, found={found}")]
    RestStaleSequence {
        /// Sender whose sequence was checked.
        member_id: MemberId,
        /// Highest previously accepted sequence from the sender.
        last: u64,
        /// Sequence carried by the request.
        found: u64,
    },
    /// A multi-operator setup artifact failed structural or policy validation.
    #[error("Invalid federation setup: {reason}")]
    InvalidSetup {
        /// Bounded non-secret validation reason.
        reason: &'static str,
    },
    /// One named setup field failed validation.
    #[error("Invalid federation setup: {field} {reason}")]
    InvalidSetupField {
        /// Which field.
        field: &'static str,
        /// Which check failed.
        reason: &'static str,
    },
    /// A setup artifact is inconsistent about one member.
    #[error("Invalid federation setup: {reason}: member {member_id}")]
    InvalidSetupMember {
        /// Which check failed.
        reason: &'static str,
        /// Member concerned.
        member_id: MemberId,
    },
    /// A multi-operator setup signature did not verify against its claimed identity.
    #[error("Federation setup {context} signature verification failed")]
    SetupSignatureVerificationFailed {
        /// Stable signed-message context.
        context: &'static str,
    },
    /// A proposal carried a hash other than its canonical body hash.
    #[error("Federation setup proposal hash mismatch: expected={expected}, found={found}")]
    SetupProposalHashMismatch {
        /// Recomputed canonical proposal hash.
        expected: String,
        /// Hash carried by the proposal.
        found: String,
    },
    /// A manifest carried a certification hash other than its canonical approval-set hash.
    #[error("Federation setup manifest hash mismatch: expected={expected}, found={found}")]
    SetupManifestHashMismatch {
        /// Recomputed certification hash.
        expected: String,
        /// Hash carried by the manifest.
        found: String,
    },
    /// Durable setup state conflicted with an immutable record or CAS expectation.
    #[cfg(feature = "federation")]
    #[error(
        "Federation setup persistence conflict for {artifact} in setup {setup_id}: {coordinate}"
    )]
    SetupPersistenceConflict {
        /// Stable artifact class.
        artifact: &'static str,
        /// Setup attempt containing the conflict.
        setup_id: FederationSetupId,
        /// Bounded public coordinate identifying the conflicting record.
        coordinate: String,
    },
    /// A federation invite code could not be parsed.
    #[error("Invalid federation invite: {reason}")]
    InvalidFederationInvite {
        /// Human-readable parse or validation failure.
        reason: &'static str,
    },
    /// Hex parsing error.
    #[error(transparent)]
    Hex(#[from] crate::util::hex::Error),
    /// NUT-00 proof error.
    #[error(transparent)]
    Nut00(#[from] crate::nuts::nut00::Error),
    /// NUT-01 threshold BLS error.
    #[error(transparent)]
    Nut01(#[from] crate::nuts::nut01::Error),
    /// NUT-02 keyset ID error.
    #[error(transparent)]
    Nut02(#[from] crate::nuts::nut02::Error),
    /// Canonical operation encoding error.
    #[error("Federation canonical encoding failed: {0}")]
    CanonicalEncoding(#[from] serde_json::Error),
}

impl FederationError {
    /// Construct a version-mismatch error for a named versioned artifact.
    #[must_use]
    pub fn version_mismatch<E, F>(kind: &'static str, expected: E, found: F) -> Self
    where
        E: Into<u64>,
        F: Into<u64>,
    {
        Self::VersionMismatch {
            kind,
            expected: expected.into(),
            found: found.into(),
        }
    }

    /// Construct a size-limit error for a named bounded artifact.
    #[must_use]
    pub const fn too_large(kind: &'static str, actual: usize, max: usize) -> Self {
        Self::TooLarge { kind, actual, max }
    }

    /// Return whether this federation error represents a deterministic
    /// validation or state-conflict rejection rather than a transient or local
    /// node fault.
    ///
    /// Every variant is matched explicitly so new variants must be classified
    /// consciously instead of silently halting consensus apply.
    #[must_use]
    pub const fn is_definitive_failure(&self) -> bool {
        match self {
            // Deterministic validation, protocol, or ordered-state rejections.
            Self::InvalidByteLength { .. }
            | Self::VersionMismatch { .. }
            | Self::TooLarge { .. }
            | Self::InvalidSignature { .. }
            | Self::AddressAllocationInvalid { .. }
            | Self::AddressAllocationConflict { .. }
            | Self::ChainObservationInvalid { .. }
            | Self::ApplicationOperationInvalid { .. }
            | Self::ApplicationStateInvalid { .. }
            | Self::ApplicationInvalid { .. }
            | Self::ApplicationFieldInvalid { .. }
            | Self::ApplicationLabelInvalid { .. }
            | Self::TransactionProposalInvalid { .. }
            | Self::OperationStateInvalid { .. }
            | Self::FrostConfigurationInvalid { .. }
            | Self::FrostSigningInvalid { .. }
            | Self::WalletLivenessInvalid { .. }
            | Self::InvalidCheckpointPolicy { .. }
            | Self::Dkg(_)
            | Self::InvalidMemberId(_)
            | Self::InsufficientMembers { .. }
            | Self::InvalidThresholdParams { .. }
            | Self::UnsafeThresholdProfile { .. }
            | Self::InvalidPaymentObservationQuorum { .. }
            | Self::InvalidConsensusLimit { .. }
            | Self::MemberCountMismatch { .. }
            | Self::MissingMember { .. }
            | Self::UnknownMember { .. }
            | Self::MemberIdMismatch { .. }
            | Self::DuplicateMember { .. }
            | Self::InvalidIdentityKeyKind { .. }
            | Self::EmptyFederatedKeyset { .. }
            | Self::InvalidFederatedKeysetVersion { .. }
            | Self::UnknownFederatedKeyset { .. }
            | Self::UnknownFederatedKeysetAmount { .. }
            | Self::InactiveFederatedKeyset { .. }
            | Self::EmptyTrustedDealerKeyset { .. }
            | Self::InvalidTrustedDealerCoefficientCount { .. }
            | Self::KeysetIdMismatch { .. }
            | Self::FederationIdMismatch { .. }
            | Self::MissingPublicShares { .. }
            | Self::MissingPublicShareAmount { .. }
            | Self::PublicShareSignerMismatch { .. }
            | Self::AggregateKeyMismatch { .. }
            | Self::InvalidFederationBlindedSecret { .. }
            | Self::ConflictingOperation { .. }
            | Self::OperationAuthorizationMissing
            | Self::OperationSignatureVerificationFailed { .. }
            | Self::OperationAuthorMismatch { .. }
            | Self::UnknownOperation { .. }
            | Self::RestReceiverMismatch { .. }
            | Self::RestSignatureVerificationFailed { .. }
            | Self::RestStaleSequence { .. }
            | Self::InvalidSetup { .. }
            | Self::InvalidSetupField { .. }
            | Self::InvalidSetupMember { .. }
            | Self::SetupSignatureVerificationFailed { .. }
            | Self::SetupProposalHashMismatch { .. }
            | Self::SetupManifestHashMismatch { .. }
            | Self::InvalidFederationInvite { .. }
            | Self::Hex(_)
            | Self::Nut00(_)
            | Self::Nut01(_)
            | Self::Nut02(_) => true,

            #[cfg(feature = "federation")]
            Self::AddressDerivationExhausted { .. }
            | Self::RejectedOperation { .. }
            | Self::NegativeBalanceAudit { .. }
            | Self::BalanceAuditAmountOverflow { .. }
            | Self::RestBodyHashMismatch { .. }
            | Self::RestMessageKindMismatch { .. } => true,

            // Transient, transport, local-storage, or node-fault errors.
            Self::StateRowsInvalid { .. }
            | Self::ChainObservationStateInvalid { .. }
            | Self::BackupManifestInvalid { .. }
            | Self::PaymentObservationQuorumNotSatisfied { .. }
            | Self::ConsensusQuorumUnavailable { .. }
            | Self::RuntimeUnavailable { .. }
            | Self::NodeAwaitingQuorum { .. }
            | Self::NodeLagging { .. }
            | Self::NodeCatchingUp { .. }
            | Self::NodeHalted { .. }
            | Self::PendingConsensusMempoolFull { .. }
            | Self::ResponseWaiterLimitExceeded { .. }
            | Self::PrivateIdentityMismatch { .. }
            | Self::MissingAdvertisedFederatedKeyset { .. }
            | Self::AdvertisedFederatedKeysetMismatch { .. }
            | Self::MissingFederationMintInfo { .. }
            | Self::FederationConfigDigestMismatch { .. }
            | Self::KeysetProofOfPossessionFailed { .. }
            | Self::UnknownPrivateKeyset { .. }
            | Self::MissingPrivateKeyset { .. }
            | Self::MissingSecretShare { .. }
            | Self::SecretShareSignerMismatch { .. }
            | Self::PrivateShareMismatch { .. }
            | Self::SignatureShareVerificationFailed { .. }
            | Self::SigningConfigChanged { .. }
            | Self::CatchUpIndexMismatch { .. }
            | Self::CatchUpNoProgress { .. }
            | Self::JournalConflictKeysMismatch { .. }
            | Self::JournalConsensusEvidenceMissing { .. }
            | Self::JournalRejectionStateMismatch { .. }
            | Self::CanonicalEncoding(_) => false,

            #[cfg(feature = "federation")]
            Self::FrostConfiguration(_)
            | Self::FrostDerivation(_)
            | Self::FrostSigning(_)
            | Self::Checkpoint(_)
            | Self::AlephBft(_)
            | Self::BackendFailure { .. }
            | Self::OperationPendingFinalization { .. }
            | Self::SubmitOperationResponseMismatch { .. }
            | Self::SignatureShareOperationMismatch { .. }
            | Self::SigningRequiresAcceptedEntry { .. }
            | Self::SigningOperationUnsupported { .. }
            | Self::SigningOutputsMismatch { .. }
            | Self::CatchUpDigestMismatch { .. }
            | Self::CatchUpOperationIdMismatch { .. }
            | Self::SetupPersistenceConflict { .. } => false,
        }
    }
}
