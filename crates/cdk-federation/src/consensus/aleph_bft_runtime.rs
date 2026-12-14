use core::fmt;

use std::collections::BTreeMap;
use std::future::Future;
use std::hash::{Hash, Hasher as StdHasher};
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use aleph_bft::{
    DataProvider, Hasher as AlephHasher, Index, Keychain, LocalIO, MultiKeychain, Network,
    NetworkData, NodeCount, NodeIndex, OrderedUnit, Recipient, SignatureSet, SpawnHandle,
    TaskHandle, UnitFinalizationHandler,
};
use cdk::federation::{
    FederationAlephBftError, FederationAlephBftUnitPayload, FederationConfig,
    FederationConsensusRuntime, FederationError, FederationId, MemberConfigPrivate,
    MemberConfigPublic, MemberId, FEDERATION_MAX_ALEPH_BFT_UNIT_PAYLOAD_BYTES,
};
use cdk::nuts::SecretKey;
use cdk_common::database::mint::FederationIndexRange;
use cdk_common::database::DynMintDatabase;
use futures::future::BoxFuture;
use futures::io::{AsyncRead, AsyncWrite};
use parity_scale_codec::{Decode, Encode, Error as CodecError, Input, Output};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, Notify};
use tokio::task::AbortHandle;

use crate::is_retryable_federation_database_error;

/// How long inbound AlephBFT traffic keeps a member on the active proposal cadence.
///
/// Non-submitting members can have no local pending mempool while still needing
/// to create empty units so a peer's data can finalize. Keep that wake-up
/// bounded and purely in-memory.
pub const CDK_ALEPH_BFT_NETWORK_ACTIVITY_GRACE: Duration = Duration::from_secs(10);
const CDK_ALEPH_BFT_FINALIZATION_ACTIVITY_GRACE: Duration = Duration::from_secs(1);
/// Hard byte limit for one active AlephBFT session backup.
pub const MAX_ALEPH_BFT_SESSION_BACKUP_BYTES: usize = 256 * 1024 * 1024;
/// Hard chunk limit for one active AlephBFT session backup.
pub const MAX_ALEPH_BFT_SESSION_BACKUP_CHUNKS: usize = 262_144;
const ALEPH_BFT_BACKUP_LOAD_PAGE_CHUNKS: usize = 1_024;

/// Tracks when an upstream AlephBFT backup replay has crossed every CDK
/// checkpoint watermark for the active session.
#[derive(Debug)]
pub struct CdkAlephBftReplayReadiness {
    remaining_last_finalized_rounds: Mutex<BTreeMap<MemberId, u64>>,
    ready: AtomicBool,
    saw_finalized_unit: AtomicBool,
    ready_notify: Notify,
}

impl CdkAlephBftReplayReadiness {
    fn new(next_unit_index_by_member: BTreeMap<MemberId, u64>) -> Self {
        let remaining_last_finalized_rounds = next_unit_index_by_member
            .into_iter()
            .filter_map(|(member_id, next_unit_index)| {
                next_unit_index
                    .checked_sub(1)
                    .map(|last_finalized_round| (member_id, last_finalized_round))
            })
            .collect::<BTreeMap<_, _>>();
        let ready = remaining_last_finalized_rounds.is_empty();
        Self {
            remaining_last_finalized_rounds: Mutex::new(remaining_last_finalized_rounds),
            ready: AtomicBool::new(ready),
            saw_finalized_unit: AtomicBool::new(false),
            ready_notify: Notify::new(),
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn ready() -> Self {
        Self::new(BTreeMap::new())
    }

    fn record_finalized_round(&self, member_id: MemberId, round: u64) {
        self.saw_finalized_unit.store(true, Ordering::Release);
        if self.is_ready() {
            return;
        }
        let Ok(mut remaining) = self.remaining_last_finalized_rounds.lock() else {
            tracing::warn!(
                %member_id,
                round,
                "AlephBFT replay readiness state is poisoned"
            );
            return;
        };
        if remaining
            .get(&member_id)
            .is_some_and(|last_finalized_round| round >= *last_finalized_round)
        {
            remaining.remove(&member_id);
        }
        if remaining.is_empty() {
            self.ready.store(true, Ordering::Release);
            self.ready_notify.notify_one();
        }
    }

    /// Return whether at least one finalized unit was delivered by the session.
    #[must_use]
    pub fn saw_finalized_unit(&self) -> bool {
        self.saw_finalized_unit.load(Ordering::Acquire)
    }

    /// Return whether backup replay has reached the complete checkpoint unit
    /// frontier for every configured member.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Wait until backup replay has reached every checkpoint unit frontier.
    pub async fn wait_until_ready(&self) {
        while !self.is_ready() {
            self.ready_notify.notified().await;
        }
    }
}

/// SHA-256 hasher used by CDK's AlephBFT session units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdkAlephBftHasher;

impl AlephHasher for CdkAlephBftHasher {
    type Hash = [u8; 32];

    fn hash(s: &[u8]) -> Self::Hash {
        Sha256::digest(s).into()
    }
}

/// Concrete upstream AlephBFT network payload used by CDK federation sessions.
pub type CdkAlephBftNetworkData = NetworkData<
    CdkAlephBftHasher,
    CdkAlephBftData,
    CdkAlephBftSignature,
    SignatureSet<CdkAlephBftSignature>,
>;

/// Outbound message emitted by the AlephBFT network adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdkAlephBftOutboundMessage<D> {
    /// Opaque AlephBFT payload to deliver.
    pub data: D,
    /// AlephBFT recipient chosen by the protocol.
    pub recipient: Recipient,
}

/// Inbound network message with its encoded byte length for the bounded
/// inbound byte budget.
#[derive(Debug, Clone)]
pub struct CdkAlephBftInboundEnvelope<D> {
    /// Decoded AlephBFT payload.
    pub data: D,
    /// Encoded size in bytes at admission time.
    pub byte_len: usize,
}

/// Channel-backed AlephBFT network implementation.
pub struct CdkAlephBftNetwork<D> {
    incoming: mpsc::Receiver<CdkAlephBftInboundEnvelope<D>>,
    outgoing: mpsc::Sender<CdkAlephBftOutboundMessage<D>>,
    buffered_inbound_bytes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl<D> fmt::Debug for CdkAlephBftNetwork<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CdkAlephBftNetwork").finish_non_exhaustive()
    }
}

/// Test and transport bridge handle for a [`CdkAlephBftNetwork`].
pub struct CdkAlephBftNetworkHandle<D> {
    incoming: mpsc::Sender<CdkAlephBftInboundEnvelope<D>>,
    outgoing: mpsc::Receiver<CdkAlephBftOutboundMessage<D>>,
    buffered_inbound_bytes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl<D> fmt::Debug for CdkAlephBftNetworkHandle<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CdkAlephBftNetworkHandle")
            .finish_non_exhaustive()
    }
}

impl<D> CdkAlephBftNetwork<D> {
    /// Create a network plus bridge handle for injecting inbound and draining outbound messages.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn new_pair() -> (Self, CdkAlephBftNetworkHandle<D>) {
        Self::new_pair_with_capacity(crate::federation_aleph_bft_channel_capacity())
    }

    /// Create a network plus bridge handle with an explicit bounded channel capacity.
    pub fn new_pair_with_capacity(capacity: usize) -> (Self, CdkAlephBftNetworkHandle<D>) {
        let (incoming_sender, incoming_receiver) = mpsc::channel(capacity);
        let (outgoing_sender, outgoing_receiver) = mpsc::channel(capacity);
        let buffered_inbound_bytes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        (
            Self {
                incoming: incoming_receiver,
                outgoing: outgoing_sender,
                buffered_inbound_bytes: buffered_inbound_bytes.clone(),
            },
            CdkAlephBftNetworkHandle {
                incoming: incoming_sender,
                outgoing: outgoing_receiver,
                buffered_inbound_bytes,
            },
        )
    }
}

impl<D> CdkAlephBftNetworkHandle<D> {
    /// Queue an inbound message as if it arrived from the federation transport.
    pub fn queue_incoming(&self, data: D) -> Result<(), mpsc::error::SendError<D>> {
        self.incoming
            .try_send(CdkAlephBftInboundEnvelope { data, byte_len: 0 })
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(envelope)
                | mpsc::error::TrySendError::Closed(envelope) => {
                    mpsc::error::SendError(envelope.data)
                }
            })
    }

    /// Send an inbound message, awaiting capacity when the bounded queue is
    /// full and failing only when the local network receiver is closed.
    pub async fn send_incoming(&self, data: D) -> Result<(), mpsc::error::SendError<D>> {
        self.incoming
            .send(CdkAlephBftInboundEnvelope { data, byte_len: 0 })
            .await
            .map_err(|err| mpsc::error::SendError(err.0.data))
    }

    /// Return a cloneable sender for wiring authenticated inbound transport messages.
    pub fn incoming_sender(&self) -> mpsc::Sender<CdkAlephBftInboundEnvelope<D>> {
        self.incoming.clone()
    }

    /// Shared buffered-byte counter for the bounded inbound byte budget.
    pub fn buffered_inbound_bytes(&self) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
        self.buffered_inbound_bytes.clone()
    }

    /// Receive the next outbound message produced by AlephBFT.
    pub async fn next_outgoing(&mut self) -> Option<CdkAlephBftOutboundMessage<D>> {
        self.outgoing.recv().await
    }

    /// Try to receive the next outbound message without waiting.
    pub fn try_next_outgoing(&mut self) -> Option<CdkAlephBftOutboundMessage<D>> {
        self.outgoing.try_recv().ok()
    }

    /// Return the current outbound bridge depth for diagnostics.
    pub fn outbound_queue_len(&self) -> usize {
        self.outgoing.len()
    }
}

#[async_trait::async_trait]
impl<D> Network<D> for CdkAlephBftNetwork<D>
where
    D: Send + 'static,
{
    fn send(&self, data: D, recipient: Recipient) {
        match self
            .outgoing
            .try_send(CdkAlephBftOutboundMessage { data, recipient })
        {
            Ok(()) => {
                #[cfg(any(test, feature = "test-utils"))]
                crate::consensus::aleph_bft_latency::record_network_outbound_enqueued(
                    self.outgoing
                        .max_capacity()
                        .saturating_sub(self.outgoing.capacity()),
                );
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                #[cfg(any(test, feature = "test-utils"))]
                crate::consensus::aleph_bft_latency::record_network_outbound_dropped();
                tracing::debug!(
                    "AlephBFT network outbound queue is full; dropping message, rebroadcast will cover"
                );
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::warn!("AlephBFT network outbound bridge is closed");
            }
        }
    }

    async fn next_event(&mut self) -> Option<D> {
        let envelope = self.incoming.recv().await?;
        let release = self.buffered_inbound_bytes.fetch_update(
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
            |buffered| Some(buffered.saturating_sub(envelope.byte_len)),
        );
        if let Ok(buffered) = release {
            if buffered < envelope.byte_len {
                tracing::error!(
                    buffered,
                    released = envelope.byte_len,
                    "AlephBFT inbound byte counter violated its reservation invariant"
                );
            }
        }
        Some(envelope.data)
    }
}

/// Schnorr signature bytes used by CDK's AlephBFT keychain adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Encode, Decode)]
pub struct CdkAlephBftSignature([u8; 64]);

impl CdkAlephBftSignature {
    fn from_schnorr(signature: cdk::secp256k1::schnorr::Signature) -> Self {
        Self(signature.serialize())
    }

    fn as_schnorr(self) -> Option<cdk::secp256k1::schnorr::Signature> {
        cdk::secp256k1::schnorr::Signature::from_slice(&self.0).ok()
    }
}

/// AlephBFT keychain backed by the federation secp256k1 identity roster.
#[derive(Debug, Clone)]
pub struct CdkAlephBftKeychain {
    federation_id: FederationId,
    private_config: MemberConfigPrivate,
    members_by_node: Vec<(MemberId, MemberConfigPublic)>,
    local_index: NodeIndex,
    node_count: NodeCount,
}

