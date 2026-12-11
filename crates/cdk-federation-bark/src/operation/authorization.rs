//! Participant custody authorization references and compact FROST payloads.

use bitcoin::secp256k1::PublicKey;
use bitcoin::Network;
use cdk_common::federation::canonical::{append_hash_bytes, canonical_json_bytes};
use cdk_common::federation::{
    FederationConfig, FederationError, FederationFrostApplicationId, FederationId,
    FederationJournalEntry, FederationOperationId, FederationOperationStatus, MemberId, Result,
};
use serde::{Deserialize, Serialize};

use super::{
    domain_hash, ensure_count, ensure_members_sorted_unique,
    federation_bark_custody_transcript_hash, invalid_bark, validate_federation_bark_operation,
    FederationBarkActionId, FederationBarkDigest, FederationBarkOperation,
    FederationBarkOperationKind, FederationBarkSemanticPhase, FederationBarkVtxoLocator,
    BARK_AUTHORIZATION_HASH_DOMAIN, BARK_SESSION_ID_DOMAIN, BARK_SIGNING_SLOT_DOMAIN,
    FEDERATION_BARK_AUTHORIZATION_VERSION, FEDERATION_MAX_BARK_AUTHORIZATION_BYTES,
};

/// Custody protocol authorized by an accepted Bark operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederationBarkCustodyProtocol {
    /// Plain BIP340 threshold signature.
    Frost,
    /// Federation-produced virtual user MuSig2 partial signature.
    Musig2,
    /// Threshold Diffie-Hellman mailbox blinding contribution.
    ThresholdDh,
}

/// Complete typed reference authorizing one Bark custody protocol request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkAuthorizationReference {
    /// Authorization format.
    pub version: u16,
    /// Owning federation.
    pub federation_id: FederationId,
    /// Registered Bark application.
    pub application_id: FederationFrostApplicationId,
    /// Referenced reusable-root epoch.
    pub root_key_epoch: u64,
    /// Bark application key epoch.
    pub application_key_epoch: u64,
    /// Bark application derivation contract version.
    pub application_derivation_version: u16,
    /// Accepted operation authorizing this request.
    pub accepted_operation_id: FederationOperationId,
    /// Accepted journal position.
    pub accepted_operation_index: u64,
    /// Stable economic action lineage.
    pub action_id: FederationBarkActionId,
    /// Authorized semantic phase.
    pub phase: FederationBarkSemanticPhase,
    /// Object ordinal within the accepted operation.
    pub object_ordinal: u32,
    /// Family-level accepted operation kind.
    pub operation_kind: FederationBarkOperationKind,
    /// Exact accepted plan or result commitment.
    pub plan_or_result_hash: FederationBarkDigest,
    /// Exact VTXO custody locator.
    pub locator: FederationBarkVtxoLocator,
    /// Disjoint custody protocol namespace.
    pub protocol: FederationBarkCustodyProtocol,
    /// Exact message or protocol transcript commitment.
    pub transcript_hash: FederationBarkDigest,
    /// Accepted signer subset, sorted by member.
    pub signer_set: Vec<MemberId>,
    /// Accepted protocol attempt.
    pub attempt: u32,
    /// Immutable Bitcoin network.
    pub network: Network,
    /// Exact compressed public key of the pinned Ark server.
    #[serde(with = "cdk_common::federation::hex_serde::fixed_array")]
    pub ark_server_public_key: [u8; 33],
}

