//! Signed private federation REST request envelopes and sequence replay tracking.

use std::collections::{BTreeMap, BTreeSet};

use bitcoin::hashes::sha256::Hash as Sha256Hash;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::schnorr::Signature;
use serde::{Deserialize, Serialize};

use super::super::canonical::{append_hash_bytes, canonical_json_bytes, impl_fixed_bytes};
use super::super::{
    FederationConfig, FederationError, FederationId, MemberConfigPrivate, MemberId, Result,
};
use super::{ensure_rest_federation, ensure_rest_version, FEDERATION_REST_API_VERSION};

const FEDERATION_REST_BODY_HASH_VERSION: &[u8] = b"cdk-federation-rest-body-v2";
const FEDERATION_REST_SIGNATURE_VERSION: &[u8] = b"cdk-federation-rest-signature-v2";

/// Private federation REST message kind covered by member signatures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederationRestMessageKind {
    /// Peer status request.
    Status,
    /// Request bounded scalar checkpoint metadata.
    CheckpointSummary,
    /// Fetch one stored checkpoint payload and assembled quorum by ID.
    CheckpointFetch,
    /// Request one member's stored signature for a checkpoint ID.
    CheckpointSignature,
    /// Publish one already assembled transferable checkpoint quorum.
    CheckpointQuorum,
    /// Explicitly audit local materialized state against the trusted checkpoint.
    CheckpointAudit,
    /// Request targeted redacted wallet transaction status.
    WalletTransactionStatus,
    /// Request an immediate exact-byte retry for one durable transaction.
    WalletRebroadcast,
    /// Reconcile one extension application's accepted local state.
    ApplicationReconcile,
    /// Retry one extension application's accepted action.
    ApplicationActionRetry,
    /// Allocate one extension application's operator-funded wallet address.
    ApplicationWalletAddress,
    /// Confirm that a peer is ready for the exact configured DKG ceremony.
    DkgReadiness,
    /// Publish a pre-reveal DKG commitment hash to a peer.
    DkgCommitment,
    /// Reveal DKG public polynomial commitments to a peer.
    DkgReveal,
    /// Send private DKG secret-share contributions to the intended receiver.
    DkgSecretShare,
    /// Broadcast an application-neutral FROST DKG round-one package.
    FrostDkgRound1,
    /// Send one confidential application-neutral FROST DKG round-two package.
    FrostDkgRound2,
    /// Confirm one member independently derived the identical canonical FROST root.
    FrostDkgConfirmation,
    /// Ask one selected signer for a durable single-use nonce commitment.
    FrostSigningCommitment,
    /// Ask one selected signer for a batched set of durable single-use nonce commitments.
    FrostSigningBatchCommitment,
    /// Deliver an exact authorized signing package and request one signature share.
    FrostSigningPackage,
    /// Deliver a batched set of authorized signing packages and request signature shares.
    FrostSigningBatchPackage,
    /// Burn a session nonce after timeout, ambiguity, or coordinator failover.
    FrostSigningAbort,
    /// Burn a batched set of session nonces after timeout, ambiguity, or failover.
    FrostSigningBatchAbort,
    /// Notify selected signers of the independently verified aggregate result.
    FrostAggregateResult,
    /// Notify selected signers of a batched set of independently verified aggregate results.
    FrostAggregateBatchResult,
    /// Ask one application signer for a durable virtual MuSig2 commitment.
    ApplicationVirtualMusigCommitment,
    /// Deliver an application's finalized MuSig2 transcript and request one partial.
    ApplicationVirtualMusigPartial,
    /// Request one verifiable application threshold-DH contribution.
    ApplicationThresholdDh,
    /// Burn one application custody session after ambiguity or failover.
    ApplicationCustodyAbort,
    /// Persist one protected application secret before acknowledging it.
    ApplicationSecretPrepare,
    /// Deliver one independently verified application evidence attestation.
    ApplicationEvidenceAttestation,
    /// Share a member signature over a DKG/setup transcript hash.
    DkgTranscriptSignature,
    /// Confirm that one member assembled the exact finalized DKG config.
    DkgActivation,
    /// Submit one operation envelope to a peer.
    ///
    /// The signed sequence is authenticated but does not provide replay
    /// ordering for this kind. Canonical operation IDs and durable consensus
    /// records own duplicate detection and retry safety.
    SubmitOperation,
    /// Wake a peer's idle AlephBFT creator for newly admitted consensus work.
    AlephBftActivity,
    /// Deliver one opaque AlephBFT network message to a peer.
    AlephBftNetworkMessage,
    /// Deliver a batch of opaque AlephBFT network messages to a peer.
    AlephBftNetworkMessageBatch,
    /// Request one bounded opaque page of the active AlephBFT session backup.
    AlephBftBackup,
    /// Request missing journal entries from a peer.
    CatchUp,
    /// Request one page of a stored checkpoint state snapshot.
    StateTransfer,
}