impl CdkAlephBftKeychain {
    /// Build an AlephBFT keychain from the validated federation config and local identity key.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn try_new(
        public_config: &FederationConfig,
        private_config: MemberConfigPrivate,
    ) -> Result<Self, cdk::Error> {
        public_config.validate()?;
        Self::try_new_for_validated_config(public_config, private_config)
    }

    /// Build a keychain from a public config already validated by the runtime config.
    pub fn try_new_for_validated_config(
        public_config: &FederationConfig,
        private_config: MemberConfigPrivate,
    ) -> Result<Self, cdk::Error> {
        if !matches!(&private_config.identity_secret_key, SecretKey::Secp256k1(_)) {
            return Err(cdk::Error::Custom(format!(
                "AlephBFT keychain requires secp256k1 identity key for member {}",
                private_config.member_id
            )));
        }
        if let Some(federation_id) = private_config.federation_id {
            if federation_id != public_config.federation_id {
                return Err(cdk::Error::from(FederationError::FederationIdMismatch {
                    expected: public_config.federation_id,
                    found: federation_id,
                }));
            }
        }

        let node_count = NodeCount(public_config.members.len());
        let expected_consensus_threshold = u16::try_from(node_count.consensus_threshold().0)
            .map_err(|_| cdk::Error::Custom("AlephBFT node count exceeds u16".to_string()))?;
        if public_config.threshold_params.consensus_threshold != expected_consensus_threshold {
            return Err(FederationError::AlephBft(
                FederationAlephBftError::InvalidConsensusThreshold {
                    expected: expected_consensus_threshold,
                    found: public_config.threshold_params.consensus_threshold,
                },
            )
            .into());
        }

        let mut members_by_node = Vec::with_capacity(public_config.members.len());
        let mut local_index = None;
        for (index, (member_id, member)) in public_config.members.iter().enumerate() {
            if *member_id == private_config.member_id {
                local_index = Some(NodeIndex(index));
                if private_config.identity_secret_key.public_key() != member.identity_public_key {
                    return Err(cdk::Error::from(FederationError::PrivateIdentityMismatch {
                        member_id: *member_id,
                    }));
                }
            }
            members_by_node.push((*member_id, member.clone()));
        }
        let local_index = local_index.ok_or(cdk::Error::from(FederationError::UnknownMember {
            member_id: private_config.member_id,
        }))?;

        Ok(Self {
            federation_id: public_config.federation_id,
            private_config,
            members_by_node,
            local_index,
            node_count,
        })
    }

    /// Return the federation member represented by a given AlephBFT node index.
    pub fn member_for_node(&self, node: NodeIndex) -> Option<MemberId> {
        self.members_by_node
            .get(node.0)
            .map(|(member_id, _)| *member_id)
    }

    /// Return the federation authenticated by this keychain.
    pub fn federation_id(&self) -> FederationId {
        self.federation_id
    }

    /// Return the federation member config represented by a given AlephBFT node index.
    pub fn member_config_for_node(&self, node: NodeIndex) -> Option<&MemberConfigPublic> {
        self.members_by_node.get(node.0).map(|(_, member)| member)
    }

    /// Return the local federation member represented by this keychain.
    pub fn local_member(&self) -> MemberId {
        self.private_config.member_id
    }

    /// Return all configured remote federation members.
    pub fn remote_members(&self) -> Vec<MemberConfigPublic> {
        self.members_by_node
            .iter()
            .filter(|(member_id, _)| *member_id != self.private_config.member_id)
            .map(|(_, member)| member.clone())
            .collect()
    }

    /// Remote acknowledgements needed before an everyone-delivery has reached
    /// the AlephBFT consensus threshold, accounting for local loopback.
    pub fn remote_delivery_threshold(&self, remote_member_count: usize) -> usize {
        self.node_count
            .consensus_threshold()
            .0
            .saturating_sub(1)
            .min(remote_member_count)
    }
}

impl Index for CdkAlephBftKeychain {
    fn index(&self) -> NodeIndex {
        self.local_index
    }
}

impl Keychain for CdkAlephBftKeychain {
    type Signature = CdkAlephBftSignature;

    fn node_count(&self) -> NodeCount {
        self.node_count
    }

    fn sign(&self, msg: &[u8]) -> Self::Signature {
        CdkAlephBftSignature::from_schnorr(
            self.private_config
                .identity_secret_key
                .sign(msg)
                .expect("validated secp256k1 federation identity key signs AlephBFT messages"),
        )
    }

    fn verify(&self, msg: &[u8], signature: &Self::Signature, index: NodeIndex) -> bool {
        let Some((_, member)) = self.members_by_node.get(index.0) else {
            return false;
        };
        let Some(signature) = signature.as_schnorr() else {
            return false;
        };

        member.identity_public_key.verify(msg, &signature).is_ok()
    }
}

impl MultiKeychain for CdkAlephBftKeychain {
    type PartialMultisignature = SignatureSet<CdkAlephBftSignature>;

    fn bootstrap_multi(
        &self,
        signature: &Self::Signature,
        index: NodeIndex,
    ) -> Self::PartialMultisignature {
        let mut partial = SignatureSet::with_size(self.node_count());
        partial.insert(index, *signature);
        partial
    }

    fn is_complete(&self, msg: &[u8], partial: &Self::PartialMultisignature) -> bool {
        if partial.iter().count() < self.node_count().consensus_threshold().0 {
            return false;
        }

        partial
            .iter()
            .all(|(index, signature)| self.verify(msg, signature, index))
    }
}

/// AlephBFT data wrapper that preserves CDK's canonical consensus encoding.
#[derive(Debug, Clone)]
pub struct CdkAlephBftData {
    canonical: Vec<u8>,
    payload: FederationAlephBftUnitPayload,
}

impl CdkAlephBftData {
    /// Wrap a validated CDK unit payload for AlephBFT ordering.
    pub fn try_from_payload(
        payload: FederationAlephBftUnitPayload,
    ) -> Result<Self, FederationError> {
        let canonical = payload.canonical_bytes()?;
        Ok(Self { canonical, payload })
    }

    /// Return the CDK unit payload ordered by AlephBFT.
    pub fn payload(&self) -> &FederationAlephBftUnitPayload {
        &self.payload
    }

    /// Return the ordered CDK unit payload.
    pub fn into_payload(self) -> FederationAlephBftUnitPayload {
        self.payload
    }

    /// Return the exact canonical bytes encoded into AlephBFT messages.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn canonical_bytes(&self) -> &[u8] {
        &self.canonical
    }
}

impl PartialEq for CdkAlephBftData {
    fn eq(&self, other: &Self) -> bool {
        self.canonical == other.canonical
    }
}

impl Eq for CdkAlephBftData {}

impl Hash for CdkAlephBftData {
    fn hash<H>(&self, state: &mut H)
    where
        H: StdHasher,
    {
        self.canonical.hash(state);
    }
}

impl Encode for CdkAlephBftData {
    fn size_hint(&self) -> usize {
        self.canonical.size_hint()
    }

    fn encode_to<T>(&self, dest: &mut T)
    where
        T: Output + ?Sized,
    {
        self.canonical.encode_to(dest);
    }
}

impl Decode for CdkAlephBftData {
    fn decode<I>(input: &mut I) -> Result<Self, CodecError>
    where
        I: Input,
    {
        let canonical = Vec::<u8>::decode(input)?;
        let payload = serde_json::from_slice::<FederationAlephBftUnitPayload>(&canonical)
            .map_err(|_| CodecError::from("invalid CDK AlephBFT data JSON"))?;
        let data = Self::try_from_payload(payload)
            .map_err(|_| CodecError::from("invalid CDK AlephBFT unit payload"))?;
        if data.canonical != canonical {
            return Err(CodecError::from("non-canonical CDK AlephBFT data encoding"));
        }

        Ok(data)
    }
}

#[derive(Debug, Clone, Default)]
struct CdkAlephBftActivityHintState {
    local_pending: bool,
    network_activity: BTreeMap<[u8; 32], Instant>,
}

/// In-memory hint used to keep AlephBFT proposal cadence warm only around work.
#[derive(Debug, Clone, Default)]
pub struct CdkAlephBftActivityHint {
    state: Arc<Mutex<CdkAlephBftActivityHintState>>,
    changed: Arc<tokio::sync::Notify>,
}

impl CdkAlephBftActivityHint {
    /// Mark this member as having locally queued or pending-finalization work.
    pub fn mark_local_pending(&self) {
        self.set_local_pending(true);
    }

    /// Update whether this member still has local pending consensus work.
    pub fn set_local_pending(&self, pending: bool) {
        if let Ok(mut state) = self.state.lock() {
            state.local_pending = pending;
        }
        if pending {
            self.changed.notify_one();
        }
    }

    /// Wake the data provider without changing local/network pending flags.
    pub fn wake_session(&self) {
        self.changed.notify_one();
    }

    /// Mark recent inbound AlephBFT network traffic from a peer.
    pub fn mark_network_activity(&self, activity_ids: impl IntoIterator<Item = [u8; 32]>) {
        let deadline = Instant::now() + CDK_ALEPH_BFT_NETWORK_ACTIVITY_GRACE;
        if let Ok(mut state) = self.state.lock() {
            for activity_id in activity_ids {
                state.network_activity.insert(activity_id, deadline);
            }
        }
        self.changed.notify_one();
    }

    /// Bound peer-driven active cadence once the corresponding data finalizes.
    fn mark_network_activity_finalized(&self, activity_ids: impl IntoIterator<Item = [u8; 32]>) {
        let deadline = Instant::now() + CDK_ALEPH_BFT_FINALIZATION_ACTIVITY_GRACE;
        if let Ok(mut state) = self.state.lock() {
            for activity_id in activity_ids {
                if let Some(existing) = state.network_activity.get_mut(&activity_id) {
                    *existing = (*existing).min(deadline);
                }
            }
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn clear_network_activity(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.network_activity.clear();
        }
    }

    /// Return whether this session should use active proposal cadence.
    pub fn is_active(&self) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if state.local_pending {
            return true;
        }

        let now = Instant::now();
        state.network_activity.retain(|_, deadline| *deadline > now);
        !state.network_activity.is_empty()
    }

    /// Wait until local work or relevant peer traffic makes the session active.
    async fn wait_for_activity(&self) {
        loop {
            let changed = self.changed.notified();
            if self.is_active() {
                return;
            }
            changed.await;
        }
    }
}

/// Compute the deterministic session cut round strictly below `max_round`.
///
/// Every honest member applies finalized batch payloads only for batches whose
/// elected head round is `<= cut_round`, stops proposing new data at
/// `cut_round`, and lets the remaining empty tail rounds run so peers finalize
/// `cut_round` before rotating to the next session.
#[must_use]
pub const fn aleph_bft_session_cut_round(max_round: u16) -> u16 {
    if max_round >= 64 {
        max_round.saturating_sub(32)
    } else {
        max_round.saturating_sub(5)
    }
}

/// Shared async backpressure coordinator between the synchronous AlephBFT
/// finalization callback and the async apply loop.
#[derive(Debug)]
pub struct CdkAlephBftFinalizedBackpressure {
    capacity: usize,
    in_flight: AtomicUsize,
    closed: AtomicBool,
    notify: Notify,
}

impl CdkAlephBftFinalizedBackpressure {
    /// Create a backpressure controller with `capacity` in-flight finalized units.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            in_flight: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    fn record_enqueued(&self) {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
    }

    fn record_dequeued(&self) {
        let prev = self.in_flight.fetch_sub(1, Ordering::AcqRel);
        if prev <= self.capacity {
            self.notify.notify_waiters();
        }
    }

    fn mark_closed(&self) {
        self.closed.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    fn is_full(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
            && self.in_flight.load(Ordering::Acquire) >= self.capacity
    }

    async fn wait_for_capacity(&self) {
        loop {
            let notified = self.notify.notified();
            if !self.is_full() {
                return;
            }
            notified.await;
        }
    }
}

/// Receiver for finalized AlephBFT units that releases backpressure as the
/// apply loop drains units.
#[derive(Debug)]
pub struct CdkAlephBftFinalizedUnitsReceiver {
    receiver: mpsc::UnboundedReceiver<CdkAlephBftFinalizedUnit>,
    backpressure: Arc<CdkAlephBftFinalizedBackpressure>,
}

impl CdkAlephBftFinalizedUnitsReceiver {
    /// Receive the next finalized unit, releasing one backpressure slot.
    pub async fn recv(&mut self) -> Option<CdkAlephBftFinalizedUnit> {
        let unit = self.receiver.recv().await;
        if unit.is_some() {
            self.backpressure.record_dequeued();
        }
        unit
    }

    /// Try to receive a finalized unit without awaiting.
    pub fn try_recv(&mut self) -> Result<CdkAlephBftFinalizedUnit, mpsc::error::TryRecvError> {
        let unit = self.receiver.try_recv()?;
        self.backpressure.record_dequeued();
        Ok(unit)
    }
}

impl Drop for CdkAlephBftFinalizedUnitsReceiver {
    fn drop(&mut self) {
        self.backpressure.mark_closed();
    }
}

/// Runtime-backed data provider for upstream AlephBFT sessions.
#[derive(Debug, Clone)]
pub struct CdkAlephBftDataProvider {
    consensus: Arc<tokio::sync::Mutex<FederationConsensusRuntime>>,
    activity_hint: CdkAlephBftActivityHint,
    stop_proposing: Arc<AtomicBool>,
}

impl CdkAlephBftDataProvider {
    /// Create a data provider with a shared AlephBFT activity hint.
    pub fn with_activity_hint(
        consensus: Arc<tokio::sync::Mutex<FederationConsensusRuntime>>,
        activity_hint: CdkAlephBftActivityHint,
    ) -> Self {
        Self::with_activity_hint_and_stop(
            consensus,
            activity_hint,
            Arc::new(AtomicBool::new(false)),
        )
    }

    fn with_activity_hint_and_stop(
        consensus: Arc<tokio::sync::Mutex<FederationConsensusRuntime>>,
        activity_hint: CdkAlephBftActivityHint,
        stop_proposing: Arc<AtomicBool>,
    ) -> Self {
        Self {
            consensus,
            activity_hint,
            stop_proposing,
        }
    }
}