impl FederationBarkAuthorizationReference {
    /// Validate stable fields, ordering, and the 16 KiB authorization limit.
    pub fn validate(&self) -> Result<()> {
        if self.version != FEDERATION_BARK_AUTHORIZATION_VERSION
            || self.root_key_epoch == 0
            || self.application_key_epoch == 0
            || self.application_derivation_version == 0
            || self.attempt == 0
        {
            return Err(invalid_bark(
                "unsupported Bark authorization version or epoch",
            ));
        }
        self.locator.validate()?;
        PublicKey::from_slice(&self.ark_server_public_key)
            .map_err(|_| invalid_bark("Bark authorization Ark server key is invalid"))?;
        ensure_count(
            "Bark authorization signer set",
            self.signer_set.len(),
            false,
        )?;
        ensure_members_sorted_unique(&self.signer_set)?;
        if !authorization_kind_matches_phase(self.operation_kind, self.phase) {
            return Err(invalid_bark(
                "Bark authorization operation kind and phase are incompatible",
            ));
        }
        let actual = self.canonical_bytes()?.len();
        if actual > FEDERATION_MAX_BARK_AUTHORIZATION_BYTES {
            return Err(FederationError::TooLarge {
                kind: "Bark authorization",
                actual,
                max: FEDERATION_MAX_BARK_AUTHORIZATION_BYTES,
            });
        }
        Ok(())
    }

    /// Validate the accepted journal and public-configuration portion of custody authorization.
    ///
    /// The Bark SQL projection must additionally reconstruct the referenced
    /// VTXO locator and exact message/transcript before a participant releases
    /// cryptographic material. This method intentionally performs no database
    /// or network access.
    pub fn validate_accepted_operation(
        &self,
        config: &FederationConfig,
        entry: &FederationJournalEntry,
    ) -> Result<()> {
        self.validate()?;
        entry.envelope.verify_authorization(config)?;
        if entry.status() != FederationOperationStatus::Applied {
            return Err(invalid_bark(
                "Bark custody authorization requires an applied operation",
            ));
        }
        if self.federation_id != config.federation_id
            || self.accepted_operation_id != entry.operation_id
            || self.accepted_operation_index != entry.index
        {
            return Err(invalid_bark(
                "Bark authorization references a different accepted operation",
            ));
        }
        let application = crate::federation_bark_application(config)?
            .ok_or_else(|| invalid_bark("accepted Bark application is missing"))?;
        if self.application_id != application.application_id()
            || self.root_key_epoch != application.root_key_epoch()
            || self.application_key_epoch != application.application_key_epoch()
            || self.application_derivation_version != application.derivation_version()
            || self.network != application.network()
            || self.ark_server_public_key != application.ark_server_public_key()
        {
            return Err(invalid_bark(
                "Bark authorization application scope differs from public config",
            ));
        }
        let operation = validate_federation_bark_operation(&entry.envelope.operation)?;
        if self.action_id != operation.action_id()
            || self.operation_kind != operation.kind()
            || self.phase != operation.phase()
            || self.plan_or_result_hash != operation.commitment()?
        {
            return Err(invalid_bark(
                "Bark authorization differs from the accepted operation",
            ));
        }
        let (accepted_signers, accepted_attempt) = match &operation {
            FederationBarkOperation::ActionPlan(plan) => (&plan.signer_set, plan.attempt),
            FederationBarkOperation::ActionTransition(transition)
                if !transition.signer_set.is_empty() =>
            {
                (&transition.signer_set, transition.attempt)
            }
            FederationBarkOperation::ReceiveIntent(_)
            | FederationBarkOperation::ReceivePrepared(_)
            | FederationBarkOperation::ActionTransition(_)
            | FederationBarkOperation::MemberObservation(_)
            | FederationBarkOperation::EvidenceCertificate(_) => {
                return Err(invalid_bark(
                    "accepted operation does not authorize a custody signer set",
                ));
            }
        };
        if &self.signer_set != accepted_signers || self.attempt != accepted_attempt {
            return Err(invalid_bark(
                "Bark authorization signer set or attempt differs from accepted state",
            ));
        }
        if self.signer_set.len() < usize::from(application.threshold())
            || self
                .signer_set
                .iter()
                .any(|member| !config.members.contains_key(member))
        {
            return Err(invalid_bark(
                "Bark authorization signer set cannot satisfy the accepted application",
            ));
        }
        Ok(())
    }