impl FederationRestMessageKind {
    fn uses_sequence_replay_state(self) -> bool {
        self != Self::SubmitOperation
    }

    pub(super) fn has_durable_replay_state(self) -> bool {
        matches!(
            self,
            Self::DkgCommitment
                | Self::DkgReveal
                | Self::DkgSecretShare
                | Self::FrostDkgRound1
                | Self::FrostDkgRound2
                | Self::FrostDkgConfirmation
                | Self::DkgTranscriptSignature
                | Self::DkgActivation
        )
    }

    fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::Status => b"status",
            Self::CheckpointSummary => b"checkpoint_summary",
            Self::CheckpointFetch => b"checkpoint_fetch",
            Self::CheckpointSignature => b"checkpoint_signature",
            Self::CheckpointQuorum => b"checkpoint_quorum",
            Self::CheckpointAudit => b"checkpoint_audit",
            Self::WalletTransactionStatus => b"wallet_transaction_status",
            Self::WalletRebroadcast => b"wallet_rebroadcast",
            Self::ApplicationReconcile => b"application_reconcile",
            Self::ApplicationActionRetry => b"application_action_retry",
            Self::ApplicationWalletAddress => b"application_wallet_address",
            Self::DkgReadiness => b"dkg_readiness",
            Self::DkgCommitment => b"dkg_commitment",
            Self::DkgReveal => b"dkg_reveal",
            Self::DkgSecretShare => b"dkg_secret_share",
            Self::FrostDkgRound1 => b"frost_dkg_round1",
            Self::FrostDkgRound2 => b"frost_dkg_round2",
            Self::FrostDkgConfirmation => b"frost_dkg_confirmation",
            Self::FrostSigningCommitment => b"frost_signing_commitment",
            Self::FrostSigningBatchCommitment => b"frost_signing_batch_commitment",
            Self::FrostSigningPackage => b"frost_signing_package",
            Self::FrostSigningBatchPackage => b"frost_signing_batch_package",
            Self::FrostSigningAbort => b"frost_signing_abort",
            Self::FrostSigningBatchAbort => b"frost_signing_batch_abort",
            Self::FrostAggregateResult => b"frost_aggregate_result",
            Self::FrostAggregateBatchResult => b"frost_aggregate_batch_result",
            Self::ApplicationVirtualMusigCommitment => b"application_virtual_musig_commitment",
            Self::ApplicationVirtualMusigPartial => b"application_virtual_musig_partial",
            Self::ApplicationThresholdDh => b"application_threshold_dh",
            Self::ApplicationCustodyAbort => b"application_custody_abort",
            Self::ApplicationSecretPrepare => b"application_secret_prepare",
            Self::ApplicationEvidenceAttestation => b"application_evidence_attestation",
            Self::DkgTranscriptSignature => b"dkg_transcript_signature",
            Self::DkgActivation => b"dkg_activation",
            Self::SubmitOperation => b"submit_operation",
            Self::AlephBftActivity => b"aleph_bft_activity",
            Self::AlephBftNetworkMessage => b"aleph_bft_network_message",
            Self::AlephBftNetworkMessageBatch => b"aleph_bft_network_message_batch",
            Self::AlephBftBackup => b"aleph_bft_backup",
            Self::CatchUp => b"catch_up",
            Self::StateTransfer => b"state_transfer",
        }
    }
}

/// Canonical SHA-256 hash of a signed federation REST request payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FederationRestBodyHash([u8; 32]);

impl_fixed_bytes!(FederationRestBodyHash, 32, "federation REST body hash");