#[async_trait::async_trait]
impl DataProvider for CdkAlephBftDataProvider {
    type Output = CdkAlephBftData;

    async fn get_data(&mut self) -> Option<Self::Output> {
        loop {
            if self.stop_proposing.load(Ordering::Acquire) {
                return None;
            }
            let payload = {
                let mut consensus = self.consensus.lock().await;
                let payload = match consensus.next_aleph_bft_unit_payload() {
                    Ok(payload) => payload,
                    Err(err) => {
                        tracing::warn!("AlephBFT data provider could not build CDK unit: {}", err);
                        return None;
                    }
                };
                let pending_after = consensus.pending_mempool_len();
                self.activity_hint.set_local_pending(pending_after > 0);
                payload
            };

            match payload {
                Some(payload) => {
                    crate::consensus::aleph_bft_latency::record(
                        crate::consensus::aleph_bft_latency::CdkAlephBftLatencyStage::DataProviderYielded,
                        payload.operation_ids.iter().copied(),
                    );
                    match CdkAlephBftData::try_from_payload(payload) {
                        Ok(data) => return Some(data),
                        Err(err) => {
                            tracing::warn!(
                                "AlephBFT data provider rejected CDK unit encoding: {}",
                                err
                            );
                            return None;
                        }
                    }
                }
                None if self.activity_hint.is_active() => return None,
                None => self.activity_hint.wait_for_activity().await,
            }
        }
    }
}

/// A finalized CDK payload plus identity and ordering metadata authenticated by AlephBFT.
#[derive(Debug, Clone)]
pub struct CdkAlephBftFinalizedUnit {
    payload: FederationAlephBftUnitPayload,
    federation_id: FederationId,
    session: u64,
    creator: MemberId,
    round: u16,
}

impl CdkAlephBftFinalizedUnit {
    /// Return operation IDs for latency tracking before consuming this unit.
    pub fn operation_ids(&self) -> &[cdk::federation::FederationOperationId] {
        &self.payload.operation_ids
    }

    /// Return the authenticated member that created the ordered AlephBFT unit.
    pub fn creator(&self) -> MemberId {
        self.creator
    }

    /// Return the authenticated AlephBFT round used as the member-local unit index.
    pub fn round(&self) -> u16 {
        self.round
    }

    /// Replace untrusted payload metadata with the authenticated AlephBFT context.
    pub fn into_authenticated_payload(
        self,
    ) -> Result<FederationAlephBftUnitPayload, FederationError> {
        if self.payload.items.is_empty() {
            return Err(FederationError::AlephBft(
                FederationAlephBftError::EmptyUnit,
            ));
        }
        let payload = FederationAlephBftUnitPayload::new(
            self.federation_id,
            self.creator,
            self.session,
            u64::from(self.round),
            self.payload.items,
        )?;
        payload.ensure_within_size_limit(FEDERATION_MAX_ALEPH_BFT_UNIT_PAYLOAD_BYTES)?;
        Ok(payload)
    }
}
/// Finalization handler that hands ordered CDK units back to the mint runtime.
#[derive(Debug)]
pub struct CdkAlephBftFinalizationHandler {
    finalized_units: mpsc::UnboundedSender<CdkAlephBftFinalizedUnit>,
    backpressure: Arc<CdkAlephBftFinalizedBackpressure>,
    activity_hint: CdkAlephBftActivityHint,
    keychain: CdkAlephBftKeychain,
    session: u64,
    replay_readiness: Arc<CdkAlephBftReplayReadiness>,
    local_applied_next_unit_index_by_member: BTreeMap<MemberId, u64>,
    cut_round: u16,
    cut_round_reached: Arc<AtomicBool>,
    stop_proposing: Arc<AtomicBool>,
}

impl CdkAlephBftFinalizationHandler {
    /// Create a handler that forwards finalized unit payloads to an async apply loop.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn new(
        finalized_units: mpsc::UnboundedSender<CdkAlephBftFinalizedUnit>,
        keychain: CdkAlephBftKeychain,
        session: u64,
    ) -> Self {
        Self::with_activity_hint(
            finalized_units,
            CdkAlephBftActivityHint::default(),
            keychain,
            session,
        )
    }

    #[cfg(any(test, feature = "test-utils"))]
    fn with_activity_hint(
        finalized_units: mpsc::UnboundedSender<CdkAlephBftFinalizedUnit>,
        activity_hint: CdkAlephBftActivityHint,
        keychain: CdkAlephBftKeychain,
        session: u64,
    ) -> Self {
        Self::with_session_controls(
            finalized_units,
            Arc::new(CdkAlephBftFinalizedBackpressure::new(
                crate::federation_aleph_bft_channel_capacity(),
            )),
            activity_hint,
            keychain,
            session,
            Arc::new(CdkAlephBftReplayReadiness::ready()),
            BTreeMap::new(),
            u16::MAX,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_session_controls(
        finalized_units: mpsc::UnboundedSender<CdkAlephBftFinalizedUnit>,
        backpressure: Arc<CdkAlephBftFinalizedBackpressure>,
        activity_hint: CdkAlephBftActivityHint,
        keychain: CdkAlephBftKeychain,
        session: u64,
        replay_readiness: Arc<CdkAlephBftReplayReadiness>,
        local_applied_next_unit_index_by_member: BTreeMap<MemberId, u64>,
        cut_round: u16,
        cut_round_reached: Arc<AtomicBool>,
        stop_proposing: Arc<AtomicBool>,
    ) -> Self {
        Self {
            finalized_units,
            backpressure,
            activity_hint,
            keychain,
            session,
            replay_readiness,
            local_applied_next_unit_index_by_member,
            cut_round,
            cut_round_reached,
            stop_proposing,
        }
    }

    fn record_finalized_data(&self, data: &CdkAlephBftData) {
        crate::consensus::aleph_bft_latency::record(
            crate::consensus::aleph_bft_latency::CdkAlephBftLatencyStage::FinalizedDataReceived,
            data.payload().operation_ids.iter().copied(),
        );
        self.activity_hint.mark_network_activity_finalized(
            std::iter::once(data.payload().body_hash.to_bytes()).chain(
                data.payload()
                    .operation_ids
                    .iter()
                    .map(|operation_id| operation_id.to_bytes()),
            ),
        );
    }

    /// Enqueue one finalized unit for the apply loop without blocking or
    /// panicking on the synchronous AlephBFT callback thread. Backpressure is
    /// enforced asynchronously inside `CdkAlephBftDbBackupWriter::poll_flush`.
    fn queue_finalized_unit(&mut self, finalized_unit: CdkAlephBftFinalizedUnit) {
        self.backpressure.record_enqueued();
        if self.finalized_units.send(finalized_unit).is_err() {
            self.backpressure.record_dequeued();
            tracing::warn!("AlephBFT finalized CDK unit receiver is closed");
        }
    }
}

impl UnitFinalizationHandler for CdkAlephBftFinalizationHandler {
    type Data = CdkAlephBftData;
    type Hasher = CdkAlephBftHasher;

    fn batch_finalized(&mut self, batch: Vec<OrderedUnit<Self::Data, Self::Hasher>>) {
        #[cfg(feature = "prometheus")]
        {
            let units_with_data = batch.iter().filter(|unit| unit.data.is_some()).count();
            let units_without_data = batch.len().saturating_sub(units_with_data);
            cdk_prometheus::METRICS.record_federation_performance_work(
                cdk_prometheus::FederationPerformanceWork::AlephBftFinalizedUnitsWithData,
                u64::try_from(units_with_data).unwrap_or(u64::MAX),
            );
            cdk_prometheus::METRICS.record_federation_performance_work(
                cdk_prometheus::FederationPerformanceWork::AlephBftFinalizedUnitsWithoutData,
                u64::try_from(units_without_data).unwrap_or(u64::MAX),
            );
        }
        // In aleph-bft `Units::remove_batch`, the elected batch head is always
        // placed last; its round advances strictly as 0, 1, 2, ... identically
        // across all honest members.
        let batch_head_round = batch.last().map(|unit| unit.round);
        let past_cut_round = batch_head_round.is_some_and(|round| round > self.cut_round);
        for unit in batch {
            let Some(creator) = self.keychain.member_for_node(unit.creator) else {
                tracing::warn!(
                    creator_index = unit.creator.0,
                    "AlephBFT finalized a unit for an unknown creator index"
                );
                continue;
            };
            self.replay_readiness
                .record_finalized_round(creator, u64::from(unit.round));
            if past_cut_round {
                continue;
            }
            if let Some(data) = unit.data {
                self.record_finalized_data(&data);
                let already_applied = self
                    .local_applied_next_unit_index_by_member
                    .get(&creator)
                    .copied()
                    .is_some_and(|next_index| u64::from(unit.round) < next_index);
                if already_applied {
                    continue;
                }
                let finalized_unit = CdkAlephBftFinalizedUnit {
                    payload: data.into_payload(),
                    federation_id: self.keychain.federation_id(),
                    session: self.session,
                    creator,
                    round: unit.round,
                };
                self.queue_finalized_unit(finalized_unit);
            }
        }
        if batch_head_round.is_some_and(|round| round >= self.cut_round) {
            self.stop_proposing.store(true, Ordering::Release);
            self.cut_round_reached.store(true, Ordering::Release);
            // Wake an idle data provider so it immediately yields None and lets
            // the empty tail rounds finish cleanly.
            self.activity_hint.wake_session();
        }
    }
}

/// In-memory backup fixture for testing the AlephBFT IO contract.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, Clone, Default)]
pub struct CdkAlephBftBackup {
    bytes: Arc<Mutex<Vec<u8>>>,
}

#[cfg(any(test, feature = "test-utils"))]
impl CdkAlephBftBackup {
    /// Create an empty backup byte store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a backup byte store initialized from persisted bytes.
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self {
            bytes: Arc::new(Mutex::new(bytes)),
        }
    }

    /// Create an append-only backup writer.
    pub fn writer(&self) -> CdkAlephBftBackupWriter {
        CdkAlephBftBackupWriter {
            bytes: Arc::clone(&self.bytes),
        }
    }

    /// Create a snapshot reader over the currently persisted backup bytes.
    pub fn try_reader(&self) -> Result<CdkAlephBftBackupReader, cdk::Error> {
        Ok(CdkAlephBftBackupReader {
            bytes: self.snapshot()?,
            position: 0,
        })
    }

    /// Return a snapshot of all currently persisted backup bytes.
    pub fn snapshot(&self) -> Result<Vec<u8>, cdk::Error> {
        self.bytes
            .lock()
            .map(|bytes| bytes.clone())
            .map_err(|_| cdk::Error::Custom("AlephBFT backup byte store is poisoned".to_string()))
    }
}

/// Snapshot reader for AlephBFT backup bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdkAlephBftBackupReader {
    bytes: Vec<u8>,
    position: usize,
}

impl AsyncRead for CdkAlephBftBackupReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let remaining = self.bytes.len().saturating_sub(self.position);
        let count = remaining.min(buf.len());
        if count == 0 {
            return Poll::Ready(Ok(0));
        }

        let start = self.position;
        let end = start.saturating_add(count);
        buf[..count].copy_from_slice(&self.bytes[start..end]);
        self.position = end;

        Poll::Ready(Ok(count))
    }
}

/// Append-only writer for the in-memory backup fixture.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, Clone)]
pub struct CdkAlephBftBackupWriter {
    bytes: Arc<Mutex<Vec<u8>>>,
}

#[cfg(any(test, feature = "test-utils"))]
impl AsyncWrite for CdkAlephBftBackupWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.bytes.lock() {
            Ok(mut bytes) => {
                bytes.extend_from_slice(buf);
                Poll::Ready(Ok(buf.len()))
            }
            Err(_) => Poll::Ready(Err(io::Error::other(
                "AlephBFT backup byte store is poisoned",
            ))),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Mint database backed AlephBFT backup bytes for one local session.
#[derive(Clone)]
pub struct CdkAlephBftDbBackup {
    db: DynMintDatabase,
    session_id: u64,
}

impl fmt::Debug for CdkAlephBftDbBackup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CdkAlephBftDbBackup")
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl CdkAlephBftDbBackup {
    /// Create a database backed backup handle for a local AlephBFT session.
    pub fn new(db: DynMintDatabase, session_id: u64) -> Self {
        Self { db, session_id }
    }

    /// Create a reader over the currently persisted backup bytes.
    #[cfg(any(test, feature = "test-utils"))]
    pub async fn try_reader(&self) -> Result<CdkAlephBftBackupReader, cdk::Error> {
        let (chunks, _) = load_bounded_aleph_bft_backup_chunks(&self.db, self.session_id).await?;
        let bytes = chunks.concat();

        Ok(CdkAlephBftBackupReader { bytes, position: 0 })
    }

    /// Create an append-only writer that durably persists on flush or close.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn writer(&self) -> CdkAlephBftDbBackupWriter {
        self.writer_with_replayed_bytes(Vec::new(), 0)
    }

