//! Participant-local application registry, nonce lifecycle, and signing API.

use std::collections::BTreeMap;
use std::fmt;

use frost_secp256k1_tr as frost;
use sha2::{Digest, Sha256};

mod ordinary;
mod threshold_dh;
mod virtual_musig;

use crate::canonical::{identifier, CanonicalRootKeyPackage};
use crate::nonce::{
    CustodyProtocol, DurableNonceStore, MemoryNonceStore, NonceBurnReason, NonceLifecycle,
    NonceRecord, SigningSessionContext,
};
use crate::protocol::{
    DurableProtocolStore, ThresholdDhLifecycle, VirtualMusigLifecycle, VirtualMusigRecord,
};
use crate::types::{
    ApplicationId, ApplicationRegistration, AuthorizationRequest, AuthorizedSigningRequest,
    DerivedPublicPackage, NonceCommitmentSet, SignatureMode, SigningDerivation, SigningSessionId,
    MAX_COMMITMENT_BYTES,
};
use crate::{Error, SecretEncryptionKey};

trait ParticipantStore: DurableNonceStore + DurableProtocolStore {
    fn as_nonce_store(&self) -> &dyn DurableNonceStore;
    fn as_protocol_store(&self) -> &dyn DurableProtocolStore;
}

impl<T> ParticipantStore for T
where
    T: DurableNonceStore + DurableProtocolStore,
{
    fn as_nonce_store(&self) -> &dyn DurableNonceStore {
        self
    }

    fn as_protocol_store(&self) -> &dyn DurableProtocolStore {
        self
    }
}

/// Reviewed application adapter that authorizes typed signing requests.
///
/// Implementations are part of the custody boundary: registration metadata is
/// committed into key derivation, and `authorize` must reload and validate the
/// application's authoritative state before returning the exact 32-byte
/// message that may be signed. The key manager exposes no direct digest-signing
/// method.
pub trait ApplicationAuthorization: fmt::Debug + Send + Sync {
    /// Stable registration metadata for this adapter.
    fn registration(&self) -> ApplicationRegistration;

    /// Validate a typed application request and return its authorized BIP340
    /// message digest and exact reviewed signing derivation.
    fn authorize(&self, request: &AuthorizationRequest) -> Result<AuthorizedSigningRequest, Error>;
}

struct RegisteredApplication {
    adapter: Box<dyn ApplicationAuthorization>,
    public: DerivedPublicPackage,
}

/// Participant-local owner of one root share, registered applications, and
/// single-use nonce state.
pub struct ParticipantKeyManager {
    root: CanonicalRootKeyPackage,
    applications: BTreeMap<ApplicationId, RegisteredApplication>,
    nonce_store: Box<dyn ParticipantStore>,
    nonce_encryption_key: SecretEncryptionKey,
}

impl fmt::Debug for ParticipantKeyManager {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ParticipantKeyManager")
            .field("participant", &self.root.participant())
            .field("root_epoch", &self.root.public().epoch())
            .field("root_share", &"<redacted>")
            .field("registered_applications", &self.applications.keys())
            .field("nonce_store", &"<private durable state>")
            .finish()
    }
}

impl ParticipantKeyManager {
    /// Construct a key manager with an in-memory store for tests and prototypes.
    ///
    /// Production integrations must use [`ParticipantKeyManager::with_nonce_store`].
    pub fn new_in_memory(
        root: CanonicalRootKeyPackage,
        nonce_encryption_key: SecretEncryptionKey,
    ) -> Result<Self, Error> {
        Self::with_nonce_store(root, nonce_encryption_key, MemoryNonceStore::default())
    }

    /// Take ownership of an activated root package and one participant-wide
    /// durable nonce namespace.
    pub fn with_nonce_store<S>(
        root: CanonicalRootKeyPackage,
        nonce_encryption_key: SecretEncryptionKey,
        nonce_store: S,
    ) -> Result<Self, Error>
    where
        S: DurableNonceStore + DurableProtocolStore,
    {
        let manager = Self {
            root,
            applications: BTreeMap::new(),
            nonce_store: Box::new(nonce_store),
            nonce_encryption_key,
        };
        manager.recover_after_restart()?;
        Ok(manager)
    }

    /// Participant-wide nonce store used by every registered application.
    pub fn nonce_store(&self) -> &dyn DurableNonceStore {
        self.nonce_store.as_nonce_store()
    }

