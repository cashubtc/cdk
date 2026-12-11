//! Generic durable session state machine shared by every custody protocol.
//!
//! Ordinary FROST nonces, virtual MuSig2 nonces, and threshold-DH requests all
//! follow the same participant-local lifecycle: activate an attempt for an
//! authorization slot, reserve one record for that attempt, advance it by exact
//! compare-and-swap, and finally compact terminal detail into a permanent
//! replay tombstone. [`SessionRecord`] captures what differs between the record
//! kinds, and [`MemorySessionTable`] / [`crate::session_redb::RedbSessionTable`]
//! implement the six store operations once, with the same rules in both
//! backends. Every operation either succeeds completely or leaves the table
//! unchanged.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::types::{
    ApplicationDerivationVersion, ApplicationId, ApplicationKeyEpoch, SignatureMode,
    MAX_SIGNING_BATCH_SIZE,
};
use crate::{
    ApplicationRegistration, Error, MemberId, NonceBurnReason, NonceRecord, NonceTransitionChain,
    RootKeyEpoch, SigningAuthorizationScope, SigningDerivation, SigningSessionContext,
    SigningSessionId, SigningSlotId,
};

const MAX_DURABLE_RECORD_BYTES: usize = 512 * 1024;

/// Result of atomically reserving a durable session record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reservation<R> {
    /// A new record was inserted.
    Inserted,
    /// The exact session already exists and is returned for retry handling.
    Existing(Box<R>),
}

/// Compact permanent evidence that a session and key cannot be replayed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTombstone<K, L> {
    /// Session that remains permanently claimed.
    pub session_id: SigningSessionId,
    /// Authorization slot that remains permanently claimed for this attempt.
    pub slot_id: SigningSlotId,
    /// Key or commitment that remains permanently unusable.
    pub key: K,
    /// Terminal outcome retained after detail cleanup.
    pub lifecycle: L,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TombstoneWire<L> {
    session_id: [u8; 32],
    slot_id: [u8; 32],
    key: [u8; 32],
    lifecycle: L,
}

pub(crate) fn encode_tombstone_wire<L>(
    context: &SigningSessionContext,
    key: [u8; 32],
    lifecycle: &L,
) -> Result<Vec<u8>, Error>
where
    L: Serialize + Clone,
{
    serde_json::to_vec(&TombstoneWire {
        session_id: context.session_id().to_bytes(),
        slot_id: context.slot_id().to_bytes(),
        key,
        lifecycle: lifecycle.clone(),
    })
    .map_err(|error| Error::NoncePersistence(error.to_string()))
}

/// Durable one-time signing-nonce lifecycle shared by ordinary FROST and virtual MuSig2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "data", rename_all = "snake_case")]
pub enum SessionLifecycle {
    /// Secret material has been generated and sealed.
    Generated,
    /// The authorization slot durably owns this nonce.
    Reserved,
    /// The public commitment may have left the participant.
    CommitmentSent,
    /// Round two is durably locked; secret material cannot be loaded again.
    Signing {
        /// Hash of the exact validated signing package or finalized transcript.
        binding: [u8; 32],
    },
    /// A share or partial is durably cached for safe recovery.
    ShareProduced {
        /// Hash of the exact package or transcript used for the cached share.
        binding: [u8; 32],
    },
    /// Terminal success; exact retries may return the cached share or partial.
    Consumed {
        /// Hash required for an exact idempotent retry.
        binding: [u8; 32],
    },
    /// Terminal failure; this nonce can never be used again.
    Burned {
        /// Terminal reason the nonce became unusable.
        reason: NonceBurnReason,
    },
}

impl SessionLifecycle {
    /// Whether this state permanently prevents use of secret nonce material.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Consumed { .. } | Self::Burned { .. })
    }
}