    fn writer_with_replayed_bytes(
        &self,
        replayed_bytes: Vec<u8>,
        persisted_chunks: usize,
    ) -> CdkAlephBftDbBackupWriter {
        let replay_match_active = !replayed_bytes.is_empty();
        let persisted_bytes = replayed_bytes.len();
        CdkAlephBftDbBackupWriter {
            db: Arc::clone(&self.db),
            session_id: self.session_id,
            state: Arc::new(Mutex::new(CdkAlephBftDbBackupWriterState {
                replayed_bytes,
                replay_match_active,
                persisted_bytes,
                persisted_chunks,
                ..CdkAlephBftDbBackupWriterState::default()
            })),
            backpressure: None,
        }
    }

    async fn try_replay_io(
        &self,
    ) -> Result<
        (
            CdkAlephBftBackupReader,
            CdkAlephBftDbBackupWriter,
            usize,
            usize,
        ),
        cdk::Error,
    > {
        let (chunks, total_bytes) =
            load_bounded_aleph_bft_backup_chunks(&self.db, self.session_id).await?;
        let persisted_chunks = chunks.len();
        let bytes = chunks.concat();

        Ok((
            CdkAlephBftBackupReader {
                bytes: bytes.clone(),
                position: 0,
            },
            self.writer_with_replayed_bytes(bytes, persisted_chunks),
            persisted_chunks,
            total_bytes,
        ))
    }
}

async fn load_bounded_aleph_bft_backup_chunks(
    db: &DynMintDatabase,
    session_id: u64,
) -> Result<(Vec<Vec<u8>>, usize), cdk::Error> {
    let metadata = db
        .get_federation_aleph_bft_backup_metadata(session_id)
        .await
        .map_err(cdk::Error::Database)?;
    if metadata.chunk_count > MAX_ALEPH_BFT_SESSION_BACKUP_CHUNKS as u64 {
        return Err(cdk::Error::Custom(format!(
            "AlephBFT session {session_id} backup exceeds the {MAX_ALEPH_BFT_SESSION_BACKUP_CHUNKS} chunk limit"
        )));
    }
    if metadata.total_bytes > MAX_ALEPH_BFT_SESSION_BACKUP_BYTES as u64 {
        return Err(cdk::Error::Custom(format!(
            "AlephBFT session {session_id} backup exceeds the {MAX_ALEPH_BFT_SESSION_BACKUP_BYTES} byte limit"
        )));
    }
    let expected_chunks = usize::try_from(metadata.chunk_count).map_err(|_| {
        cdk::Error::Custom(format!(
            "AlephBFT session {session_id} backup chunk count does not fit in usize"
        ))
    })?;
    let mut chunks = Vec::with_capacity(expected_chunks);
    let mut total_bytes = 0usize;
    loop {
        let remaining_chunks = MAX_ALEPH_BFT_SESSION_BACKUP_CHUNKS.saturating_sub(chunks.len());
        let limit = ALEPH_BFT_BACKUP_LOAD_PAGE_CHUNKS.min(remaining_chunks.saturating_add(1));
        let from_chunk = u64::try_from(chunks.len()).map_err(|_| {
            cdk::Error::Custom(format!(
                "AlephBFT session {session_id} backup chunk count does not fit in u64"
            ))
        })?;
        let page = db
            .get_federation_aleph_bft_backup_chunks(
                session_id,
                FederationIndexRange::limited(from_chunk, limit),
            )
            .await
            .map_err(cdk::Error::Database)?;
        if page.len() > remaining_chunks {
            return Err(cdk::Error::Custom(format!(
                "AlephBFT session {session_id} backup exceeds the {MAX_ALEPH_BFT_SESSION_BACKUP_CHUNKS} chunk limit"
            )));
        }
        if page.is_empty() {
            break;
        }
        let page_len = page.len();
        for chunk in page {
            if chunk.is_empty() {
                return Err(cdk::Error::Custom(format!(
                    "AlephBFT session {session_id} backup contains an empty chunk"
                )));
            }
            total_bytes = total_bytes.checked_add(chunk.len()).ok_or_else(|| {
                cdk::Error::Custom(format!(
                    "AlephBFT session {session_id} backup byte count overflowed"
                ))
            })?;
            if total_bytes > MAX_ALEPH_BFT_SESSION_BACKUP_BYTES {
                return Err(cdk::Error::Custom(format!(
                    "AlephBFT session {session_id} backup exceeds the {MAX_ALEPH_BFT_SESSION_BACKUP_BYTES} byte limit"
                )));
            }
            chunks.push(chunk);
        }
        if page_len < limit {
            break;
        }
    }
    if chunks.len() != expected_chunks || total_bytes as u64 != metadata.total_bytes {
        return Err(cdk::Error::Custom(format!(
            "AlephBFT session {session_id} backup changed while it was loaded"
        )));
    }
    Ok((chunks, total_bytes))
}

#[derive(Default)]
struct CdkAlephBftDbBackupWriterState {
    pending: Vec<u8>,
    flush: Option<BoxFuture<'static, io::Result<()>>>,
    backpressure_wait: Option<BoxFuture<'static, ()>>,
    replayed_bytes: Vec<u8>,
    replayed_position: usize,
    replay_match_active: bool,
    persisted_bytes: usize,
    persisted_chunks: usize,
    flush_bytes: usize,
    last_error: Option<String>,
}

/// Append-only AlephBFT backup writer that commits flushed bytes to mint DB.
#[derive(Clone)]
pub struct CdkAlephBftDbBackupWriter {
    db: DynMintDatabase,
    session_id: u64,
    state: Arc<Mutex<CdkAlephBftDbBackupWriterState>>,
    backpressure: Option<Arc<CdkAlephBftFinalizedBackpressure>>,
}

impl fmt::Debug for CdkAlephBftDbBackupWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CdkAlephBftDbBackupWriter")
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl CdkAlephBftDbBackupWriter {
    /// Attach async finalized-unit backpressure to this backup writer.
    pub fn with_backpressure(
        mut self,
        backpressure: Arc<CdkAlephBftFinalizedBackpressure>,
    ) -> Self {
        self.backpressure = Some(backpressure);
        self
    }

    /// Number of backup chunks persisted so far, including the replayed
    /// prefix the writer was initialized with.
    pub fn persisted_chunks(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.persisted_chunks)
            .unwrap_or_default()
    }

    /// Return the first fatal backup persistence or cap error observed by this
    /// writer, if any.
    pub fn last_error(&self) -> Option<String> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.last_error.clone())
    }
}

const MAX_ALEPH_BFT_PENDING_BACKUP_BUFFER_BYTES: usize = 256 * 1024;

impl AsyncWrite for CdkAlephBftDbBackupWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let mut state = match this.state.lock() {
            Ok(state) => state,
            Err(_) => {
                return Poll::Ready(Err(io::Error::other(
                    "AlephBFT database backup writer state is poisoned",
                )));
            }
        };

        if let Some(flush) = state.flush.as_mut() {
            match flush.as_mut().poll(cx) {
                Poll::Ready(Ok(())) => {
                    state.flush = None;
                    state.persisted_bytes = state.persisted_bytes.saturating_add(state.flush_bytes);
                    state.persisted_chunks = state.persisted_chunks.saturating_add(1);
                    state.flush_bytes = 0;
                }
                Poll::Ready(Err(err)) => {
                    state.flush = None;
                    state.flush_bytes = 0;
                    if state.last_error.is_none() {
                        state.last_error = Some(err.to_string());
                    }
                    return Poll::Ready(Err(err));
                }
                Poll::Pending => {
                    if state.pending.len().saturating_add(buf.len())
                        > MAX_ALEPH_BFT_PENDING_BACKUP_BUFFER_BYTES
                    {
                        return Poll::Pending;
                    }
                }
            }
        }

        state.pending.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let mut state = match this.state.lock() {
            Ok(state) => state,
            Err(_) => {
                return Poll::Ready(Err(io::Error::other(
                    "AlephBFT database backup writer state is poisoned",
                )));
            }
        };

        if let Some(backpressure) = &this.backpressure {
            if backpressure.is_full() {
                let wait = state.backpressure_wait.get_or_insert_with(|| {
                    let bp = Arc::clone(backpressure);
                    Box::pin(async move { bp.wait_for_capacity().await })
                });
                match wait.as_mut().poll(cx) {
                    Poll::Ready(()) => {
                        state.backpressure_wait = None;
                    }
                    Poll::Pending => return Poll::Pending,
                }
            } else {
                state.backpressure_wait = None;
            }
        }

        poll_aleph_bft_db_backup_flush(&this.db, this.session_id, &mut state, cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

fn poll_aleph_bft_db_backup_flush(
    db: &DynMintDatabase,
    session_id: u64,
    state: &mut CdkAlephBftDbBackupWriterState,
    cx: &mut Context<'_>,
) -> Poll<io::Result<()>> {
    loop {
        if let Some(flush) = state.flush.as_mut() {
            match flush.as_mut().poll(cx) {
                Poll::Ready(Ok(())) => {
                    state.flush = None;
                    state.persisted_bytes = state.persisted_bytes.saturating_add(state.flush_bytes);
                    state.persisted_chunks = state.persisted_chunks.saturating_add(1);
                    state.flush_bytes = 0;
                }
                Poll::Ready(Err(err)) => {
                    state.flush = None;
                    state.flush_bytes = 0;
                    if state.last_error.is_none() {
                        state.last_error = Some(err.to_string());
                    }
                    return Poll::Ready(Err(err));
                }
                Poll::Pending => return Poll::Pending,
            }
        } else if state.pending.is_empty() {
            return Poll::Ready(Ok(()));
        } else {
            let mut bytes = std::mem::take(&mut state.pending);
            if state.replay_match_active {
                let replayed = &state.replayed_bytes[state.replayed_position..];
                let matching_prefix = bytes
                    .iter()
                    .zip(replayed)
                    .take_while(|(actual, expected)| actual == expected)
                    .count();
                if matching_prefix == bytes.len() {
                    state.replayed_position =
                        state.replayed_position.saturating_add(matching_prefix);
                    if state.replayed_position == state.replayed_bytes.len() {
                        state.replay_match_active = false;
                    }
                    continue;
                }
                if matching_prefix == replayed.len() {
                    bytes = bytes.split_off(matching_prefix);
                    state.replayed_position = state.replayed_bytes.len();
                }
                state.replay_match_active = false;
            }

            let persisted_bytes = match state.persisted_bytes.checked_add(bytes.len()) {
                Some(persisted_bytes) if persisted_bytes <= MAX_ALEPH_BFT_SESSION_BACKUP_BYTES => {
                    persisted_bytes
                }
                _ => {
                    let err = io::Error::other(format!(
                        "AlephBFT session {session_id} backup exceeds the {MAX_ALEPH_BFT_SESSION_BACKUP_BYTES} byte limit"
                    ));
                    if state.last_error.is_none() {
                        state.last_error = Some(err.to_string());
                    }
                    return Poll::Ready(Err(err));
                }
            };
            if state.persisted_chunks >= MAX_ALEPH_BFT_SESSION_BACKUP_CHUNKS {
                let err = io::Error::other(format!(
                    "AlephBFT session {session_id} backup exceeds the {MAX_ALEPH_BFT_SESSION_BACKUP_CHUNKS} chunk limit"
                ));
                if state.last_error.is_none() {
                    state.last_error = Some(err.to_string());
                }
                return Poll::Ready(Err(err));
            }

            let db = Arc::clone(db);
            state.flush_bytes = persisted_bytes.saturating_sub(state.persisted_bytes);
            state.flush = Some(Box::pin(async move {
                persist_aleph_bft_backup_bytes(db, session_id, bytes).await
            }));
        }
    }
}

async fn persist_aleph_bft_backup_bytes(
    db: DynMintDatabase,
    session_id: u64,
    bytes: Vec<u8>,
) -> io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }

    let label = format!("AlephBFT backup persistence for session {session_id}");
    match crate::retry_transient_storage(
        &label,
        is_retryable_federation_database_error,
        || try_persist_aleph_bft_backup_bytes(Arc::clone(&db), session_id, &bytes),
    )
    .await
    {
        Ok(()) => Ok(()),
        Err(crate::TransientRetryFailure::Exhausted {
            error,
            attempts,
            elapsed,
        }) => Err(io::Error::other(format!(
            "federation AlephBFT backup persistence retry budget exhausted after {} attempts over {:.1}s: {}",
            attempts,
            elapsed.as_secs_f64(),
            error
        ))),
        Err(crate::TransientRetryFailure::Permanent(err)) => Err(database_io_error(err)),
    }
}

async fn try_persist_aleph_bft_backup_bytes(
    db: DynMintDatabase,
    session_id: u64,
    bytes: &[u8],
) -> Result<(), cdk_common::database::Error> {
    let mut tx = db.begin_transaction().await?;
    tx.append_federation_aleph_bft_backup_bytes(session_id, bytes)
        .await?;
    tx.commit().await
}

fn database_io_error(err: cdk_common::database::Error) -> io::Error {
    io::Error::other(format!("AlephBFT backup database error: {err}"))
}