impl FederationRestBodyHash {
    /// Compute the canonical payload hash.
    pub fn for_payload<T>(payload: &T) -> Result<Self>
    where
        T: Serialize + ?Sized,
    {
        let canonical = canonical_json_bytes(payload)?;
        let mut transcript = Vec::new();
        append_hash_bytes(&mut transcript, FEDERATION_REST_BODY_HASH_VERSION);
        append_hash_bytes(&mut transcript, &canonical);
        Ok(Self(Sha256Hash::hash(&transcript).to_byte_array()))
    }
}

/// Schnorr signature over a federation REST request transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FederationRestSignature([u8; 64]);

impl_fixed_bytes!(FederationRestSignature, 64, "federation REST signature");

impl FederationRestSignature {
    fn sign(transcript: &[u8], private_config: &MemberConfigPrivate) -> Result<Self> {
        Self::sign_with(
            transcript,
            private_config,
            FederationRestSigningMode::RandomAux,
        )
    }

    fn sign_no_aux_rand(transcript: &[u8], private_config: &MemberConfigPrivate) -> Result<Self> {
        Self::sign_with(
            transcript,
            private_config,
            FederationRestSigningMode::NoAuxRand,
        )
    }

    fn sign_with(
        transcript: &[u8],
        private_config: &MemberConfigPrivate,
        mode: FederationRestSigningMode,
    ) -> Result<Self> {
        let signature = match mode {
            FederationRestSigningMode::RandomAux => {
                private_config.identity_secret_key.sign(transcript)?
            }
            FederationRestSigningMode::NoAuxRand => private_config
                .identity_secret_key
                .sign_no_aux_rand(transcript)?,
        };
        Ok(Self(signature.serialize()))
    }