    /// Protocol-separated MuSig2 and threshold-DH store.
    pub fn protocol_store(&self) -> &dyn DurableProtocolStore {
        self.nonce_store.as_protocol_store()
    }

    /// Return the immutable application-neutral public root package.
    pub fn root_public_package(&self) -> &crate::RootPublicPackage {
        self.root.public()
    }

    /// Local participant identifier that owns this root share and nonce store.
    pub fn participant(&self) -> crate::MemberId {
        self.root.participant()
    }

    /// Register a reviewed application adapter exactly once.
    pub fn register_application(
        &mut self,
        adapter: impl ApplicationAuthorization + 'static,
    ) -> Result<DerivedPublicPackage, Error> {
        let registration = adapter.registration();
        if self.applications.contains_key(&registration.id()) {
            return Err(Error::Application(
                "application identifier is already registered".to_string(),
            ));
        }
        let derived = self.root.derive_application(registration)?;
        let public = derived.public_boundary;
        self.applications.insert(
            registration.id(),
            RegisteredApplication {
                adapter: Box::new(adapter),
                public: public.clone(),
            },
        );
        Ok(public)
    }

    /// Return the derived public package for a registered application.
    pub fn public_package(
        &self,
        application_id: ApplicationId,
    ) -> Result<&DerivedPublicPackage, Error> {
        self.applications
            .get(&application_id)
            .map(|application| &application.public)
            .ok_or_else(|| Error::Application("application is not registered".to_string()))
    }

    /// Burn every nonterminal record during process restart recovery.
    pub fn recover_after_restart(&self) -> Result<(), Error> {
        for record in self.nonce_store.nonterminal_records()? {
            self.burn_record(&record, NonceBurnReason::RestartRecovery)?;
        }
        for record in self.nonce_store.nonterminal_virtual_musig_records()? {
            match record.lifecycle() {
                VirtualMusigLifecycle::ShareProduced { binding } => {
                    let consumed = record.transition(
                        VirtualMusigLifecycle::Consumed { binding: *binding },
                        false,
                        record.cached_partial().cloned(),
                    )?;
                    self.nonce_store
                        .compare_and_swap_virtual_musig(&record, consumed)?;
                }
                _ => self.burn_virtual_musig_record(&record, NonceBurnReason::RestartRecovery)?,
            }
        }
        for record in self.nonce_store.nonterminal_threshold_dh_records()? {
            let burned = record.transition(
                ThresholdDhLifecycle::Burned {
                    reason: NonceBurnReason::RestartRecovery,
                },
                None,
            )?;
            self.nonce_store
                .compare_and_swap_threshold_dh(&record, burned)?;
        }
        Ok(())
    }

    fn validate_session_membership(
        &self,
        context: &SigningSessionContext,
        derivation: &SigningDerivation,
        require_plain_mode: bool,
        invalid_message: &str,
    ) -> Result<ApplicationRegistration, Error> {
        let registration = context.registration();
        let application = self
            .applications
            .get(&registration.id())
            .ok_or_else(|| Error::Application("application is not registered".to_string()))?;
        if application.adapter.registration() != registration
            || context.root_epoch() != self.root.public().epoch()
            || context.derivation_binding() != derivation.binding()
            || (require_plain_mode && derivation.signature_mode() != SignatureMode::Plain)
            || context.signer_set().len() < usize::from(self.root.public().threshold())
            || !context.signer_set().contains(&self.root.participant())
            || context
                .signer_set()
                .iter()
                .any(|member| !self.root.public().verifying_shares().contains_key(member))
        {
            return Err(Error::InvalidSigningSession(invalid_message.to_string()));
        }
        Ok(registration)
    }

    fn authorize_for_session(
        &self,
        request: &AuthorizationRequest,
        context: &SigningSessionContext,
        expected_derivation: &SigningDerivation,
        expected_protocol: Option<CustodyProtocol>,
        epoch_mismatch_is_wrong_session: bool,
    ) -> Result<
        (
            &RegisteredApplication,
            ApplicationRegistration,
            AuthorizedSigningRequest,
        ),
        Error,
    > {
        let application = self
            .applications
            .get(&request.application_id())
            .ok_or_else(|| Error::Application("application is not registered".to_string()))?;
        let registration = application.adapter.registration();
        if request.application_key_epoch() != registration.key_epoch()
            || request.derivation_version() != registration.derivation_version()
        {
            return if epoch_mismatch_is_wrong_session {
                Err(Error::WrongSession)
            } else {
                Err(Error::Application(
                    "request uses another application key epoch or derivation version".to_string(),
                ))
            };
        }
        if context.registration() != registration
            || context.session_id() != request.session_id()
            || expected_protocol.is_some_and(|protocol| context.protocol() != protocol)
        {
            return Err(Error::WrongSession);
        }
        let authorized = application.adapter.authorize(request)?;
        if authorized.derivation() != expected_derivation
            || authorized.message() != context.message_commitment()
        {
            return Err(Error::WrongSession);
        }
        Ok((application, registration, authorized))
    }