    /// Return sorted-key canonical JSON bytes.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        canonical_json_bytes(self)
    }

    /// Commit to every authorization field.
    pub fn commitment(&self) -> Result<FederationBarkDigest> {
        domain_hash(BARK_AUTHORIZATION_HASH_DOMAIN, &self.canonical_bytes()?)
    }

    /// Derive the stable session slot, excluding signer set and attempt.
    pub fn signing_slot(&self) -> Result<FederationBarkDigest> {
        #[derive(Serialize)]
        struct SigningSlot {
            version: u16,
            federation_id: FederationId,
            application_id: FederationFrostApplicationId,
            root_key_epoch: u64,
            application_key_epoch: u64,
            application_derivation_version: u16,
            accepted_operation_id: FederationOperationId,
            accepted_operation_index: u64,
            action_id: FederationBarkActionId,
            phase: FederationBarkSemanticPhase,
            object_ordinal: u32,
            operation_kind: FederationBarkOperationKind,
            plan_or_result_hash: FederationBarkDigest,
            locator: FederationBarkVtxoLocator,
            protocol: FederationBarkCustodyProtocol,
            transcript_hash: FederationBarkDigest,
            network: Network,
            #[serde(with = "cdk_common::federation::hex_serde::fixed_array")]
            ark_server_public_key: [u8; 33],
        }

        self.validate()?;
        let slot = SigningSlot {
            version: self.version,
            federation_id: self.federation_id,
            application_id: self.application_id,
            root_key_epoch: self.root_key_epoch,
            application_key_epoch: self.application_key_epoch,
            application_derivation_version: self.application_derivation_version,
            accepted_operation_id: self.accepted_operation_id,
            accepted_operation_index: self.accepted_operation_index,
            action_id: self.action_id,
            phase: self.phase,
            object_ordinal: self.object_ordinal,
            operation_kind: self.operation_kind,
            plan_or_result_hash: self.plan_or_result_hash,
            locator: self.locator,
            protocol: self.protocol,
            transcript_hash: self.transcript_hash,
            network: self.network,
            ark_server_public_key: self.ark_server_public_key,
        };
        domain_hash(BARK_SIGNING_SLOT_DOMAIN, &canonical_json_bytes(&slot)?)
    }

    /// Derive the full protocol session ID, including attempt and signer set.
    pub fn session_id(&self) -> Result<FederationBarkDigest> {
        self.validate()?;
        let mut transcript = Vec::new();
        append_hash_bytes(&mut transcript, &self.signing_slot()?.to_bytes());
        append_hash_bytes(&mut transcript, &self.attempt.to_be_bytes());
        for member in &self.signer_set {
            append_hash_bytes(&mut transcript, &member.get().to_be_bytes());
        }
        domain_hash(BARK_SESSION_ID_DOMAIN, &transcript)
    }
}

/// Complete application payload consumed by the Bark FROST registration.
///
/// The accepted-operation reference is revalidated against durable consensus
/// before this payload reaches the generic key manager. Keeping the exact
/// message and derivation in the payload lets the application adapter remain
/// deterministic while avoiding an unrestricted digest-signing boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkFrostAuthorization {
    /// Authorization payload format.
    pub version: u16,
    /// Accepted Bark operation and custody-object reference.
    pub reference: FederationBarkAuthorizationReference,
    /// Exact BIP340 message authorized by the accepted request.
    pub message: [u8; 32],
    /// Canonical [`cdk_frost::SigningDerivation`] wire bytes.
    pub signing_derivation: Vec<u8>,
    /// Exact bounded Bark request transcript independently checked by members.
    ///
    /// The participant authorization wire uses a compact CBOR byte string.
    #[serde(with = "cdk_common::federation::hex_serde::compact_bytes")]
    pub request_transcript: Vec<u8>,
}

impl FederationBarkFrostAuthorization {
    /// Construct a bounded authorization payload from reviewed inputs.
    pub fn new(
        reference: FederationBarkAuthorizationReference,
        message: [u8; 32],
        signing_derivation: &cdk_frost::SigningDerivation,
        request_transcript: Vec<u8>,
    ) -> Result<Self> {
        let value = Self {
            version: FEDERATION_BARK_AUTHORIZATION_VERSION,
            reference,
            message,
            signing_derivation: signing_derivation.encode(),
            request_transcript,
        };
        value.validate()?;
        Ok(value)
    }