pub(crate) fn validate_session_lifecycle_transition<S, P>(
    expected: &SessionLifecycle,
    replacement: &SessionLifecycle,
    secret_unchanged: bool,
    replacement_has_secret: bool,
    expected_share: Option<&S>,
    replacement_share: Option<&S>,
    validate_produced_share: P,
) -> bool
where
    S: PartialEq,
    P: FnOnce(&[u8; 32], &S) -> bool,
{
    match (expected, replacement) {
        (SessionLifecycle::Generated, SessionLifecycle::Reserved)
        | (SessionLifecycle::Reserved, SessionLifecycle::CommitmentSent) => {
            secret_unchanged && replacement_share.is_none()
        }
        (SessionLifecycle::CommitmentSent, SessionLifecycle::Signing { .. }) => {
            !replacement_has_secret && replacement_share.is_none()
        }
        (
            SessionLifecycle::Signing {
                binding: expected_binding,
            },
            SessionLifecycle::ShareProduced {
                binding: replacement_binding,
            },
        ) => {
            expected_binding == replacement_binding
                && !replacement_has_secret
                && replacement_share
                    .is_some_and(|share| validate_produced_share(expected_binding, share))
        }
        (
            SessionLifecycle::ShareProduced {
                binding: expected_binding,
            },
            SessionLifecycle::Consumed {
                binding: replacement_binding,
            },
        ) => {
            expected_binding == replacement_binding
                && !replacement_has_secret
                && replacement_share == expected_share
        }
        (lifecycle, SessionLifecycle::Burned { .. }) if !lifecycle.is_terminal() => {
            !replacement_has_secret && replacement_share.is_none()
        }
        _ => false,
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SignatureModeWire {
    Plain,
    TaprootKeyPath { merkle_root: Option<[u8; 32]> },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordCommonWire {
    federation_id: [u8; 32],
    root_epoch: u64,
    application_id: [u8; 32],
    application_key_epoch: u64,
    derivation_version: u16,
    authorization_policy: [u8; 32],
    derivation_context: [u8; 32],
    derivation_tweaks: Vec<[u8; 32]>,
    signature_mode: SignatureModeWire,
    authorization_reference: [u8; 32],
    message_commitment: [u8; 32],
    attempt: u32,
    signer_set: Vec<u16>,
}

impl RecordCommonWire {
    pub(crate) fn from_parts(
        context: &SigningSessionContext,
        derivation: &SigningDerivation,
    ) -> Self {
        let registration = context.registration();
        let signature_mode = match derivation.signature_mode() {
            SignatureMode::Plain => SignatureModeWire::Plain,
            SignatureMode::TaprootKeyPath { merkle_root } => {
                SignatureModeWire::TaprootKeyPath { merkle_root }
            }
        };
        Self {
            federation_id: context.federation_id(),
            root_epoch: context.root_epoch().get(),
            application_id: registration.id().to_bytes(),
            application_key_epoch: registration.key_epoch().get(),
            derivation_version: registration.derivation_version().get(),
            authorization_policy: registration.authorization_policy(),
            derivation_context: derivation.context(),
            derivation_tweaks: derivation.tweaks().to_vec(),
            signature_mode,
            authorization_reference: context.authorization_reference(),
            message_commitment: context.message_commitment(),
            attempt: context.attempt(),
            signer_set: context
                .signer_set()
                .iter()
                .map(|member| member.get())
                .collect(),
        }
    }

    pub(crate) fn into_parts(
        self,
        protocol: crate::CustodyProtocol,
    ) -> Result<(SigningSessionContext, SigningDerivation), Error> {
        let registration = ApplicationRegistration::new(
            ApplicationId::from_bytes(self.application_id)?,
            ApplicationKeyEpoch::new(self.application_key_epoch)?,
            ApplicationDerivationVersion::new(self.derivation_version)?,
            self.authorization_policy,
        )?;
        let signature_mode = match self.signature_mode {
            SignatureModeWire::Plain => SignatureMode::Plain,
            SignatureModeWire::TaprootKeyPath { merkle_root } => {
                SignatureMode::TaprootKeyPath { merkle_root }
            }
        };
        if protocol != crate::CustodyProtocol::OrdinaryFrost
            && signature_mode != SignatureMode::Plain
        {
            return Err(Error::malformed(
                "durable protocol record",
                "non-ordinary protocol requires plain signature mode",
            ));
        }
        let derivation = SigningDerivation::new(
            self.derivation_context,
            self.derivation_tweaks,
            signature_mode,
        )?;
        let scope = SigningAuthorizationScope::new(
            self.federation_id,
            RootKeyEpoch::new(self.root_epoch)?,
            registration,
            derivation.binding(),
            self.authorization_reference,
            self.message_commitment,
        )?;
        let signer_set = self
            .signer_set
            .into_iter()
            .map(MemberId::new)
            .collect::<Result<Vec<_>, _>>()?;
        let context =
            SigningSessionContext::new_for_protocol(scope, self.attempt, signer_set, protocol)?;
        Ok((context, derivation))
    }
}

pub(crate) fn bounded_encode(kind: &'static str, value: &impl Serialize) -> Result<Vec<u8>, Error> {
    let bytes =
        serde_json::to_vec(value).map_err(|error| Error::NoncePersistence(error.to_string()))?;
    if bytes.len() > MAX_DURABLE_RECORD_BYTES {
        return Err(Error::OversizedInput {
            kind,
            max: MAX_DURABLE_RECORD_BYTES,
        });
    }
    Ok(bytes)
}

pub(crate) fn bounded_decode<T>(kind: &'static str, bytes: &[u8]) -> Result<T, Error>
where
    T: for<'de> Deserialize<'de>,
{
    if bytes.len() > MAX_DURABLE_RECORD_BYTES {
        return Err(Error::OversizedInput {
            kind,
            max: MAX_DURABLE_RECORD_BYTES,
        });
    }
    serde_json::from_slice(bytes).map_err(|error| Error::malformed(kind, error))
}

macro_rules! impl_durable_nonce_store {
    ($store:ty, $table:ident) => {
        impl $crate::DurableNonceStore for $store {
            fn activate_attempt(
                &self,
                context: &$crate::SigningSessionContext,
            ) -> Result<(), $crate::Error> {
                self.$table().activate_attempt(context)
            }

            fn reserve(
                &self,
                record: $crate::NonceRecord,
            ) -> Result<$crate::NonceReservation, $crate::Error> {
                self.$table().reserve(record)
            }

            fn commit_batch(
                &self,
                records: Vec<$crate::NonceRecord>,
            ) -> Result<Vec<$crate::NonceReservation>, $crate::Error> {
                self.$table().commit_nonce_batch(records)
            }

            fn load_nonce(
                &self,
                nonce_id: $crate::NonceId,
            ) -> Result<Option<$crate::NonceRecord>, $crate::Error> {
                self.$table().load_key(nonce_id)
            }

            fn load_nonces_batch(
                &self,
                nonce_ids: &[$crate::NonceId],
            ) -> Result<Vec<Result<Option<$crate::NonceRecord>, $crate::Error>>, $crate::Error>
            {
                self.$table().load_keys_batch(nonce_ids)
            }

            fn load_session(
                &self,
                session_id: $crate::SigningSessionId,
            ) -> Result<Option<$crate::NonceRecord>, $crate::Error> {
                self.$table().load_session(session_id)
            }

            fn compare_and_swap(
                &self,
                expected: &$crate::NonceRecord,
                replacement: $crate::NonceRecord,
            ) -> Result<(), $crate::Error> {
                self.$table().compare_and_swap(expected, replacement)
            }

            fn apply_batch_transitions(
                &self,
                chains: Vec<$crate::NonceTransitionChain>,
            ) -> Result<(), $crate::Error> {
                self.$table().apply_nonce_batch_transitions(chains)
            }

            fn burn_sessions_batch(
                &self,
                sessions: &[$crate::SigningSessionId],
                reason: $crate::NonceBurnReason,
            ) -> Result<(), $crate::Error> {
                self.$table().burn_nonce_sessions_batch(sessions, reason)
            }

            fn nonterminal_records(&self) -> Result<Vec<$crate::NonceRecord>, $crate::Error> {
                self.$table().nonterminal_records()
            }

            fn compact_terminal(&self, retain_detailed: usize) -> Result<usize, $crate::Error> {
                self.$table().compact_terminal(retain_detailed)
            }
        }
    };
}

macro_rules! impl_durable_protocol_store {
    ($store:ty, $musig:ident, $dh:ident) => {
        impl $crate::DurableProtocolStore for $store {
            fn activate_virtual_musig_attempt(
                &self,
                context: &$crate::SigningSessionContext,
            ) -> Result<(), $crate::Error> {
                self.$musig().activate_attempt(context)
            }

            fn reserve_virtual_musig(
                &self,
                record: $crate::VirtualMusigRecord,
            ) -> Result<$crate::VirtualMusigReservation, $crate::Error> {
                self.$musig().reserve(record)
            }

            fn load_virtual_musig_nonce(
                &self,
                nonce_id: $crate::VirtualMusigNonceId,
            ) -> Result<Option<$crate::VirtualMusigRecord>, $crate::Error> {
                self.$musig().load_key(nonce_id)
            }

            fn load_virtual_musig_session(
                &self,
                session_id: $crate::SigningSessionId,
            ) -> Result<Option<$crate::VirtualMusigRecord>, $crate::Error> {
                self.$musig().load_session(session_id)
            }

            fn compare_and_swap_virtual_musig(
                &self,
                expected: &$crate::VirtualMusigRecord,
                replacement: $crate::VirtualMusigRecord,
            ) -> Result<(), $crate::Error> {
                self.$musig().compare_and_swap(expected, replacement)
            }

            fn nonterminal_virtual_musig_records(
                &self,
            ) -> Result<Vec<$crate::VirtualMusigRecord>, $crate::Error> {
                self.$musig().nonterminal_records()
            }

            fn compact_virtual_musig(
                &self,
                retain_detailed: usize,
            ) -> Result<usize, $crate::Error> {
                self.$musig().compact_terminal(retain_detailed)
            }

            fn activate_threshold_dh_attempt(
                &self,
                context: &$crate::SigningSessionContext,
            ) -> Result<(), $crate::Error> {
                self.$dh().activate_attempt(context)
            }

            fn reserve_threshold_dh(
                &self,
                record: $crate::ThresholdDhRecord,
            ) -> Result<$crate::ThresholdDhReservation, $crate::Error> {
                self.$dh().reserve(record)
            }

            fn load_threshold_dh_session(
                &self,
                session_id: $crate::SigningSessionId,
            ) -> Result<Option<$crate::ThresholdDhRecord>, $crate::Error> {
                self.$dh().load_session(session_id)
            }

            fn compare_and_swap_threshold_dh(
                &self,
                expected: &$crate::ThresholdDhRecord,
                replacement: $crate::ThresholdDhRecord,
            ) -> Result<(), $crate::Error> {
                self.$dh().compare_and_swap(expected, replacement)
            }

            fn nonterminal_threshold_dh_records(
                &self,
            ) -> Result<Vec<$crate::ThresholdDhRecord>, $crate::Error> {
                self.$dh().nonterminal_records()
            }

            fn compact_threshold_dh(&self, retain_detailed: usize) -> Result<usize, $crate::Error> {
                self.$dh().compact_terminal(retain_detailed)
            }
        }
    };
}

pub(crate) use {impl_durable_nonce_store, impl_durable_protocol_store};

/// Every store failure whose error depends on the record kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    /// A lower attempt than the durable high-water mark was activated.
    StaleAttempt,
    /// The current attempt was re-activated with another session.
    SignerSetChanged,
    /// An active slot points at a record that does not exist.
    ActiveRecordMissing,
    /// The reserved session exists only as compacted replay evidence.
    SessionCompacted,
    /// The record's attempt is not the durable high-water mark.
    NotActivated,
    /// The record's authorization slot already owns an active record.
    SlotClaimed,
    /// The record key is already reserved or tombstoned.
    KeyClaimed,
    /// A load by key found only a compacted tombstone.
    KeyCompacted,
    /// A compare-and-swap target does not exist.
    RecordDisappeared,
    /// A compare-and-swap target differs from the expected revision.
    ChangedConcurrently,
    /// The terminal order references a record that does not exist.
    TerminalRecordMissing,
    /// The terminal order references a record that is not terminal.
    TerminalOrderNonterminal,
}

/// One kind of durable participant session record.
///
/// Every hook encodes a real difference between the record kinds; the store
/// operations themselves live in the generic tables.
pub(crate) trait SessionRecord: fmt::Debug + Clone + PartialEq + Sized {
    /// Unique record identifier (the nonce, or the session for keyless kinds).
    type Key: fmt::Debug + Copy + Ord;
    /// Compact replay evidence retained in memory after compaction.
    type Tombstone: fmt::Debug + Clone + PartialEq;

    /// Whether the record key is the session identifier itself.
    ///
    /// Such kinds keep no durable session index, report a compacted key on a
    /// load by session, and need no separate key-uniqueness check.
    const KEYED_BY_SESSION: bool;

    /// Unique key of this record.
    fn key(&self) -> Self::Key;

    /// Canonical encoding of a key used by durable tables.
    fn key_bytes(key: Self::Key) -> [u8; 32];

    /// Fully bound session context.
    fn context(&self) -> &SigningSessionContext;

    /// Whether the record permanently forbids further use.
    fn is_terminal(&self) -> bool;

    /// Compact replay evidence for a terminal record.
    fn tombstone(&self) -> Self::Tombstone;

    /// Next revision burned because a newer attempt replaced it.
    fn burned_for_replacement(&self) -> Result<Self, Error>;

    /// Validate a context before activating its attempt.
    fn validate_activation(context: &SigningSessionContext) -> Result<(), Error>;

    /// Validate a record before its first reservation.
    fn validate_new(&self) -> Result<(), Error>;

    /// Validate one exact compare-and-swap replacement.
    fn validate_transition(expected: &Self, replacement: &Self) -> Result<(), Error>;

    /// Error reported for one failure.
    fn error(failure: Failure) -> Error;
}

/// Check the durable attempt high-water mark for a slot.
///
/// Returns `Ok(true)` when the exact attempt is already active, `Ok(false)` when
/// the slot has no attempt yet or the context names a higher one, and an error
/// for stale or conflicting attempts.
pub(crate) fn check_attempt<R>(
    current: Option<(u32, SigningSessionId)>,
    context: &SigningSessionContext,
) -> Result<bool, Error>
where
    R: SessionRecord,
{
    match current {
        Some((attempt, _)) if attempt > context.attempt() => Err(R::error(Failure::StaleAttempt)),
        Some((attempt, session_id)) if attempt == context.attempt() => {
            if session_id != context.session_id() {
                return Err(R::error(Failure::SignerSetChanged));
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// In-memory state for one record kind.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MemorySessionTable<R>
where
    R: SessionRecord,
{
    records: BTreeMap<R::Key, R>,
    sessions: BTreeMap<SigningSessionId, R::Key>,
    active_slots: BTreeMap<SigningSlotId, R::Key>,
    latest_attempts: BTreeMap<SigningSlotId, (u32, SigningSessionId)>,
    tombstones: BTreeMap<R::Key, R::Tombstone>,
    terminal_order: Vec<R::Key>,
}

impl<R> Default for MemorySessionTable<R>
where
    R: SessionRecord,
{
    fn default() -> Self {
        Self {
            records: BTreeMap::new(),
            sessions: BTreeMap::new(),
            active_slots: BTreeMap::new(),
            latest_attempts: BTreeMap::new(),
            tombstones: BTreeMap::new(),
            terminal_order: Vec::new(),
        }
    }
}

impl<R> MemorySessionTable<R>
where
    R: SessionRecord,
{
    /// Retained tombstone for one compacted key.
    pub(crate) fn tombstone(&self, key: R::Key) -> Option<R::Tombstone> {
        self.tombstones.get(&key).cloned()
    }

    fn activate_attempt(&mut self, context: &SigningSessionContext) -> Result<(), Error> {
        let slot_id = context.slot_id();
        let current = self.latest_attempts.get(&slot_id).copied();
        if check_attempt::<R>(current, context)? {
            return Ok(());
        }

        // Every fallible step runs before the first mutation.
        let burned = match self.active_slots.get(&slot_id).copied() {
            Some(key) => {
                let existing = self
                    .records
                    .get(&key)
                    .ok_or_else(|| R::error(Failure::ActiveRecordMissing))?;
                let burned = existing.burned_for_replacement()?;
                R::validate_transition(existing, &burned)?;
                Some((key, burned))
            }
            None => None,
        };
        if let Some((key, burned)) = burned {
            self.records.insert(key, burned);
            self.active_slots.remove(&slot_id);
            self.terminal_order.push(key);
        }
        self.latest_attempts
            .insert(slot_id, (context.attempt(), context.session_id()));
        Ok(())
    }

    fn reserve(&mut self, record: R) -> Result<Reservation<R>, Error> {
        let session_id = record.context().session_id();
        let slot_id = record.context().slot_id();
        let key = record.key();
        if R::KEYED_BY_SESSION {
            if let Some(existing) = self.records.get(&key) {
                return Ok(Reservation::Existing(Box::new(existing.clone())));
            }
            if self.tombstones.contains_key(&key) {
                return Err(R::error(Failure::SessionCompacted));
            }
        } else if let Some(existing_key) = self.sessions.get(&session_id) {
            return match self.records.get(existing_key) {
                Some(existing) => Ok(Reservation::Existing(Box::new(existing.clone()))),
                None => Err(R::error(Failure::SessionCompacted)),
            };
        }
        if self.latest_attempts.get(&slot_id) != Some(&(record.context().attempt(), session_id)) {
            return Err(R::error(Failure::NotActivated));
        }
        if self.active_slots.contains_key(&slot_id) {
            return Err(R::error(Failure::SlotClaimed));
        }
        if !R::KEYED_BY_SESSION
            && (self.records.contains_key(&key) || self.tombstones.contains_key(&key))
        {
            return Err(R::error(Failure::KeyClaimed));
        }
        // Session-keyed kinds keep this index in memory only, to map a session
        // back to its typed key; it is never consulted for their uniqueness.
        self.sessions.insert(session_id, key);
        self.active_slots.insert(slot_id, key);
        self.records.insert(key, record);
        Ok(Reservation::Inserted)
    }

    fn load_key(&self, key: R::Key) -> Result<Option<R>, Error> {
        if let Some(record) = self.records.get(&key) {
            return Ok(Some(record.clone()));
        }
        if self.tombstones.contains_key(&key) {
            return Err(R::error(Failure::KeyCompacted));
        }
        Ok(None)
    }

    fn load_session(&self, session_id: SigningSessionId) -> Result<Option<R>, Error> {
        let Some(key) = self.sessions.get(&session_id) else {
            return Ok(None);
        };
        if R::KEYED_BY_SESSION {
            return self.load_key(*key);
        }
        Ok(self.records.get(key).cloned())
    }

    fn compare_and_swap(&mut self, expected: &R, replacement: R) -> Result<(), Error> {
        let key = expected.key();
        let current = self
            .records
            .get(&key)
            .ok_or_else(|| R::error(Failure::RecordDisappeared))?;
        if current != expected {
            return Err(R::error(Failure::ChangedConcurrently));
        }
        if !expected.is_terminal() && replacement.is_terminal() {
            self.active_slots.remove(&expected.context().slot_id());
            self.terminal_order.push(key);
        }
        self.records.insert(key, replacement);
        Ok(())
    }

    fn nonterminal_records(&self) -> Vec<R> {
        self.records
            .values()
            .filter(|record| !record.is_terminal())
            .cloned()
            .collect()
    }

    fn compact_terminal(&mut self, retain_detailed: usize) -> Result<usize, Error> {
        let compact_count = self.terminal_order.len().saturating_sub(retain_detailed);
        // Every fallible step runs before the first mutation.
        let tombstones = self
            .terminal_order
            .iter()
            .take(compact_count)
            .map(|key| {
                let record = self
                    .records
                    .get(key)
                    .ok_or_else(|| R::error(Failure::TerminalRecordMissing))?;
                if !record.is_terminal() {
                    return Err(R::error(Failure::TerminalOrderNonterminal));
                }
                Ok((*key, record.tombstone()))
            })
            .collect::<Result<Vec<_>, Error>>()?;
        self.terminal_order.drain(..compact_count);
        for (key, tombstone) in tombstones {
            self.records.remove(&key);
            self.tombstones.insert(key, tombstone);
        }
        Ok(compact_count)
    }
}

/// One record kind's in-memory table behind a shared store mutex.
pub(crate) struct MemoryStoreTable<'a, S, R>
where
    R: SessionRecord,
{
    state: &'a Mutex<S>,
    poisoned: &'static str,
    table: fn(&mut S) -> &mut MemorySessionTable<R>,
}

impl<'a, S, R> MemoryStoreTable<'a, S, R>
where
    R: SessionRecord,
{
    /// Select one table inside a store mutex.
    pub(crate) fn new(
        state: &'a Mutex<S>,
        poisoned: &'static str,
        table: fn(&mut S) -> &mut MemorySessionTable<R>,
    ) -> Self {
        Self {
            state,
            poisoned,
            table,
        }
    }

    /// Run `operation` on the table while holding the store lock.
    pub(crate) fn with_table<T>(
        &self,
        operation: impl FnOnce(&mut MemorySessionTable<R>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| Error::NoncePersistence(self.poisoned.to_string()))?;
        operation((self.table)(&mut state))
    }

    /// Advance the attempt high-water mark, burning an older active record.
    pub(crate) fn activate_attempt(&self, context: &SigningSessionContext) -> Result<(), Error> {
        R::validate_activation(context)?;
        self.with_table(|table| table.activate_attempt(context))
    }

    /// Reserve a new record, or return the exact existing session.
    pub(crate) fn reserve(&self, record: R) -> Result<Reservation<R>, Error> {
        record.validate_new()?;
        self.with_table(|table| table.reserve(record))
    }

    /// Load a detailed record by key, rejecting compacted keys.
    pub(crate) fn load_key(&self, key: R::Key) -> Result<Option<R>, Error> {
        self.with_table(|table| table.load_key(key))
    }

    /// Load a batch of detailed records by key in one lock acquisition.
    pub(crate) fn load_keys_batch(
        &self,
        keys: &[R::Key],
    ) -> Result<Vec<Result<Option<R>, Error>>, Error> {
        self.with_table(|table| Ok(keys.iter().map(|key| table.load_key(*key)).collect()))
    }

    /// Load a detailed record by session.
    pub(crate) fn load_session(&self, session_id: SigningSessionId) -> Result<Option<R>, Error> {
        self.with_table(|table| table.load_session(session_id))
    }

    /// Replace one exact record revision.
    pub(crate) fn compare_and_swap(&self, expected: &R, replacement: R) -> Result<(), Error> {
        R::validate_transition(expected, &replacement)?;
        self.with_table(|table| table.compare_and_swap(expected, replacement))
    }

    /// Every nonterminal detailed record.
    pub(crate) fn nonterminal_records(&self) -> Result<Vec<R>, Error> {
        self.with_table(|table| Ok(table.nonterminal_records()))
    }

    /// Compact old terminal detail into replay tombstones.
    pub(crate) fn compact_terminal(&self, retain_detailed: usize) -> Result<usize, Error> {
        self.with_table(|table| table.compact_terminal(retain_detailed))
    }
}

impl<S> MemoryStoreTable<'_, S, NonceRecord> {
    /// Atomically activate, reserve, and publish commitments for a batch of
    /// freshly generated nonce records.
    pub(crate) fn commit_nonce_batch(
        &self,
        records: Vec<NonceRecord>,
    ) -> Result<Vec<Reservation<NonceRecord>>, Error> {
        validate_nonce_commit_batch(&records)?;
        self.with_table(|table| {
            let mut staged = table.clone();
            let mut reservations = Vec::with_capacity(records.len());
            for generated in records {
                staged.activate_attempt(generated.context())?;
                match staged.reserve(generated.clone())? {
                    Reservation::Existing(existing) => {
                        validate_retryable_existing_nonce(&existing, &generated)?;
                        reservations.push(Reservation::Existing(existing));
                    }
                    Reservation::Inserted => {
                        let reserved =
                            generated.transition(SessionLifecycle::Reserved, true, None)?;
                        NonceRecord::validate_transition(&generated, &reserved)?;
                        staged.compare_and_swap(&generated, reserved.clone())?;
                        let sent =
                            reserved.transition(SessionLifecycle::CommitmentSent, true, None)?;
                        NonceRecord::validate_transition(&reserved, &sent)?;
                        staged.compare_and_swap(&reserved, sent)?;
                        reservations.push(Reservation::Inserted);
                    }
                }
            }
            *table = staged;
            Ok(reservations)
        })
    }

    /// Atomically apply a batch of validated nonce transition chains.
    pub(crate) fn apply_nonce_batch_transitions(
        &self,
        chains: Vec<NonceTransitionChain>,
    ) -> Result<(), Error> {
        validate_nonce_transition_batch(&chains)?;
        self.with_table(|table| {
            let mut staged = table.clone();
            for chain in chains {
                staged.compare_and_swap(chain.expected(), chain.final_record().clone())?;
            }
            *table = staged;
            Ok(())
        })
    }

    /// Atomically burn every nonterminal record for a batch of sessions.
    pub(crate) fn burn_nonce_sessions_batch(
        &self,
        sessions: &[SigningSessionId],
        reason: NonceBurnReason,
    ) -> Result<(), Error> {
        validate_session_burn_batch(sessions)?;
        self.with_table(|table| {
            let mut staged = table.clone();
            for session_id in sessions {
                let Some(record) = staged.load_session(*session_id)? else {
                    continue;
                };
                if record.is_terminal() {
                    continue;
                }
                let burned = record.transition(SessionLifecycle::Burned { reason }, false, None)?;
                NonceRecord::validate_transition(&record, &burned)?;
                staged.compare_and_swap(&record, burned)?;
            }
            *table = staged;
            Ok(())
        })
    }
}

pub(crate) fn validate_nonce_commit_batch(records: &[NonceRecord]) -> Result<(), Error> {
    if records.is_empty() {
        return Err(Error::InvalidSigningSession(
            "signing batch cannot be empty".to_string(),
        ));
    }
    if records.len() > MAX_SIGNING_BATCH_SIZE {
        return Err(Error::OversizedInput {
            kind: "signing batch",
            max: MAX_SIGNING_BATCH_SIZE,
        });
    }
    let mut sessions = BTreeSet::new();
    let mut slots = BTreeSet::new();
    let mut nonces = BTreeSet::new();
    for record in records {
        NonceRecord::validate_activation(record.context())?;
        record.validate_new()?;
        if !sessions.insert(record.context().session_id())
            || !slots.insert(record.context().slot_id())
            || !nonces.insert(record.nonce_id())
        {
            return Err(Error::InvalidSigningSession(
                "duplicate signing session, slot, or nonce in batch".to_string(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_retryable_existing_nonce(
    existing: &NonceRecord,
    generated: &NonceRecord,
) -> Result<(), Error> {
    if existing.context() != generated.context()
        || existing.derivation() != generated.derivation()
        || !matches!(
            existing.lifecycle(),
            SessionLifecycle::CommitmentSent | SessionLifecycle::Consumed { .. }
        )
    {
        return Err(Error::InvalidCommitment(
            "signing session already exists in a non-retryable state".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_nonce_transition_batch(
    chains: &[NonceTransitionChain],
) -> Result<(), Error> {
    if chains.is_empty() {
        return Err(Error::InvalidSigningSession(
            "nonce transition batch cannot be empty".to_string(),
        ));
    }
    if chains.len() > MAX_SIGNING_BATCH_SIZE {
        return Err(Error::OversizedInput {
            kind: "nonce transition batch",
            max: MAX_SIGNING_BATCH_SIZE,
        });
    }
    let mut nonces = BTreeSet::new();
    for chain in chains {
        if !nonces.insert(chain.expected().nonce_id()) {
            return Err(Error::InvalidSigningSession(
                "duplicate nonce in transition batch".to_string(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_session_burn_batch(sessions: &[SigningSessionId]) -> Result<(), Error> {
    if sessions.is_empty() {
        return Err(Error::InvalidSigningSession(
            "session burn batch cannot be empty".to_string(),
        ));
    }
    if sessions.len() > MAX_SIGNING_BATCH_SIZE {
        return Err(Error::OversizedInput {
            kind: "session burn batch",
            max: MAX_SIGNING_BATCH_SIZE,
        });
    }
    let mut seen = BTreeSet::new();
    for session_id in sessions {
        if !seen.insert(*session_id) {
            return Err(Error::InvalidSigningSession(
                "duplicate session in burn batch".to_string(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ApplicationDerivationVersion, ApplicationId, ApplicationKeyEpoch, ApplicationRegistration,
        CustodyProtocol, MemberId, NonceBurnReason, RootKeyEpoch, SigningAuthorizationScope,
        SigningDerivation, ThresholdDhLifecycle, ThresholdDhRecord,
    };

    fn dh_context(authorization_reference: u8, attempt: u32) -> SigningSessionContext {
        let registration = ApplicationRegistration::new(
            ApplicationId::from_label("org.cashubtc.cdk.session-table-test").expect("app id"),
            ApplicationKeyEpoch::new(1).expect("key epoch"),
            ApplicationDerivationVersion::new(1).expect("version"),
            [7; 32],
        )
        .expect("registration");
        let scope = SigningAuthorizationScope::new(
            [0xf0; 32],
            RootKeyEpoch::new(1).expect("root epoch"),
            registration,
            SigningDerivation::application_key().binding(),
            [authorization_reference; 32],
            [9; 32],
        )
        .expect("scope");
        SigningSessionContext::new_for_protocol(
            scope,
            attempt,
            [1, 2].map(|member| MemberId::new(member).expect("member")),
            CustodyProtocol::ThresholdDh,
        )
        .expect("context")
    }

    fn burned_dh_record(context: SigningSessionContext) -> ThresholdDhRecord {
        ThresholdDhRecord::pending(context, SigningDerivation::application_key(), [3; 32])
            .transition(
                ThresholdDhLifecycle::Burned {
                    reason: NonceBurnReason::Aborted,
                },
                None,
            )
            .expect("burned record")
    }

    #[test]
    fn failed_memory_activation_leaves_table_unchanged() {
        let older = dh_context(1, 0);
        let newer = dh_context(1, 1);
        let slot = older.slot_id();

        // Active slot whose record is missing.
        let mut table = MemorySessionTable::<ThresholdDhRecord>::default();
        table.latest_attempts.insert(slot, (0, older.session_id()));
        table.active_slots.insert(slot, older.session_id());
        let before = table.clone();
        assert!(matches!(
            table.activate_attempt(&newer),
            Err(Error::NoncePersistence(_))
        ));
        assert_eq!(table, before);

        // Active slot whose record cannot be burned again.
        table
            .records
            .insert(older.session_id(), burned_dh_record(older.clone()));
        let before = table.clone();
        assert!(matches!(
            table.activate_attempt(&newer),
            Err(Error::NoncePersistence(_))
        ));
        assert_eq!(table, before);
    }

    #[test]
    fn failed_memory_compaction_leaves_table_unchanged() {
        let first = dh_context(1, 0);
        let second = dh_context(2, 0);

        // The second terminal entry has no record.
        let mut table = MemorySessionTable::<ThresholdDhRecord>::default();
        table
            .records
            .insert(first.session_id(), burned_dh_record(first.clone()));
        table.terminal_order.push(first.session_id());
        table.terminal_order.push(second.session_id());
        let before = table.clone();
        assert!(matches!(
            table.compact_terminal(0),
            Err(Error::NoncePersistence(_))
        ));
        assert_eq!(table, before);

        // The second terminal entry is not terminal.
        table.records.insert(
            second.session_id(),
            ThresholdDhRecord::pending(
                second.clone(),
                SigningDerivation::application_key(),
                [4; 32],
            ),
        );
        let before = table.clone();
        assert!(matches!(
            table.compact_terminal(0),
            Err(Error::NoncePersistence(_))
        ));
        assert_eq!(table, before);

        // A valid order still compacts.
        table.terminal_order.pop();
        assert_eq!(table.compact_terminal(0).expect("compaction"), 1);
        assert!(table.tombstone(first.session_id()).is_some());
        assert!(table.terminal_order.is_empty());
    }
}