    fn as_schnorr(self) -> Result<Signature> {
        Signature::from_slice(&self.0)
            .map_err(|_| FederationError::InvalidSignature { context: "REST" })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FederationRestSigningMode {
    RandomAux,
    NoAuxRand,
}

/// Signed private REST request between two federation members.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationSignedRequest<T> {
    /// Private REST payload version.
    pub version: u16,
    /// Federation addressed by this request.
    pub federation_id: FederationId,
    /// Member that signed the request.
    pub sender: MemberId,
    /// Member expected to receive the request.
    pub receiver: MemberId,
    /// Sender-local sequence covered by the request signature.
    ///
    /// Sequence replay policy is message-class specific. Effectful DKG messages
    /// use durable replay state; status, catch-up, readiness, and Aleph traffic
    /// use kind-isolated volatile windows. `SubmitOperation` authenticates this
    /// value for transport provenance but deliberately uses the canonical
    /// operation ID for restart-safe idempotency, so operation retries are not
    /// rejected by a transport watermark.
    pub sequence: u64,
    /// Request payload kind.
    pub kind: FederationRestMessageKind,
    /// Canonical hash of `payload`.
    pub body_hash: FederationRestBodyHash,
    /// JSON payload covered by `body_hash`.
    pub payload: T,
    /// Schnorr signature over the request transcript.
    pub signature: FederationRestSignature,
}

impl<T> FederationSignedRequest<T>
where
    T: Serialize,
{
    /// Sign a private REST request from the local member to `receiver`.
    pub fn new_signed(
        federation_id: FederationId,
        receiver: MemberId,
        sequence: u64,
        kind: FederationRestMessageKind,
        payload: T,
        private_config: &MemberConfigPrivate,
    ) -> Result<Self> {
        Self::new_signed_with_mode(
            federation_id,
            receiver,
            sequence,
            kind,
            payload,
            private_config,
            FederationRestSigningMode::RandomAux,
        )
    }

    /// Sign a private REST request without auxiliary randomness.
    pub fn new_signed_no_aux_rand(
        federation_id: FederationId,
        receiver: MemberId,
        sequence: u64,
        kind: FederationRestMessageKind,
        payload: T,
        private_config: &MemberConfigPrivate,
    ) -> Result<Self> {
        Self::new_signed_with_mode(
            federation_id,
            receiver,
            sequence,
            kind,
            payload,
            private_config,
            FederationRestSigningMode::NoAuxRand,
        )
    }

    fn new_signed_with_mode(
        federation_id: FederationId,
        receiver: MemberId,
        sequence: u64,
        kind: FederationRestMessageKind,
        payload: T,
        private_config: &MemberConfigPrivate,
        mode: FederationRestSigningMode,
    ) -> Result<Self> {
        let sender = private_config.member_id;
        let body_hash = FederationRestBodyHash::for_payload(&payload)?;
        let transcript =
            signing_transcript(federation_id, sender, receiver, sequence, kind, body_hash);
        let signature = match mode {
            FederationRestSigningMode::RandomAux => {
                FederationRestSignature::sign(&transcript, private_config)?
            }
            FederationRestSigningMode::NoAuxRand => {
                FederationRestSignature::sign_no_aux_rand(&transcript, private_config)?
            }
        };

        Ok(Self {
            version: FEDERATION_REST_API_VERSION,
            federation_id,
            sender,
            receiver,
            sequence,
            kind,
            body_hash,
            payload,
            signature,
        })
    }

    /// Verify the request envelope, payload hash, sender roster membership, and signature.
    pub fn verify(
        &self,
        public_config: &FederationConfig,
        expected_receiver: MemberId,
    ) -> Result<()> {
        ensure_rest_version(self.version)?;
        ensure_rest_federation(public_config.federation_id, self.federation_id)?;

        if self.receiver != expected_receiver {
            return Err(FederationError::RestReceiverMismatch {
                expected: expected_receiver,
                found: self.receiver,
            });
        }

        if self.sequence > i64::MAX as u64 {
            return Err(FederationError::RestStaleSequence {
                member_id: self.sender,
                last: i64::MAX as u64,
                found: self.sequence,
            });
        }

        let member = public_config
            .member(self.sender)
            .ok_or(FederationError::UnknownMember {
                member_id: self.sender,
            })?;

        let found_body_hash = FederationRestBodyHash::for_payload(&self.payload)?;
        if self.body_hash != found_body_hash {
            return Err(FederationError::RestBodyHashMismatch {
                expected: self.body_hash,
                found: found_body_hash,
            });
        }

        let transcript = signing_transcript(
            self.federation_id,
            self.sender,
            self.receiver,
            self.sequence,
            self.kind,
            self.body_hash,
        );
        let signature = self.signature.as_schnorr()?;
        member
            .identity_public_key
            .verify(&transcript, &signature)
            .map_err(|_| FederationError::RestSignatureVerificationFailed {
                member_id: self.sender,
            })?;

        Ok(())
    }
}

const FEDERATION_REST_SEQUENCE_REORDER_WINDOW_NANOS: u64 = 600_000_000_000;
pub(super) const FEDERATION_REST_SEQUENCE_REORDER_MAX_ENTRIES: usize = 4096;

/// Replay tracker for authenticated federation REST message classes that use
/// sequence ordering.
///
/// Private operation submission deliberately bypasses this tracker because its
/// canonical operation ID and durable consensus record own idempotency.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FederationRestSequenceTracker {
    durable_dkg: FederationRestSequenceWindow,
    volatile_by_kind: BTreeMap<FederationRestMessageKind, FederationRestSequenceWindow>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct FederationRestSequenceWindow {
    highest_by_sender: BTreeMap<MemberId, u64>,
    restored_floor_by_sender: BTreeMap<MemberId, u64>,
    pub(super) recent_by_sender: BTreeMap<MemberId, BTreeSet<u64>>,
    in_flight_by_sender: BTreeMap<MemberId, BTreeSet<u64>>,
}

impl FederationRestSequenceTracker {
    /// Create an empty sequence tracker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Rebuild a sequence tracker from persisted sender watermarks.
    #[must_use]
    pub fn from_dkg_sequences(highest_by_sender: BTreeMap<MemberId, u64>) -> Self {
        Self {
            durable_dkg: FederationRestSequenceWindow {
                restored_floor_by_sender: highest_by_sender.clone(),
                highest_by_sender,
                recent_by_sender: BTreeMap::new(),
                in_flight_by_sender: BTreeMap::new(),
            },
            volatile_by_kind: BTreeMap::new(),
        }
    }

    /// Return durable effectful-DKG sender watermarks known to this tracker.
    #[must_use]
    pub fn dkg_sequences(&self) -> &BTreeMap<MemberId, u64> {
        &self.durable_dkg.highest_by_sender
    }