/// Concrete local IO bundle passed into an upstream AlephBFT session.
pub type CdkAlephBftLocalIo = LocalIO<
    CdkAlephBftDataProvider,
    CdkAlephBftFinalizationHandler,
    CdkAlephBftDbBackupWriter,
    CdkAlephBftBackupReader,
>;

/// Local AlephBFT session IO plus the receiver used by CDK's apply loop.
pub struct CdkAlephBftSessionIo {
    local_io: CdkAlephBftLocalIo,
    finalized_units: CdkAlephBftFinalizedUnitsReceiver,
    replay_readiness: Arc<CdkAlephBftReplayReadiness>,
    backup_writer: CdkAlephBftDbBackupWriter,
    backup_chunks_at_start: usize,
    cut_round_reached: Arc<AtomicBool>,
}

impl fmt::Debug for CdkAlephBftSessionIo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CdkAlephBftSessionIo")
            .finish_non_exhaustive()
    }
}

impl CdkAlephBftSessionIo {
    /// Build local IO for a live session from the consensus runtime and mint DB backup.
    pub async fn from_db(
        consensus: Arc<tokio::sync::Mutex<FederationConsensusRuntime>>,
        db: DynMintDatabase,
        session_id: u64,
        replay_target_next_unit_index_by_member: BTreeMap<MemberId, u64>,
        activity_hint: CdkAlephBftActivityHint,
        keychain: CdkAlephBftKeychain,
        channel_capacity: usize,
    ) -> Result<Self, cdk::Error> {
        Self::from_db_with_cut_round(
            consensus,
            db,
            session_id,
            replay_target_next_unit_index_by_member,
            activity_hint,
            keychain,
            channel_capacity,
            u16::MAX,
        )
        .await
    }

    /// Build local IO for a live session with an agreed consensus cut round.
    #[allow(clippy::too_many_arguments)]
    pub async fn from_db_with_cut_round(
        consensus: Arc<tokio::sync::Mutex<FederationConsensusRuntime>>,
        db: DynMintDatabase,
        session_id: u64,
        replay_target_next_unit_index_by_member: BTreeMap<MemberId, u64>,
        activity_hint: CdkAlephBftActivityHint,
        keychain: CdkAlephBftKeychain,
        channel_capacity: usize,
        cut_round: u16,
    ) -> Result<Self, cdk::Error> {
        let local_applied_next_unit_index_by_member = consensus
            .lock()
            .await
            .aleph_bft_recovery_cursor()?
            .next_unit_index_by_member;
        let mut replay_frontier = local_applied_next_unit_index_by_member.clone();
        for (member_id, target_next_unit_index) in replay_target_next_unit_index_by_member {
            replay_frontier
                .entry(member_id)
                .and_modify(|current| *current = (*current).max(target_next_unit_index))
                .or_insert(target_next_unit_index);
        }
        let replay_readiness = Arc::new(CdkAlephBftReplayReadiness::new(replay_frontier));
        let backup = CdkAlephBftDbBackup::new(db, session_id);
        let (unit_loader, unit_saver, backup_chunks, backup_bytes) = backup.try_replay_io().await?;
        let backpressure = Arc::new(CdkAlephBftFinalizedBackpressure::new(channel_capacity));
        let unit_saver = unit_saver.with_backpressure(Arc::clone(&backpressure));
        #[cfg(feature = "prometheus")]
        {
            let member = keychain.private_config.member_id.to_string();
            cdk_prometheus::METRICS.record_federation_checkpoint_work(
                &member,
                cdk_prometheus::FederationCheckpointWork::BackupChunksLoaded,
                u64::try_from(backup_chunks).unwrap_or(u64::MAX),
            );
            cdk_prometheus::METRICS.record_federation_checkpoint_work(
                &member,
                cdk_prometheus::FederationCheckpointWork::BackupBytesLoaded,
                u64::try_from(backup_bytes).unwrap_or(u64::MAX),
            );
        }
        #[cfg(not(feature = "prometheus"))]
        let _ = (backup_chunks, backup_bytes);
        let cut_round_reached = Arc::new(AtomicBool::new(false));
        let stop_proposing = Arc::new(AtomicBool::new(false));
        let data_provider = CdkAlephBftDataProvider::with_activity_hint_and_stop(
            consensus,
            activity_hint.clone(),
            Arc::clone(&stop_proposing),
        );
        let (sender, receiver) = mpsc::unbounded_channel();
        let finalized_units = CdkAlephBftFinalizedUnitsReceiver {
            receiver,
            backpressure: Arc::clone(&backpressure),
        };
        let finalization_handler = CdkAlephBftFinalizationHandler::with_session_controls(
            sender,
            backpressure,
            activity_hint,
            keychain,
            session_id,
            Arc::clone(&replay_readiness),
            local_applied_next_unit_index_by_member,
            cut_round,
            Arc::clone(&cut_round_reached),
            stop_proposing,
        );
        let local_io = LocalIO::new_with_unit_finalization_handler(
            data_provider,
            finalization_handler,
            unit_saver.clone(),
            unit_loader,
        );

        Ok(Self {
            local_io,
            finalized_units,
            replay_readiness,
            backup_writer: unit_saver,
            backup_chunks_at_start: backup_chunks,
            cut_round_reached,
        })
    }

    /// Return the shared checkpoint replay-readiness tracker for this session.
    pub fn replay_readiness(&self) -> Arc<CdkAlephBftReplayReadiness> {
        Arc::clone(&self.replay_readiness)
    }

    /// Return the shared atomic flag indicating whether the agreed session cut
    /// round has been reached.
    pub fn cut_round_reached(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cut_round_reached)
    }

    /// Split the upstream session IO from the receiver consumed by the CDK
    /// apply loop, plus the backup-progress evidence used to distinguish a
    /// session that ran from one that exited on an unusable stored backup.
    pub fn into_parts(
        self,
    ) -> (
        CdkAlephBftLocalIo,
        CdkAlephBftFinalizedUnitsReceiver,
        CdkAlephBftDbBackupWriter,
        usize,
    ) {
        (
            self.local_io,
            self.finalized_units,
            self.backup_writer,
            self.backup_chunks_at_start,
        )
    }
}

/// Tokio-backed task spawner for upstream AlephBFT.
#[derive(Debug, Clone, Default)]
pub struct CdkAlephBftTokioSpawnHandle {
    inner: Arc<CdkAlephBftTokioSpawnState>,
}

#[derive(Debug, Default)]
struct CdkAlephBftTokioSpawnState {
    spawned_tasks: Mutex<Vec<AbortHandle>>,
    active_tasks: AtomicUsize,
    tasks_finished: Notify,
    essential_task_panicked: AtomicBool,
}

struct CdkAlephBftSpawnedTaskGuard {
    inner: Arc<CdkAlephBftTokioSpawnState>,
}

impl Drop for CdkAlephBftSpawnedTaskGuard {
    fn drop(&mut self) {
        self.inner.active_tasks.fetch_sub(1, Ordering::SeqCst);
        self.inner.tasks_finished.notify_waiters();
    }
}

impl CdkAlephBftTokioSpawnHandle {
    /// Returns whether any essential AlephBFT subtask terminated via panic.
    pub fn essential_task_panicked(&self) -> bool {
        self.inner.essential_task_panicked.load(Ordering::Acquire)
    }

    /// Abort every child task spawned through this handle.
    pub fn abort_all(&self) {
        let Ok(mut tasks) = self.inner.spawned_tasks.lock() else {
            return;
        };
        for task in tasks.drain(..) {
            task.abort();
        }
    }

    pub async fn abort_all_and_wait(&self) {
        self.abort_all();
        loop {
            let finished = self.inner.tasks_finished.notified();
            if self.inner.active_tasks.load(Ordering::SeqCst) == 0 {
                return;
            }
            finished.await;
        }
    }

    #[cfg(test)]
    fn active_task_count(&self) -> usize {
        self.inner.active_tasks.load(Ordering::SeqCst)
    }

    fn task_guard(&self) -> CdkAlephBftSpawnedTaskGuard {
        self.inner.active_tasks.fetch_add(1, Ordering::SeqCst);
        CdkAlephBftSpawnedTaskGuard {
            inner: Arc::clone(&self.inner),
        }
    }

    fn track(&self, abort_handle: AbortHandle) {
        match self.inner.spawned_tasks.lock() {
            Ok(mut tasks) => tasks.push(abort_handle),
            Err(_) => abort_handle.abort(),
        }
    }
}

impl SpawnHandle for CdkAlephBftTokioSpawnHandle {
    fn spawn(&self, name: &'static str, task: impl Future<Output = ()> + Send + 'static) {
        let task_guard = self.task_guard();
        let handle = tokio::spawn(async move {
            let _task_guard = task_guard;
            tracing::trace!(task = name, "AlephBFT task started");
            task.await;
        });
        self.track(handle.abort_handle());
    }