    fn burn_record(&self, record: &NonceRecord, reason: NonceBurnReason) -> Result<(), Error> {
        if record.lifecycle().is_terminal() {
            return Ok(());
        }
        let burned = record.transition(NonceLifecycle::Burned { reason }, false, None)?;
        self.nonce_store.compare_and_swap(record, burned)
    }

    fn burn_virtual_musig_record(
        &self,
        record: &VirtualMusigRecord,
        reason: NonceBurnReason,
    ) -> Result<(), Error> {
        if record.lifecycle().is_terminal() {
            return Ok(());
        }
        let burned = record.transition(VirtualMusigLifecycle::Burned { reason }, false, None)?;
        self.nonce_store
            .compare_and_swap_virtual_musig(record, burned)
    }
}

fn secret_aad(
    domain: &[u8; 8],
    context: &SigningSessionContext,
    nonce_id_bytes: [u8; 32],
    participant: crate::MemberId,
) -> Vec<u8> {
    let mut aad = Vec::with_capacity(8 + 32 + 32 + 32 + 2);
    aad.extend_from_slice(domain);
    aad.extend_from_slice(&context.slot_id().to_bytes());
    aad.extend_from_slice(&context.session_id().to_bytes());
    aad.extend_from_slice(&nonce_id_bytes);
    aad.extend_from_slice(&participant.get().to_be_bytes());
    aad
}

/// Canonical hash of the exact session, message, signer set, and commitments.
pub fn signing_package_hash(
    session_id: SigningSessionId,
    message: &[u8; 32],
    set: &NonceCommitmentSet,
) -> Result<[u8; 32], Error> {
    let mut hasher = Sha256::new();
    hasher.update(b"cdk/frost/signing-package/v1");
    hasher.update(session_id.to_bytes());
    hasher.update(message);
    hasher.update((set.commitments().len() as u16).to_be_bytes());
    for commitment in set.commitments().values() {
        let encoded = commitment.encode();
        hasher.update((encoded.len() as u16).to_be_bytes());
        hasher.update(encoded);
    }
    Ok(hasher.finalize().into())
}

fn validate_commitment_set(
    set: &NonceCommitmentSet,
    root_epoch: crate::RootKeyEpoch,
    registration: ApplicationRegistration,
    session_id: SigningSessionId,
    derivation_binding: [u8; 32],
    threshold: u16,
) -> Result<(), Error> {
    if set.commitments().len() < usize::from(threshold) {
        return Err(Error::InsufficientThreshold {
            required: threshold,
            provided: set.commitments().len(),
        });
    }
    for commitment in set.commitments().values() {
        if commitment.root_epoch != root_epoch
            || commitment.registration != registration
            || commitment.session_id != session_id
            || commitment.derivation_binding != derivation_binding
        {
            return Err(Error::WrongSession);
        }
        if commitment.commitments.len() > MAX_COMMITMENT_BYTES {
            return Err(Error::OversizedInput {
                kind: "nonce commitment",
                max: MAX_COMMITMENT_BYTES,
            });
        }
        if !commitment.has_valid_nonce_id() {
            return Err(Error::InvalidCommitment(
                "nonce identifier does not match its commitment".to_string(),
            ));
        }
        frost::round1::SigningCommitments::deserialize(&commitment.commitments)
            .map_err(|err| Error::InvalidCommitment(err.to_string()))?;
    }
    Ok(())
}

fn signing_package(
    set: &NonceCommitmentSet,
    message: &[u8; 32],
) -> Result<frost::SigningPackage, Error> {
    let mut commitments = BTreeMap::new();
    for (member, commitment) in set.commitments() {
        let parsed = frost::round1::SigningCommitments::deserialize(&commitment.commitments)
            .map_err(|err| Error::InvalidCommitment(err.to_string()))?;
        commitments.insert(identifier(*member)?, parsed);
    }
    Ok(frost::SigningPackage::new(commitments, message))
}