    /// Verify a request and record its sequence when its kind uses replay state.
    pub fn verify_and_record<T>(
        &mut self,
        request: &FederationSignedRequest<T>,
        public_config: &FederationConfig,
        expected_receiver: MemberId,
    ) -> Result<()>
    where
        T: Serialize,
    {
        self.verify_next(request, public_config, expected_receiver)?;
        self.record_sequence(request.kind, request.sender, request.sequence);

        Ok(())
    }

    /// Verify a request without recording its sequence.
    pub fn verify_next<T>(
        &self,
        request: &FederationSignedRequest<T>,
        public_config: &FederationConfig,
        expected_receiver: MemberId,
    ) -> Result<()>
    where
        T: Serialize,
    {
        request.verify(public_config, expected_receiver)?;

        self.verify_next_sequence(request.kind, request.sender, request.sequence)
    }

    /// Verify a request and reserve its sequence while in flight.
    ///
    /// Returns `true` if a reservation was created and must be committed with
    /// [`Self::record_sequence`] or released with [`Self::release_sequence_reservation`].
    pub fn verify_and_reserve<T>(
        &mut self,
        request: &FederationSignedRequest<T>,
        public_config: &FederationConfig,
        expected_receiver: MemberId,
    ) -> Result<bool>
    where
        T: Serialize,
    {
        self.verify_next(request, public_config, expected_receiver)?;
        let Some(window) = self.window_mut(request.kind) else {
            return Ok(false);
        };
        window.reserve_sequence(request.sender, request.sequence);
        Ok(true)
    }

    /// Release an in-flight sequence reservation when request handling aborts before commit.
    pub fn release_sequence_reservation(
        &mut self,
        kind: FederationRestMessageKind,
        sender: MemberId,
        sequence: u64,
    ) {
        if let Some(window) = self.window_mut(kind) {
            window.release_reservation(sender, sequence);
        }
    }

    /// Record an already-verified sender sequence when its kind uses replay state.
    pub fn record_sequence(
        &mut self,
        kind: FederationRestMessageKind,
        sender: MemberId,
        sequence: u64,
    ) {
        if let Some(window) = self.window_mut(kind) {
            window.record_sequence(sender, sequence);
        }
    }

    /// Verify an already-authenticated sender sequence without rechecking the request signature.
    pub fn verify_next_sequence(
        &self,
        kind: FederationRestMessageKind,
        sender: MemberId,
        sequence: u64,
    ) -> Result<()> {
        self.window(kind).map_or(Ok(()), |window| {
            window.ensure_sequence_advances(sender, sequence)
        })
    }

    pub(super) fn window(
        &self,
        kind: FederationRestMessageKind,
    ) -> Option<&FederationRestSequenceWindow> {
        if !kind.uses_sequence_replay_state() {
            return None;
        }
        if kind.has_durable_replay_state() {
            return Some(&self.durable_dkg);
        }
        self.volatile_by_kind.get(&kind)
    }

    fn window_mut(
        &mut self,
        kind: FederationRestMessageKind,
    ) -> Option<&mut FederationRestSequenceWindow> {
        if !kind.uses_sequence_replay_state() {
            return None;
        }
        if kind.has_durable_replay_state() {
            return Some(&mut self.durable_dkg);
        }
        Some(self.volatile_by_kind.entry(kind).or_default())
    }
}

impl FederationRestSequenceWindow {
    fn reserve_sequence(&mut self, sender: MemberId, sequence: u64) {
        self.in_flight_by_sender
            .entry(sender)
            .or_default()
            .insert(sequence);
    }

    fn release_reservation(&mut self, sender: MemberId, sequence: u64) {
        if let Some(in_flight) = self.in_flight_by_sender.get_mut(&sender) {
            in_flight.remove(&sequence);
            if in_flight.is_empty() {
                self.in_flight_by_sender.remove(&sender);
            }
        }
    }

    fn record_sequence(&mut self, sender: MemberId, sequence: u64) {
        self.release_reservation(sender, sequence);
        match self.highest_by_sender.get(&sender) {
            Some(last) if *last >= sequence => {}
            _ => {
                self.highest_by_sender.insert(sender, sequence);
            }
        }
        self.recent_by_sender
            .entry(sender)
            .or_default()
            .insert(sequence);
        self.prune_recent_sequences(sender);
    }