    /// Validate the accepted reference, message, derivation, and size bound.
    pub fn validate(&self) -> Result<()> {
        if self.version != FEDERATION_BARK_AUTHORIZATION_VERSION || self.message == [0; 32] {
            return Err(invalid_bark(
                "unsupported Bark FROST authorization version or empty message",
            ));
        }
        self.reference.validate()?;
        if self.request_transcript.is_empty()
            || self.reference.transcript_hash != self.request_transcript_hash()?
        {
            return Err(invalid_bark(
                "Bark request transcript is empty or differs from its accepted reference",
            ));
        }
        let derivation = self.signing_derivation()?;
        if derivation.binding() == [0; 32] {
            return Err(invalid_bark("Bark signing derivation binding is empty"));
        }
        let actual = self.canonical_bytes()?.len();
        if actual > FEDERATION_MAX_BARK_AUTHORIZATION_BYTES {
            return Err(FederationError::TooLarge {
                kind: "Bark FROST authorization",
                actual,
                max: FEDERATION_MAX_BARK_AUTHORIZATION_BYTES,
            });
        }
        Ok(())
    }

    /// Decode and require the canonical compact participant wire format.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > FEDERATION_MAX_BARK_AUTHORIZATION_BYTES {
            return Err(invalid_bark("Bark FROST authorization exceeds its bound"));
        }
        let value: Self = ciborium::from_reader(bytes)
            .map_err(|_| invalid_bark("Bark FROST authorization does not decode"))?;
        value.validate()?;
        if value.canonical_bytes()? != bytes {
            return Err(invalid_bark(
                "Bark FROST authorization encoding is not canonical",
            ));
        }
        Ok(value)
    }

    /// Return canonical compact participant wire bytes.
    pub fn canonical_bytes(&self) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        ciborium::into_writer(self, &mut bytes)
            .map_err(|_| invalid_bark("Bark FROST authorization does not encode"))?;
        Ok(bytes)
    }

    /// Decode the exact signing derivation.
    pub fn signing_derivation(&self) -> Result<cdk_frost::SigningDerivation> {
        cdk_frost::SigningDerivation::decode(&self.signing_derivation)
            .map_err(|_| invalid_bark("Bark signing derivation is invalid"))
    }

    /// Commit to the exact Bark custody request transcript.
    pub fn request_transcript_hash(&self) -> Result<FederationBarkDigest> {
        federation_bark_custody_transcript_hash(&self.request_transcript)
    }
}

fn authorization_kind_matches_phase(
    kind: FederationBarkOperationKind,
    phase: FederationBarkSemanticPhase,
) -> bool {
    match kind {
        FederationBarkOperationKind::ReceiveIntent => {
            phase == FederationBarkSemanticPhase::ReceiveIntent
        }
        FederationBarkOperationKind::ReceivePrepared => {
            phase == FederationBarkSemanticPhase::ReceivePrepared
        }
        FederationBarkOperationKind::ActionPlan => matches!(
            phase,
            FederationBarkSemanticPhase::SendPlanned
                | FederationBarkSemanticPhase::ClaimPlanned
                | FederationBarkSemanticPhase::RevocationPlanned
                | FederationBarkSemanticPhase::RefreshPlanned
                | FederationBarkSemanticPhase::ExitPlanned
        ),
        FederationBarkOperationKind::ActionTransition => !matches!(
            phase,
            FederationBarkSemanticPhase::ReceiveIntent
                | FederationBarkSemanticPhase::ReceivePrepared
                | FederationBarkSemanticPhase::SendPlanned
                | FederationBarkSemanticPhase::ClaimPlanned
                | FederationBarkSemanticPhase::RevocationPlanned
                | FederationBarkSemanticPhase::RefreshPlanned
                | FederationBarkSemanticPhase::ExitPlanned
                | FederationBarkSemanticPhase::Observation
        ),
        FederationBarkOperationKind::MemberObservation => {
            phase == FederationBarkSemanticPhase::Observation
        }
        FederationBarkOperationKind::EvidenceCertificate => false,
    }
}