    fn spawn_essential(
        &self,
        name: &'static str,
        task: impl Future<Output = ()> + Send + 'static,
    ) -> TaskHandle {
        let task_guard = self.task_guard();
        let handle = tokio::spawn(async move {
            let _task_guard = task_guard;
            tracing::trace!(task = name, "AlephBFT essential task started");
            task.await;
        });
        self.track(handle.abort_handle());
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            match handle.await {
                Ok(()) => Ok(()),
                Err(err) => {
                    if err.is_panic() {
                        inner.essential_task_panicked.store(true, Ordering::Release);
                    }
                    tracing::error!("AlephBFT essential task failed: {}", err);
                    Err(())
                }
            }
        }) as Pin<Box<dyn Future<Output = Result<(), ()>> + Send>>
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::str::FromStr;

    use aleph_bft::{
        DataProvider, Index, Keychain, MultiKeychain, Network, OrderedUnit, PartialMultisignature,
        Recipient, SpawnHandle, UnitFinalizationHandler,
    };
    use cdk::federation::{
        FederationAlephBftUnitPayload, FederationConfig, FederationConsensusItem,
        FederationConsensusModuleFact, FederationConsensusRuntime, FederationId,
        FederationMintQuoteOperation, FederationOperation, FederationOperationEnvelope,
        MemberConfigPrivate, MemberConfigPublic, MemberId, ThresholdParams,
    };
    use cdk::mint_url::MintUrl;
    use cdk::nuts::{CurrencyUnit, MintQuoteBolt11Request, MintQuoteBolt11Response, SecretKey};
    use cdk::{Amount, MintQuoteRequest, MintQuoteResponse};
    use cdk_common::database::DynMintDatabase;
    use futures::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use parity_scale_codec::{Decode, Encode};
    use serde_json::json;

    use super::*;

    #[cfg(feature = "prometheus")]
    fn performance_work_value(work: &str) -> f64 {
        let scrape = cdk_prometheus::prometheus::TextEncoder::new()
            .encode_to_string(&cdk_prometheus::METRICS.registry().gather())
            .expect("encode prometheus metrics");
        let label = format!("work=\"{work}\"");
        scrape
            .lines()
            .find_map(|line| {
                if !line.starts_with("cdk_federation_performance_work_total")
                    || !line.contains(&label)
                {
                    return None;
                }
                line.rsplit_once(' ')
                    .and_then(|(_, value)| value.parse::<f64>().ok())
            })
            .unwrap_or(0.0)
    }

    fn federation_id(byte: u8) -> FederationId {
        FederationId::from_bytes([byte; 32])
    }

    fn member_id(id: u16) -> MemberId {
        MemberId::new(id).expect("member id")
    }

    fn identity_secret(id: u16) -> SecretKey {
        let mut bytes = [0u8; 32];
        bytes[31] = u8::try_from(id).expect("test member id fits in u8");
        SecretKey::from_slice(&bytes).expect("identity secret")
    }

    fn public_member(id: u16, identity_secret: &SecretKey) -> MemberConfigPublic {
        MemberConfigPublic {
            member_id: member_id(id),
            public_mint_url: MintUrl::from_str(&format!("https://mint{id}.example.test"))
                .expect("mint url"),
            federation_api_url: MintUrl::from_str(&format!("https://fed{id}.example.test"))
                .expect("federation url"),
            identity_public_key: identity_secret.public_key(),
        }
    }

    fn private_member(id: u16, identity_secret: SecretKey) -> MemberConfigPrivate {
        MemberConfigPrivate {
            federation_id: None,
            member_id: member_id(id),
            identity_secret_key: identity_secret,
            keyset_secret_shares: BTreeMap::new(),
            setup_transcript_hash: None,
        }
    }

    fn keychain_fixture() -> (FederationConfig, Vec<MemberConfigPrivate>) {
        let mut members = BTreeMap::new();
        let mut private_members = Vec::new();
        for id in 1..=4 {
            let secret = identity_secret(id);
            members.insert(member_id(id), public_member(id, &secret));
            private_members.push(private_member(id, secret));
        }
        let threshold_params = ThresholdParams::with_bft_consensus(4, 3).expect("threshold params");
        let public_config = FederationConfig::new(
            cdk_common::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
            threshold_params,
            members,
            Vec::new(),
        )
        .expect("public config");

        (public_config, private_members)
    }

    fn module_fact_payload(index: u64) -> FederationAlephBftUnitPayload {
        FederationAlephBftUnitPayload::new(
            federation_id(7),
            member_id(1),
            0,
            index,
            vec![FederationConsensusItem::ModuleFact(
                FederationConsensusModuleFact::new(
                    "test",
                    "adapter-test",
                    json!({ "index": index }),
                ),
            )],
        )
        .expect("unit payload")
    }

    fn ordered_unit(
        data: Option<CdkAlephBftData>,
        round: u16,
    ) -> OrderedUnit<CdkAlephBftData, CdkAlephBftHasher> {
        ordered_unit_for_creator(data, NodeIndex(0), round)
    }

    fn ordered_unit_for_creator(
        data: Option<CdkAlephBftData>,
        creator: NodeIndex,
        round: u16,
    ) -> OrderedUnit<CdkAlephBftData, CdkAlephBftHasher> {
        OrderedUnit {
            data,
            parents: Vec::new(),
            hash: [u8::try_from(round).expect("round fits in hash byte"); 32],
            creator,
            round,
        }
    }

    #[tokio::test]
    async fn aleph_bft_replay_readiness_waits_for_every_checkpoint_member_floor() {
        let readiness = CdkAlephBftReplayReadiness::new(BTreeMap::from([
            (member_id(1), 3),
            (member_id(2), 0),
            (member_id(3), 5),
        ]));

        assert!(!readiness.is_ready());
        assert!(
            tokio::time::timeout(Duration::from_millis(10), readiness.wait_until_ready())
                .await
                .is_err()
        );
        readiness.record_finalized_round(member_id(1), 1);
        assert!(!readiness.is_ready());
        readiness.record_finalized_round(member_id(1), 2);
        assert!(!readiness.is_ready());
        readiness.record_finalized_round(member_id(3), 3);
        assert!(!readiness.is_ready());
        readiness.record_finalized_round(member_id(3), 4);
        assert!(readiness.is_ready());
        tokio::time::timeout(Duration::from_secs(1), readiness.wait_until_ready())
            .await
            .expect("ready replay waiter");
    }

    fn mint_quote_envelope(quote: &str) -> FederationOperationEnvelope {
        FederationOperationEnvelope::new(
            federation_id(8),
            FederationOperation::MintQuote(FederationMintQuoteOperation {
                quote: quote.to_string(),
                request_lookup_id: cdk::cdk_payment::PaymentIdentifier::CustomId(quote.to_string()),
                request: MintQuoteRequest::Bolt11(MintQuoteBolt11Request {
                    amount: Amount::from(1),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }),
                response: MintQuoteResponse::Bolt11(MintQuoteBolt11Response {
                    quote: quote.to_string(),
                    request: format!("invoice-{quote}"),
                    amount: Some(Amount::from(1)),
                    unit: Some(CurrencyUnit::Sat),
                    method: cdk::nuts::PaymentMethod::Known(cdk::nuts::nut00::KnownMethod::Bolt11),
                    amount_paid: Amount::ZERO,
                    amount_issued: Amount::ZERO,
                    updated_at: 0,
                    state: cdk::nuts::MintQuoteState::Unpaid,
                    expiry: None,
                    pubkey: None,
                }),
            }),
        )
    }

    #[test]
    fn cdk_aleph_bft_keychain_signs_and_verifies_roster_members() {
        let (public_config, private_members) = keychain_fixture();
        let first = CdkAlephBftKeychain::try_new(&public_config, private_members[0].clone())
            .expect("keychain");
        let second = CdkAlephBftKeychain::try_new(&public_config, private_members[1].clone())
            .expect("keychain");
        let message = b"cdk aleph bft keychain message";

        let signature = first.sign(message);

        assert_eq!(first.index(), NodeIndex(0));
        assert_eq!(first.member_for_node(NodeIndex(0)), Some(member_id(1)));
        assert_eq!(first.member_for_node(NodeIndex(3)), Some(member_id(4)));
        assert_eq!(first.member_for_node(NodeIndex(4)), None);
        assert!(first.verify(message, &signature, NodeIndex(0)));
        assert!(!first.verify(b"tampered", &signature, NodeIndex(0)));
        assert!(!first.verify(message, &signature, NodeIndex(99)));
        assert!(!second.verify(message, &signature, second.index()));
    }

    #[test]
    fn cdk_aleph_bft_keychain_requires_bft_multisignature_quorum() {
        let (public_config, private_members) = keychain_fixture();
        let keychains = private_members
            .into_iter()
            .map(|private_config| {
                CdkAlephBftKeychain::try_new(&public_config, private_config).expect("keychain")
            })
            .collect::<Vec<_>>();
        let message = b"cdk aleph bft multisignature message";
        let first = keychains[0].sign(message);
        let second = keychains[1].sign(message);
        let third = keychains[2].sign(message);

        let partial = keychains[0].bootstrap_multi(&first, keychains[0].index());
        assert!(!keychains[0].is_complete(message, &partial));
        let partial = partial.add_signature(&second, keychains[1].index());
        assert!(!keychains[0].is_complete(message, &partial));
        let partial = partial.add_signature(&third, keychains[2].index());
        assert!(keychains[0].is_complete(message, &partial));

        let bad_third = keychains[2].sign(b"different message");
        let bad_partial = keychains[0]
            .bootstrap_multi(&first, keychains[0].index())
            .add_signature(&second, keychains[1].index())
            .add_signature(&bad_third, keychains[2].index());
        assert!(!keychains[0].is_complete(message, &bad_partial));
    }

    #[test]
    fn cdk_aleph_bft_keychain_rejects_non_bft_consensus_threshold() {
        let mut members = BTreeMap::new();
        let mut private_members = Vec::new();
        for id in 1..=5 {
            let secret = identity_secret(id);
            members.insert(member_id(id), public_member(id, &secret));
            private_members.push(private_member(id, secret));
        }
        let public_config = FederationConfig::new(
            cdk_common::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
            ThresholdParams::new(5, 3, 3).expect("threshold params"),
            members,
            Vec::new(),
        )
        .expect("public config");

        let err = CdkAlephBftKeychain::try_new(&public_config, private_members[0].clone())
            .expect_err("non-BFT threshold must fail");

        assert!(matches!(
            err,
            cdk::Error::Federation(FederationError::AlephBft(
                FederationAlephBftError::InvalidConsensusThreshold {
                    expected: 4,
                    found: 3,
                }
            ))
        ));
    }

    #[test]
    fn cdk_aleph_bft_hasher_uses_stable_sha256() {
        assert_eq!(
            CdkAlephBftHasher::hash(b"cdk aleph bft"),
            [
                0x11, 0xc9, 0xad, 0xb6, 0xa5, 0x45, 0x23, 0x9e, 0x59, 0x15, 0xc1, 0x6a, 0xdd, 0x83,
                0x74, 0x8a, 0x09, 0x51, 0x86, 0x82, 0x5c, 0xc5, 0x35, 0xc2, 0xdb, 0x50, 0xa6, 0xfe,
                0x5f, 0xe6, 0x53, 0xcf,
            ]
        );
    }

    #[test]
    fn cdk_aleph_bft_network_data_alias_is_network_compatible() {
        fn assert_network<N>(_: &N)
        where
            N: Network<CdkAlephBftNetworkData>,
        {
        }

        let (network, _handle) = CdkAlephBftNetwork::<CdkAlephBftNetworkData>::new_pair();

        assert_network(&network);
    }

    #[tokio::test]
    async fn cdk_aleph_bft_network_preserves_outbound_recipient() {
        let (network, mut handle) = CdkAlephBftNetwork::<String>::new_pair();

        network.send("network-message".to_string(), Recipient::Node(NodeIndex(2)));
        let outbound = handle.next_outgoing().await.expect("outbound message");

        assert_eq!(outbound.data, "network-message");
        assert_eq!(outbound.recipient, Recipient::Node(NodeIndex(2)));
    }

    #[tokio::test]
    async fn cdk_aleph_bft_network_delivers_inbound_messages() {
        let (mut network, handle) = CdkAlephBftNetwork::<String>::new_pair();

        handle
            .queue_incoming("inbound-message".to_string())
            .expect("queue inbound message");

        assert_eq!(
            network.next_event().await.as_deref(),
            Some("inbound-message")
        );
    }

    #[tokio::test]
    async fn cdk_aleph_bft_network_returns_none_when_inbound_bridge_closes() {
        let (mut network, handle) = CdkAlephBftNetwork::<String>::new_pair();
        drop(handle);

        assert!(network.next_event().await.is_none());
    }

    #[test]
    fn cdk_aleph_bft_data_scale_round_trips_canonical_payload() {
        let payload = module_fact_payload(0);
        let data = CdkAlephBftData::try_from_payload(payload.clone()).expect("data");

        let encoded = data.encode();
        let decoded = CdkAlephBftData::decode(&mut encoded.as_slice()).expect("decode");

        assert_eq!(decoded, data);
        assert_eq!(
            decoded.canonical_bytes(),
            payload.canonical_bytes().expect("canonical")
        );
        assert_eq!(decoded.payload().body_hash, payload.body_hash);
    }

    #[test]
    fn cdk_aleph_bft_data_rejects_non_canonical_scale_bytes() {
        let payload = module_fact_payload(1);
        let mut value = serde_json::to_value(&payload).expect("json value");
        value["items"][0]["data"]["payload"] = json!({ "index": 1 });
        let non_canonical = serde_json::to_vec_pretty(&value).expect("pretty json");
        payload
            .ensure_supported_version()
            .expect("payload still valid");

        let encoded = non_canonical.encode();
        let result = CdkAlephBftData::decode(&mut encoded.as_slice());

        assert!(result.is_err(), "non-canonical bytes must fail");
    }

    #[tokio::test]
    async fn cdk_aleph_bft_data_provider_pulls_from_consensus_runtime_queue() {
        let runtime = FederationConsensusRuntime::new(federation_id(8), member_id(1), 0);
        let consensus = Arc::new(tokio::sync::Mutex::new(runtime));
        let activity_hint = CdkAlephBftActivityHint::default();
        {
            let mut runtime = consensus.lock().await;
            let admission = runtime
                .submit_aleph_bft_envelope(mint_quote_envelope("quote-1"))
                .expect("submit");
            assert_eq!(
                admission,
                cdk::federation::FederationConsensusItemAdmission::Accepted
            );
        }

        let mut provider =
            CdkAlephBftDataProvider::with_activity_hint(consensus.clone(), activity_hint.clone());
        let data = provider.get_data().await.expect("queued data");

        assert_eq!(data.payload().federation_id, federation_id(8));
        assert_eq!(data.payload().submitting_member, member_id(1));
        assert_eq!(data.payload().unit_index, 0);
        assert!(activity_hint.is_active());
        assert!(provider.get_data().await.is_none());
        assert_eq!(consensus.lock().await.queued_len(), 0);
    }

    #[tokio::test]
    async fn cdk_aleph_bft_data_provider_wakes_for_local_submission() {
        let runtime = FederationConsensusRuntime::new(federation_id(8), member_id(1), 0);
        let consensus = Arc::new(tokio::sync::Mutex::new(runtime));
        let activity_hint = CdkAlephBftActivityHint::default();
        let mut provider =
            CdkAlephBftDataProvider::with_activity_hint(consensus.clone(), activity_hint.clone());
        let next_data = provider.get_data();
        tokio::pin!(next_data);
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut next_data)
                .await
                .is_err(),
            "empty provider should wait for local work"
        );

        {
            let mut runtime = consensus.lock().await;
            runtime
                .submit_aleph_bft_envelope(mint_quote_envelope("quote-wakeup"))
                .expect("submit local operation");
        }
        activity_hint.mark_local_pending();

        let data = tokio::time::timeout(Duration::from_millis(100), &mut next_data)
            .await
            .expect("local activity should wake data provider")
            .expect("queued data");
        assert_eq!(data.payload().operation_ids.len(), 1);
    }

    #[tokio::test]
    async fn cdk_aleph_bft_data_provider_yields_empty_data_for_peer_activity() {
        let runtime = FederationConsensusRuntime::new(federation_id(8), member_id(1), 0);
        let consensus = Arc::new(tokio::sync::Mutex::new(runtime));
        let activity_hint = CdkAlephBftActivityHint::default();
        let mut provider =
            CdkAlephBftDataProvider::with_activity_hint(consensus, activity_hint.clone());
        let next_data = provider.get_data();
        tokio::pin!(next_data);
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut next_data)
                .await
                .is_err(),
            "empty provider should wait while the federation is idle"
        );

        activity_hint.mark_network_activity([[9; 32]]);

        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut next_data)
                .await
                .expect("peer activity should release the data provider")
                .is_none(),
            "peer activity should let AlephBFT create one empty-data unit"
        );
    }

    #[tokio::test]
    async fn cdk_aleph_bft_data_provider_clears_activity_after_pending_finalization_drains() {
        let runtime = FederationConsensusRuntime::new(federation_id(8), member_id(1), 0);
        let consensus = Arc::new(tokio::sync::Mutex::new(runtime));
        {
            let mut runtime = consensus.lock().await;
            runtime
                .submit_aleph_bft_envelope(mint_quote_envelope("quote-activity"))
                .expect("submit");
        }

        let activity_hint = CdkAlephBftActivityHint::default();
        let mut provider =
            CdkAlephBftDataProvider::with_activity_hint(consensus.clone(), activity_hint.clone());
        let data = provider.get_data().await.expect("queued data");
        assert!(activity_hint.is_active());
        {
            let mut runtime = consensus.lock().await;
            runtime
                .finalize_aleph_bft_unit(data.payload().clone())
                .expect("finalize unit");
        }

        let next_data = provider.get_data();
        tokio::pin!(next_data);
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut next_data)
                .await
                .is_err(),
            "idle data provider should wait instead of creating empty units"
        );
        assert!(!activity_hint.is_active());

        activity_hint.mark_network_activity([[7u8; 32]]);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut next_data)
                .await
                .expect("network activity should wake data provider")
                .is_none()
        );
    }

    #[tokio::test]
    async fn cdk_aleph_bft_finalization_handler_forwards_payloads() {
        let (public_config, private_members) = keychain_fixture();
        let keychain = CdkAlephBftKeychain::try_new(&public_config, private_members[0].clone())
            .expect("keychain");
        let payload = module_fact_payload(2);
        let data = CdkAlephBftData::try_from_payload(payload.clone()).expect("data");
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let activity_hint = CdkAlephBftActivityHint::default();
        activity_hint.mark_network_activity([payload.body_hash.to_bytes()]);
        let mut handler = CdkAlephBftFinalizationHandler::with_activity_hint(
            sender,
            activity_hint.clone(),
            keychain,
            9,
        );
        assert!(activity_hint.is_active());

        handler.batch_finalized(vec![ordered_unit_for_creator(Some(data), NodeIndex(1), 7)]);
        let finalized_unit = receiver.recv().await.expect("finalized payload");
        assert_eq!(finalized_unit.creator(), member_id(2));
        assert_eq!(finalized_unit.round(), 7);
        let finalized = finalized_unit
            .into_authenticated_payload()
            .expect("authenticated payload");

        assert_eq!(finalized.body_hash, payload.body_hash);
        assert_eq!(finalized.federation_id, public_config.federation_id);
        assert_eq!(finalized.submitting_member, member_id(2));
        assert_eq!(finalized.session, 9);
        assert_eq!(finalized.unit_index, 7);
        assert!(activity_hint.is_active());
        tokio::time::sleep(CDK_ALEPH_BFT_FINALIZATION_ACTIVITY_GRACE + Duration::from_millis(25))
            .await;
        assert!(!activity_hint.is_active());
    }

    #[test]
    fn cdk_aleph_bft_finalization_handler_counts_empty_units_for_replay_readiness() {
        let (public_config, private_members) = keychain_fixture();
        let keychain = CdkAlephBftKeychain::try_new(&public_config, private_members[0].clone())
            .expect("keychain");
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let replay_readiness = Arc::new(CdkAlephBftReplayReadiness::new(BTreeMap::from([(
            member_id(2),
            8,
        )])));
        let mut handler = CdkAlephBftFinalizationHandler::with_session_controls(
            sender,
            Arc::new(CdkAlephBftFinalizedBackpressure::new(
                crate::federation_aleph_bft_channel_capacity(),
            )),
            CdkAlephBftActivityHint::default(),
            keychain,
            9,
            Arc::clone(&replay_readiness),
            BTreeMap::new(),
            u16::MAX,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );

        handler.batch_finalized(vec![ordered_unit_for_creator(None, NodeIndex(1), 7)]);

        assert!(replay_readiness.is_ready());
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn cdk_aleph_bft_finalization_shortens_operation_activity_tail() {
        let (public_config, private_members) = keychain_fixture();
        let keychain = CdkAlephBftKeychain::try_new(&public_config, private_members[0].clone())
            .expect("keychain");
        let envelope = mint_quote_envelope("quote-peer-activity");
        let operation_id = envelope.operation_id().expect("operation id");
        let payload = FederationAlephBftUnitPayload::new(
            federation_id(8),
            member_id(1),
            0,
            0,
            vec![FederationConsensusItem::operation(envelope)],
        )
        .expect("operation payload");
        let data = CdkAlephBftData::try_from_payload(payload).expect("data");
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let activity_hint = CdkAlephBftActivityHint::default();
        activity_hint.mark_network_activity([operation_id.to_bytes()]);
        let mut handler = CdkAlephBftFinalizationHandler::with_activity_hint(
            sender,
            activity_hint.clone(),
            keychain,
            0,
        );

        handler.batch_finalized(vec![ordered_unit(Some(data), 0)]);
        receiver.recv().await.expect("finalized payload");
        tokio::time::sleep(CDK_ALEPH_BFT_FINALIZATION_ACTIVITY_GRACE + Duration::from_millis(25))
            .await;

        assert!(!activity_hint.is_active());
    }

    #[tokio::test]
    async fn cdk_aleph_bft_finalization_handler_forwards_batch_payloads() {
        #[cfg(feature = "prometheus")]
        let with_data_before = performance_work_value("aleph_bft_finalized_units_with_data");
        #[cfg(feature = "prometheus")]
        let without_data_before = performance_work_value("aleph_bft_finalized_units_without_data");
        let (public_config, private_members) = keychain_fixture();
        let keychain = CdkAlephBftKeychain::try_new(&public_config, private_members[0].clone())
            .expect("keychain");
        let first = module_fact_payload(3);
        let second = module_fact_payload(4);
        let first_data = CdkAlephBftData::try_from_payload(first.clone()).expect("first data");
        let second_data = CdkAlephBftData::try_from_payload(second.clone()).expect("second data");
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let mut handler = CdkAlephBftFinalizationHandler::new(sender, keychain, 11);

        handler.batch_finalized(vec![
            ordered_unit(None, 0),
            ordered_unit(Some(first_data), 1),
            ordered_unit(Some(second_data), 2),
        ]);

        let first_finalized = receiver
            .recv()
            .await
            .expect("first finalized payload")
            .into_authenticated_payload()
            .expect("authenticated first payload");
        let second_finalized = receiver
            .recv()
            .await
            .expect("second finalized payload")
            .into_authenticated_payload()
            .expect("authenticated second payload");

        assert_eq!(first_finalized.federation_id, public_config.federation_id);
        assert_eq!(first_finalized.session, 11);
        assert_eq!(first_finalized.unit_index, 1);
        assert_eq!(second_finalized.unit_index, 2);
        assert!(receiver.try_recv().is_err());
        #[cfg(feature = "prometheus")]
        {
            assert!(
                performance_work_value("aleph_bft_finalized_units_with_data")
                    >= with_data_before + 2.0
            );
            assert!(
                performance_work_value("aleph_bft_finalized_units_without_data")
                    >= without_data_before + 1.0
            );
        }
    }

    #[tokio::test]
    async fn malformed_finalized_payload_does_not_block_the_next_ordered_unit() {
        let (public_config, private_members) = keychain_fixture();
        let keychain = CdkAlephBftKeychain::try_new(&public_config, private_members[0].clone())
            .expect("keychain");
        let empty =
            FederationAlephBftUnitPayload::new(federation_id(99), member_id(4), 88, 77, Vec::new())
                .expect("empty payload");
        let valid = module_fact_payload(6);
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let mut handler = CdkAlephBftFinalizationHandler::new(sender, keychain, 12);

        handler.batch_finalized(vec![
            ordered_unit(
                Some(CdkAlephBftData::try_from_payload(empty).expect("empty data")),
                3,
            ),
            ordered_unit(
                Some(CdkAlephBftData::try_from_payload(valid).expect("valid data")),
                4,
            ),
        ]);

        let malformed = receiver.recv().await.expect("malformed finalized unit");
        assert!(matches!(
            malformed.into_authenticated_payload(),
            Err(FederationError::AlephBft(
                FederationAlephBftError::EmptyUnit
            ))
        ));
        let next = receiver
            .recv()
            .await
            .expect("next finalized unit")
            .into_authenticated_payload()
            .expect("authenticated next payload");
        assert_eq!(next.federation_id, public_config.federation_id);
        assert_eq!(next.submitting_member, member_id(1));
        assert_eq!(next.session, 12);
        assert_eq!(next.unit_index, 4);
    }

    #[tokio::test]
    async fn cdk_aleph_bft_finalization_handler_enforces_deterministic_cut_round_and_stops_proposing(
    ) {
        let (public_config, private_members) = keychain_fixture();
        let keychain = CdkAlephBftKeychain::try_new(&public_config, private_members[0].clone())
            .expect("keychain");
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let cut_round_reached = Arc::new(AtomicBool::new(false));
        let stop_proposing = Arc::new(AtomicBool::new(false));
        let mut handler = CdkAlephBftFinalizationHandler::with_session_controls(
            sender,
            Arc::new(CdkAlephBftFinalizedBackpressure::new(4)),
            CdkAlephBftActivityHint::default(),
            keychain,
            5,
            Arc::new(CdkAlephBftReplayReadiness::ready()),
            BTreeMap::new(),
            10,
            Arc::clone(&cut_round_reached),
            Arc::clone(&stop_proposing),
        );

        let before_cut = CdkAlephBftData::try_from_payload(module_fact_payload(1)).expect("data");
        let at_cut = CdkAlephBftData::try_from_payload(module_fact_payload(2)).expect("data");
        let after_cut = CdkAlephBftData::try_from_payload(module_fact_payload(3)).expect("data");

        handler.batch_finalized(vec![
            ordered_unit(Some(before_cut), 9),
            ordered_unit(Some(at_cut), 10),
        ]);
        assert!(cut_round_reached.load(Ordering::Acquire));
        assert!(stop_proposing.load(Ordering::Acquire));

        // Any batch whose elected head is past cut_round must not forward payloads.
        handler.batch_finalized(vec![ordered_unit(Some(after_cut), 11)]);

        let u1 = receiver.recv().await.expect("unit 9");
        let u2 = receiver.recv().await.expect("unit 10");
        assert_eq!(u1.round(), 9);
        assert_eq!(u2.round(), 10);
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn cdk_aleph_bft_finalization_handler_does_not_panic_past_backpressure_capacity() {
        let (public_config, private_members) = keychain_fixture();
        let keychain = CdkAlephBftKeychain::try_new(&public_config, private_members[0].clone())
            .expect("keychain");
        let (sender, raw_receiver) = mpsc::unbounded_channel();
        let backpressure = Arc::new(CdkAlephBftFinalizedBackpressure::new(2));
        let mut receiver = CdkAlephBftFinalizedUnitsReceiver {
            receiver: raw_receiver,
            backpressure: Arc::clone(&backpressure),
        };
        let mut handler = CdkAlephBftFinalizationHandler::with_session_controls(
            sender,
            Arc::clone(&backpressure),
            CdkAlephBftActivityHint::default(),
            keychain,
            6,
            Arc::new(CdkAlephBftReplayReadiness::ready()),
            BTreeMap::new(),
            u16::MAX,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );

        let batch = (0..5_u16)
            .map(|round| {
                let data = CdkAlephBftData::try_from_payload(module_fact_payload(u64::from(round)))
                    .expect("data");
                ordered_unit(Some(data), round)
            })
            .collect::<Vec<_>>();
        handler.batch_finalized(batch);
        assert!(backpressure.is_full());

        for expected_round in 0..5_u16 {
            let unit = receiver.recv().await.expect("unit");
            assert_eq!(unit.round(), expected_round);
        }
        assert!(!backpressure.is_full());
    }

    #[test]
    fn cdk_aleph_bft_backup_reader_writer_satisfy_run_session_io_bounds() {
        fn assert_io<R, W>(_: R, _: W)
        where
            R: AsyncRead + Send + Sync + 'static,
            W: AsyncWrite + Send + Sync + 'static,
        {
        }

        let backup = CdkAlephBftBackup::new();

        assert_io(backup.try_reader().expect("backup reader"), backup.writer());
    }

    #[tokio::test]
    async fn cdk_aleph_bft_backup_writer_appends_and_snapshots_bytes() {
        let backup = CdkAlephBftBackup::new();
        let mut writer = backup.writer();

        writer.write_all(b"first").await.expect("write first bytes");
        writer
            .write_all(b"-second")
            .await
            .expect("write second bytes");
        writer.flush().await.expect("flush backup writer");

        assert_eq!(
            backup.snapshot().expect("backup snapshot"),
            b"first-second".to_vec()
        );
    }

    #[tokio::test]
    async fn cdk_aleph_bft_backup_reader_reads_partial_snapshot_to_end() {
        let backup = CdkAlephBftBackup::from_bytes(b"abcdef".to_vec());
        let mut reader = backup.try_reader().expect("backup reader");
        let mut first = [0u8; 2];
        let mut rest = Vec::new();

        reader
            .read_exact(&mut first)
            .await
            .expect("read first bytes");
        reader.read_to_end(&mut rest).await.expect("read rest");

        assert_eq!(&first, b"ab");
        assert_eq!(rest, b"cdef".to_vec());
    }

    #[tokio::test]
    async fn cdk_aleph_bft_backup_reader_isolated_from_later_appends() {
        let backup = CdkAlephBftBackup::from_bytes(b"before".to_vec());
        let mut old_reader = backup.try_reader().expect("old reader");
        backup
            .writer()
            .write_all(b"-after")
            .await
            .expect("append bytes");
        let mut old_snapshot = Vec::new();
        let mut new_snapshot = Vec::new();

        old_reader
            .read_to_end(&mut old_snapshot)
            .await
            .expect("read old snapshot");
        backup
            .try_reader()
            .expect("new reader")
            .read_to_end(&mut new_snapshot)
            .await
            .expect("read new snapshot");

        assert_eq!(old_snapshot, b"before".to_vec());
        assert_eq!(new_snapshot, b"before-after".to_vec());
    }

    #[tokio::test]
    async fn cdk_aleph_bft_session_io_loads_db_backup_and_forwards_finalized_units() {
        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("mint db"));
        let mut tx = db.begin_transaction().await.expect("begin");
        tx.append_federation_aleph_bft_backup_bytes(103, b"persisted")
            .await
            .expect("append persisted backup");
        tx.commit().await.expect("commit persisted backup");
        let runtime = FederationConsensusRuntime::new(federation_id(8), member_id(1), 0);
        let consensus = Arc::new(tokio::sync::Mutex::new(runtime));
        let activity_hint = CdkAlephBftActivityHint::default();
        let (public_config, private_members) = keychain_fixture();
        let keychain = CdkAlephBftKeychain::try_new(&public_config, private_members[0].clone())
            .expect("keychain");
        let session_io = CdkAlephBftSessionIo::from_db(
            Arc::clone(&consensus),
            Arc::clone(&db),
            103,
            BTreeMap::new(),
            activity_hint.clone(),
            keychain,
            crate::federation_aleph_bft_channel_capacity(),
        )
        .await
        .expect("session io");
        let (local_io, mut finalized_units, _, _) = session_io.into_parts();
        let (mut data_provider, mut finalization_handler, mut unit_saver, mut unit_loader) =
            local_io.into_components();
        let mut loaded = Vec::new();

        unit_loader
            .read_to_end(&mut loaded)
            .await
            .expect("read persisted backup");
        unit_saver
            .write_all(b"-next")
            .await
            .expect("write next backup bytes");
        unit_saver.flush().await.expect("flush next backup bytes");
        finalization_handler.batch_finalized(vec![ordered_unit(
            Some(
                CdkAlephBftData::try_from_payload(module_fact_payload(5)).expect("finalized data"),
            ),
            5,
        )]);

        assert_eq!(loaded, b"persisted".to_vec());
        assert_eq!(
            db.get_federation_aleph_bft_backup_chunks(103, FederationIndexRange::ALL)
                .await
                .expect("read appended backup")
                .concat(),
            b"persisted-next".to_vec()
        );
        activity_hint.mark_network_activity([[8u8; 32]]);
        assert!(data_provider.get_data().await.is_none());
        assert_eq!(
            finalized_units
                .recv()
                .await
                .expect("forwarded finalized unit")
                .into_authenticated_payload()
                .expect("authenticated finalized unit")
                .unit_index,
            5
        );
    }

    #[tokio::test]
    async fn cdk_aleph_bft_session_io_does_not_resave_replayed_backup_bytes() {
        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("mint db"));
        let mut tx = db.begin_transaction().await.expect("begin");
        tx.append_federation_aleph_bft_backup_bytes(104, b"persisted-unit")
            .await
            .expect("append persisted backup");
        tx.commit().await.expect("commit persisted backup");
        let runtime = FederationConsensusRuntime::new(federation_id(8), member_id(1), 0);
        let consensus = Arc::new(tokio::sync::Mutex::new(runtime));
        let (public_config, private_members) = keychain_fixture();
        let keychain = CdkAlephBftKeychain::try_new(&public_config, private_members[0].clone())
            .expect("keychain");
        let session_io = CdkAlephBftSessionIo::from_db(
            consensus,
            Arc::clone(&db),
            104,
            BTreeMap::new(),
            CdkAlephBftActivityHint::default(),
            keychain,
            crate::federation_aleph_bft_channel_capacity(),
        )
        .await
        .expect("session io");
        let (local_io, _, _, _) = session_io.into_parts();
        let (_, _, mut unit_saver, mut unit_loader) = local_io.into_components();
        let mut replayed = Vec::new();

        unit_loader
            .read_to_end(&mut replayed)
            .await
            .expect("read replayed backup");
        let split = replayed.len() / 2;
        unit_saver
            .write_all(&replayed[..split])
            .await
            .expect("save first replayed backup part");
        unit_saver
            .flush()
            .await
            .expect("flush first replayed backup part");
        unit_saver
            .write_all(&replayed[split..])
            .await
            .expect("save second replayed backup part");
        unit_saver
            .flush()
            .await
            .expect("flush second replayed backup part");

        assert_eq!(
            db.get_federation_aleph_bft_backup_chunks(104, FederationIndexRange::ALL)
                .await
                .expect("read backup after replay")
                .concat(),
            b"persisted-unit".to_vec(),
            "restarting a session must not append its recovered backup again"
        );
    }

    #[tokio::test]
    async fn cdk_aleph_bft_session_io_preserves_identical_backup_chunks() {
        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("mint db"));
        for _ in 0..2 {
            let mut tx = db.begin_transaction().await.expect("begin");
            tx.append_federation_aleph_bft_backup_bytes(105, b"same-unit")
                .await
                .expect("append backup chunk");
            tx.commit().await.expect("commit backup chunk");
        }
        let runtime = FederationConsensusRuntime::new(federation_id(8), member_id(1), 0);
        let consensus = Arc::new(tokio::sync::Mutex::new(runtime));
        let (public_config, private_members) = keychain_fixture();
        let keychain = CdkAlephBftKeychain::try_new(&public_config, private_members[0].clone())
            .expect("keychain");
        let session_io = CdkAlephBftSessionIo::from_db(
            consensus,
            db,
            105,
            BTreeMap::new(),
            CdkAlephBftActivityHint::default(),
            keychain,
            crate::federation_aleph_bft_channel_capacity(),
        )
        .await
        .expect("session io");
        let (local_io, _, _, _) = session_io.into_parts();
        let (_, _, _, mut unit_loader) = local_io.into_components();
        let mut replayed = Vec::new();

        unit_loader
            .read_to_end(&mut replayed)
            .await
            .expect("read replayed backup");

        assert_eq!(replayed, b"same-unitsame-unit");
    }

    #[tokio::test]
    async fn cdk_aleph_bft_db_backup_writer_satisfies_run_session_io_bounds() {
        fn assert_writer<W>(_: W)
        where
            W: AsyncWrite + Send + Sync + 'static,
        {
        }

        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("mint db"));
        let backup = CdkAlephBftDbBackup::new(db, 100);

        assert_writer(backup.writer());
    }

    #[tokio::test]
    async fn cdk_aleph_bft_db_backup_writer_enforces_session_bounds() {
        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("mint db"));
        let mut byte_limited = CdkAlephBftDbBackupWriter {
            db: Arc::clone(&db),
            session_id: 106,
            state: Arc::new(Mutex::new(CdkAlephBftDbBackupWriterState {
                persisted_bytes: MAX_ALEPH_BFT_SESSION_BACKUP_BYTES,
                ..CdkAlephBftDbBackupWriterState::default()
            })),
            backpressure: None,
        };
        byte_limited
            .write_all(b"x")
            .await
            .expect("buffer byte beyond limit");
        assert!(byte_limited.flush().await.is_err());

        let mut chunk_limited = CdkAlephBftDbBackupWriter {
            db,
            session_id: 107,
            state: Arc::new(Mutex::new(CdkAlephBftDbBackupWriterState {
                persisted_chunks: MAX_ALEPH_BFT_SESSION_BACKUP_CHUNKS,
                ..CdkAlephBftDbBackupWriterState::default()
            })),
            backpressure: None,
        };
        chunk_limited
            .write_all(b"x")
            .await
            .expect("buffer chunk beyond limit");
        assert!(chunk_limited.flush().await.is_err());
    }

    #[test]
    fn cdk_aleph_bft_db_backup_writer_retries_transient_storage_contention() {
        assert!(crate::is_retryable_federation_database_error(
            &cdk_common::database::Error::Locked
        ));
        assert!(!crate::is_retryable_federation_database_error(
            &cdk_common::database::Error::InvalidDbResponse
        ));
        assert!(!crate::is_retryable_federation_database_error(
            &cdk_common::database::Error::Database(Box::new(std::io::Error::other("DatabaseBusy")))
        ));
    }

    #[tokio::test]
    async fn cdk_aleph_bft_db_backup_writer_persists_on_flush_and_close() {
        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("mint db"));
        let backup = CdkAlephBftDbBackup::new(Arc::clone(&db), 101);
        let mut writer = backup.writer();

        writer.write_all(b"first").await.expect("write first bytes");
        assert_eq!(
            db.get_federation_aleph_bft_backup_chunks(101, FederationIndexRange::ALL)
                .await
                .expect("read before flush")
                .concat(),
            Vec::<u8>::new()
        );

        writer.flush().await.expect("flush first bytes");
        assert_eq!(
            db.get_federation_aleph_bft_backup_chunks(101, FederationIndexRange::ALL)
                .await
                .expect("read after flush")
                .concat(),
            b"first".to_vec()
        );

        writer
            .write_all(b"-second")
            .await
            .expect("write second bytes");
        writer.close().await.expect("close writer");

        assert_eq!(
            db.get_federation_aleph_bft_backup_chunks(101, FederationIndexRange::ALL)
                .await
                .expect("read after close")
                .concat(),
            b"first-second".to_vec()
        );
    }

    #[tokio::test]
    async fn cdk_aleph_bft_db_backup_writer_coalesces_pending_writes_before_flush() {
        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("mint db"));
        let backup = CdkAlephBftDbBackup::new(Arc::clone(&db), 108);
        let mut writer = backup.writer();

        writer.write_all(b"part-1|").await.expect("write part 1");
        writer.write_all(b"part-2|").await.expect("write part 2");
        writer.write_all(b"part-3").await.expect("write part 3");
        writer.flush().await.expect("flush coalesced writes");

        let chunks = db
            .get_federation_aleph_bft_backup_chunks(108, FederationIndexRange::ALL)
            .await
            .expect("backup chunks");
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0], b"part-1|part-2|part-3".to_vec());
        assert_eq!(writer.persisted_chunks(), 1);
    }

    #[tokio::test]
    async fn cdk_aleph_bft_db_backup_reader_loads_persisted_session_snapshot() {
        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("mint db"));
        let backup = CdkAlephBftDbBackup::new(Arc::clone(&db), 102);
        let mut tx = db.begin_transaction().await.expect("begin");
        tx.append_federation_aleph_bft_backup_bytes(102, b"before")
            .await
            .expect("append before");
        tx.commit().await.expect("commit before");

        let mut old_reader = backup.try_reader().await.expect("old db reader");
        let mut writer = backup.writer();
        writer
            .write_all(b"-after")
            .await
            .expect("write after bytes");
        writer.flush().await.expect("flush after bytes");

        let mut old_snapshot = Vec::new();
        let mut new_snapshot = Vec::new();
        old_reader
            .read_to_end(&mut old_snapshot)
            .await
            .expect("read old db snapshot");
        backup
            .try_reader()
            .await
            .expect("new db reader")
            .read_to_end(&mut new_snapshot)
            .await
            .expect("read new db snapshot");

        assert_eq!(old_snapshot, b"before".to_vec());
        assert_eq!(new_snapshot, b"before-after".to_vec());
    }

    #[tokio::test]
    async fn cdk_aleph_bft_tokio_spawn_handle_reports_essential_completion() {
        let spawn = CdkAlephBftTokioSpawnHandle::default();
        let handle = spawn.spawn_essential("adapter-test", async {});

        assert!(handle.await.is_ok());
    }

    #[tokio::test]
    async fn cdk_aleph_bft_tokio_spawn_handle_waits_for_aborted_tasks() {
        let spawn = CdkAlephBftTokioSpawnHandle::default();
        spawn.spawn("pending-adapter-test", std::future::pending());
        while spawn.active_task_count() == 0 {
            tokio::task::yield_now().await;
        }

        spawn.abort_all_and_wait().await;

        assert_eq!(spawn.active_task_count(), 0);
    }

    #[test]
    fn mint_quote_fixture_uses_expected_keysetless_quote_shape() {
        let envelope = mint_quote_envelope("quote-fixture");
        let canonical = envelope.canonical_bytes().expect("canonical envelope");
        let decoded = FederationOperationEnvelope::from_json_slice(&canonical).expect("decode");

        assert_eq!(
            decoded.operation.kind(),
            cdk::federation::FederationOperationKind::MintQuote
        );
        assert_eq!(decoded.federation_id, federation_id(8));
    }
}