    fn ensure_sequence_advances(&self, sender: MemberId, sequence: u64) -> Result<()> {
        if sequence > i64::MAX as u64 {
            return Err(FederationError::RestStaleSequence {
                member_id: sender,
                last: i64::MAX as u64,
                found: sequence,
            });
        }
        if self
            .in_flight_by_sender
            .get(&sender)
            .is_some_and(|sequences| sequences.contains(&sequence))
        {
            let last = self
                .highest_by_sender
                .get(&sender)
                .copied()
                .unwrap_or(sequence);
            return Err(FederationError::RestStaleSequence {
                member_id: sender,
                last,
                found: sequence,
            });
        }

        if let Some(floor) = self.restored_floor_by_sender.get(&sender).copied() {
            if sequence <= floor {
                let last = self
                    .highest_by_sender
                    .get(&sender)
                    .copied()
                    .unwrap_or(floor);
                return Err(FederationError::RestStaleSequence {
                    member_id: sender,
                    last,
                    found: sequence,
                });
            }
        }

        let Some(last) = self.highest_by_sender.get(&sender).copied() else {
            return Ok(());
        };

        if sequence > last {
            return Ok(());
        }

        let recent = self.recent_by_sender.get(&sender);
        if recent.is_some_and(|sequences| sequences.contains(&sequence)) {
            return Err(FederationError::RestStaleSequence {
                member_id: sender,
                last,
                found: sequence,
            });
        }

        if recent.is_some()
            && sequence.saturating_add(FEDERATION_REST_SEQUENCE_REORDER_WINDOW_NANOS) >= last
        {
            if recent.is_some_and(|sequences| {
                sequences.len() >= FEDERATION_REST_SEQUENCE_REORDER_MAX_ENTRIES
                    && sequences
                        .first()
                        .is_some_and(|oldest_retained| sequence < *oldest_retained)
            }) {
                return Err(FederationError::RestStaleSequence {
                    member_id: sender,
                    last,
                    found: sequence,
                });
            }
            return Ok(());
        }

        Err(FederationError::RestStaleSequence {
            member_id: sender,
            last,
            found: sequence,
        })
    }

    fn prune_recent_sequences(&mut self, sender: MemberId) {
        let Some(highest) = self.highest_by_sender.get(&sender).copied() else {
            return;
        };
        let Some(recent) = self.recent_by_sender.get_mut(&sender) else {
            return;
        };
        let cutoff = highest.saturating_sub(FEDERATION_REST_SEQUENCE_REORDER_WINDOW_NANOS);
        if let Some(first) = recent.first().copied() {
            if first < cutoff {
                *recent = recent.split_off(&cutoff);
            }
        }
        if recent.len() > FEDERATION_REST_SEQUENCE_REORDER_MAX_ENTRIES {
            let keep_from = recent
                .iter()
                .nth(recent.len() - FEDERATION_REST_SEQUENCE_REORDER_MAX_ENTRIES)
                .copied()
                .expect("oversized replay set has a retention boundary");
            *recent = recent.split_off(&keep_from);
        }
        if recent.is_empty() {
            self.recent_by_sender.remove(&sender);
        }
    }
}

fn signing_transcript(
    federation_id: FederationId,
    sender: MemberId,
    receiver: MemberId,
    sequence: u64,
    kind: FederationRestMessageKind,
    body_hash: FederationRestBodyHash,
) -> Vec<u8> {
    let mut transcript = Vec::new();
    append_hash_bytes(&mut transcript, FEDERATION_REST_SIGNATURE_VERSION);
    transcript.extend_from_slice(&FEDERATION_REST_API_VERSION.to_be_bytes());
    append_hash_bytes(&mut transcript, &federation_id.to_bytes());
    transcript.extend_from_slice(&sender.get().to_be_bytes());
    transcript.extend_from_slice(&receiver.get().to_be_bytes());
    transcript.extend_from_slice(&sequence.to_be_bytes());
    append_hash_bytes(&mut transcript, kind.as_bytes());
    append_hash_bytes(&mut transcript, &body_hash.to_bytes());
    transcript
}
