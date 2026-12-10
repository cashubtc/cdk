//! Dealer-free federation DKG private transport payloads.

use std::collections::BTreeMap;

use bitcoin::hashes::sha256::Hash as Sha256Hash;
use bitcoin::hashes::Hash;
use serde::{Deserialize, Serialize};

use super::super::{
    FederationConfig, FederationConfigDigest, FederationDkgCeremonyId, FederationDkgError,
    FederationDkgKeysetSpec, FederationDkgParticipantCommitment,
    FederationDkgParticipantCommitmentReveal, FederationDkgTranscriptHash,
    FederationDkgTranscriptSignature, FederationError, FederationId,
    FederationSetupAuthorizationHash, MemberConfigPrivate, MemberId, Result,
};
use super::{
    ensure_rest_federation, ensure_rest_version, FederationRestMessageKind,
    FEDERATION_REST_API_VERSION,
};
use crate::nuts::nut01::BlsSecretKeyShare;
use crate::Amount;

const FEDERATION_DKG_ACTIVATION_SIGNATURE_VERSION: &[u8] =
    b"cdk-federation-dkg-activation-signature-v2";

/// Signed peer readiness check for a dealer-free DKG ceremony.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationDkgReadinessRequest {
    /// Federation whose members are preparing the ceremony.
    pub federation_id: FederationId,
    /// Certified setup authorization required by every participant.
    pub setup_authorization: FederationSetupAuthorizationHash,
    /// Exact ceremony identifier configured by every participant.
    pub ceremony_id: FederationDkgCeremonyId,
    /// Exact aggregate keyset policy configured by every participant.
    pub keyset_spec: FederationDkgKeysetSpec,
}

impl FederationDkgReadinessRequest {
    /// Create a readiness probe for an exact ceremony and keyset policy.
    #[must_use]
    pub fn new(
        federation_id: FederationId,
        setup_authorization: FederationSetupAuthorizationHash,
        ceremony_id: FederationDkgCeremonyId,
        keyset_spec: FederationDkgKeysetSpec,
    ) -> Self {
        Self {
            federation_id,
            setup_authorization,
            ceremony_id,
            keyset_spec,
        }
    }

    /// Validate this probe against the receiver's configured ceremony.
    pub fn validate(
        &self,
        public_config: &FederationConfig,
        ceremony_id: FederationDkgCeremonyId,
        keyset_spec: &FederationDkgKeysetSpec,
    ) -> Result<()> {
        if self.federation_id != public_config.federation_id {
            return Err(FederationError::FederationIdMismatch {
                expected: public_config.federation_id,
                found: self.federation_id,
            });
        }
        if self.setup_authorization != public_config.setup_authorization {
            return Err(FederationDkgError::Transcript {
                reason: "DKG readiness setup authorization mismatch",
            }
            .into());
        }
        self.keyset_spec.validate_for_federation(public_config)?;
        if self.ceremony_id != ceremony_id {
            return Err(FederationDkgError::Transcript {
                reason: "DKG readiness ceremony ID does not match local configuration",
            }
            .into());
        }
        if &self.keyset_spec != keyset_spec {
            return Err(FederationDkgError::Transcript {
                reason: "DKG readiness keyset policy does not match local configuration",
            }
            .into());
        }

        Ok(())
    }
}

/// Signed request payload carrying one member's pre-reveal DKG commitment hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationDkgCommitmentRequest {
    /// DKG commitment being shared by the signed sender.
    pub commitment: FederationDkgParticipantCommitment,
}

impl FederationDkgCommitmentRequest {
    /// Create a DKG commitment transport request.
    #[must_use]
    pub fn new(commitment: FederationDkgParticipantCommitment) -> Self {
        Self { commitment }
    }

    /// Validate the commitment and ensure the signed sender owns the payload.
    pub fn validate_sender(
        &self,
        public_config: &FederationConfig,
        sender: MemberId,
    ) -> Result<()> {
        self.commitment.validate_against_config(public_config)?;
        ensure_dkg_payload_sender(self.commitment.member_id, sender)
    }

    /// Validate the signed owner and bind this commitment to the active ceremony.
    pub fn validate_sender_for_ceremony(
        &self,
        public_config: &FederationConfig,
        sender: MemberId,
        ceremony_id: FederationDkgCeremonyId,
    ) -> Result<()> {
        ensure_dkg_payload_sender(self.commitment.member_id, sender)?;
        if self.commitment.ceremony_id != ceremony_id {
            return Err(FederationDkgError::Commitment {
                member_id: self.commitment.member_id,
                reason: "commitment belongs to another ceremony",
            }
            .into());
        }
        self.commitment.validate_against_config(public_config)
    }
}

/// Signed request payload revealing one member's DKG public commitments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationDkgRevealRequest {
    /// DKG reveal being shared by the signed sender.
    pub reveal: FederationDkgParticipantCommitmentReveal,
}

impl FederationDkgRevealRequest {
    /// Create a DKG reveal transport request.
    #[must_use]
    pub fn new(reveal: FederationDkgParticipantCommitmentReveal) -> Self {
        Self { reveal }
    }

    /// Validate the reveal and ensure the signed sender owns the payload.
    pub fn validate_sender(
        &self,
        public_config: &FederationConfig,
        sender: MemberId,
    ) -> Result<()> {
        self.reveal.validate_against_config(public_config)?;
        ensure_dkg_payload_sender(self.reveal.member_id, sender)
    }

    /// Validate the signed owner and exact active ceremony policy before ingestion.
    pub fn validate_sender_for_ceremony(
        &self,
        public_config: &FederationConfig,
        sender: MemberId,
        ceremony_id: FederationDkgCeremonyId,
        keyset_spec: &FederationDkgKeysetSpec,
    ) -> Result<()> {
        ensure_dkg_payload_sender(self.reveal.member_id, sender)?;
        if self.reveal.ceremony_id != ceremony_id {
            return Err(FederationDkgError::Commitment {
                member_id: self.reveal.member_id,
                reason: "reveal belongs to another ceremony",
            }
            .into());
        }
        if &self.reveal.keyset_spec != keyset_spec {
            return Err(FederationDkgError::Commitment {
                member_id: self.reveal.member_id,
                reason: "reveal keyset policy does not match the active ceremony",
            }
            .into());
        }
        if self.reveal.coefficient_commitments.len() != keyset_spec.amounts.len()
            || !self
                .reveal
                .coefficient_commitments
                .keys()
                .eq(keyset_spec.amounts.iter())
        {
            return Err(FederationDkgError::Commitment {
                member_id: self.reveal.member_id,
                reason: "reveal amount set does not match the active ceremony",
            }
            .into());
        }
        self.reveal.validate_against_config(public_config)
    }
}

/// Signed request payload carrying one participant's private DKG contributions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationDkgSecretShareRequest {
    /// Federation whose DKG round this contribution belongs to.
    pub federation_id: FederationId,
    /// Certified setup authorization for this private contribution.
    pub setup_authorization: FederationSetupAuthorizationHash,
    /// Unique DKG ceremony this private contribution belongs to.
    pub ceremony_id: FederationDkgCeremonyId,
    /// Participant that generated the secret-share contributions.
    pub sender: MemberId,
    /// Member that must receive and store these local secret contributions.
    pub receiver: MemberId,
    /// Secret contribution per amount, evaluated for `receiver`.
    pub secret_shares: BTreeMap<Amount, BlsSecretKeyShare>,
}

impl FederationDkgSecretShareRequest {
    /// Create a DKG secret-share contribution transport request.
    #[must_use]
    pub fn new(
        federation_id: FederationId,
        setup_authorization: FederationSetupAuthorizationHash,
        ceremony_id: FederationDkgCeremonyId,
        sender: MemberId,
        receiver: MemberId,
        secret_shares: BTreeMap<Amount, BlsSecretKeyShare>,
    ) -> Self {
        Self {
            federation_id,
            setup_authorization,
            ceremony_id,
            sender,
            receiver,
            secret_shares,
        }
    }

    /// Validate the contribution and bind it to the signed sender and receiver.
    pub fn validate_sender_receiver(
        &self,
        public_config: &FederationConfig,
        sender: MemberId,
        receiver: MemberId,
    ) -> Result<()> {
        if self.federation_id != public_config.federation_id {
            return Err(FederationError::FederationIdMismatch {
                expected: public_config.federation_id,
                found: self.federation_id,
            });
        }
        if self.setup_authorization != public_config.setup_authorization {
            return Err(FederationDkgError::Commitment {
                member_id: self.sender,
                reason: "secret contribution setup authorization mismatch",
            }
            .into());
        }
        public_config
            .member(self.sender)
            .ok_or(FederationError::MissingMember {
                member_id: self.sender,
            })?;
        public_config
            .member(self.receiver)
            .ok_or(FederationError::MissingMember {
                member_id: self.receiver,
            })?;
        ensure_dkg_payload_sender(self.sender, sender)?;
        if self.receiver != receiver {
            return Err(FederationError::RestReceiverMismatch {
                expected: receiver,
                found: self.receiver,
            });
        }
        if self.secret_shares.is_empty() {
            return Err(FederationDkgError::Commitment {
                member_id: self.sender,
                reason: "empty local secret contributions",
            }
            .into());
        }

        let signer_id = self.receiver.to_bls_signer_id();
        for (amount, secret_share) in &self.secret_shares {
            if secret_share.signer_id() != signer_id {
                return Err(FederationDkgError::CommitmentForAmount {
                    member_id: self.sender,
                    reason: "secret contribution signer mismatch",
                    amount: *amount,
                }
                .into());
            }
        }

        Ok(())
    }

    /// Validate the signed endpoints and exact active ceremony contribution shape.
    pub fn validate_sender_receiver_for_ceremony(
        &self,
        public_config: &FederationConfig,
        sender: MemberId,
        receiver: MemberId,
        ceremony_id: FederationDkgCeremonyId,
        keyset_spec: &FederationDkgKeysetSpec,
    ) -> Result<()> {
        ensure_dkg_payload_sender(self.sender, sender)?;
        if self.receiver != receiver {
            return Err(FederationError::RestReceiverMismatch {
                expected: receiver,
                found: self.receiver,
            });
        }
        if self.ceremony_id != ceremony_id {
            return Err(FederationDkgError::Commitment {
                member_id: self.sender,
                reason: "secret contribution belongs to another ceremony",
            }
            .into());
        }
        if self.secret_shares.len() != keyset_spec.amounts.len()
            || !self.secret_shares.keys().eq(keyset_spec.amounts.iter())
        {
            return Err(FederationDkgError::Commitment {
                member_id: self.sender,
                reason: "secret contribution amount set does not match the active ceremony",
            }
            .into());
        }
        self.validate_sender_receiver(public_config, sender, receiver)
    }
}

/// Signed request payload carrying one member's DKG/setup transcript signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationDkgTranscriptSignatureRequest {
    /// Federation whose transcript is being signed.
    pub federation_id: FederationId,
    /// Certified setup authorization for the signed transcript.
    pub setup_authorization: FederationSetupAuthorizationHash,
    /// Member that produced the transcript signature.
    pub signer: MemberId,
    /// Public setup transcript hash being signed.
    pub transcript_hash: FederationDkgTranscriptHash,
    /// Member identity signature over the transcript hash.
    pub signature: FederationDkgTranscriptSignature,
}

impl FederationDkgTranscriptSignatureRequest {
    /// Create a DKG transcript signature transport request.
    #[must_use]
    pub fn new(
        federation_id: FederationId,
        setup_authorization: FederationSetupAuthorizationHash,
        signer: MemberId,
        transcript_hash: FederationDkgTranscriptHash,
        signature: FederationDkgTranscriptSignature,
    ) -> Self {
        Self {
            federation_id,
            setup_authorization,
            signer,
            transcript_hash,
            signature,
        }
    }

    /// Validate the transcript signature and ensure the signed sender owns it.
    pub fn validate_sender(
        &self,
        public_config: &FederationConfig,
        sender: MemberId,
    ) -> Result<()> {
        if self.federation_id != public_config.federation_id {
            return Err(FederationError::FederationIdMismatch {
                expected: public_config.federation_id,
                found: self.federation_id,
            });
        }
        if self.setup_authorization != public_config.setup_authorization {
            return Err(FederationDkgError::Transcript {
                reason: "transcript signature setup authorization mismatch",
            }
            .into());
        }
        ensure_dkg_payload_sender(self.signer, sender)?;
        let member = public_config
            .member(self.signer)
            .ok_or(FederationError::MissingMember {
                member_id: self.signer,
            })?;
        self.signature.verify(self.transcript_hash, member)
    }
}

/// Signed confirmation that one member assembled the exact finalized DKG config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationDkgActivationRequest {
    /// Federation whose finalized configuration is being confirmed.
    pub federation_id: FederationId,
    /// Certified setup authorization confirmed by this member.
    pub setup_authorization: FederationSetupAuthorizationHash,
    /// Dealer-free ceremony that produced the finalized keyset.
    pub ceremony_id: FederationDkgCeremonyId,
    /// Member confirming readiness to activate.
    pub signer: MemberId,
    /// Complete public setup transcript hash confirmed by this member.
    pub transcript_hash: FederationDkgTranscriptHash,
    /// Digest of the complete finalized public federation config.
    pub final_config_digest: FederationConfigDigest,
    /// Identity signature over the domain-separated activation binding.
    pub signature: FederationDkgTranscriptSignature,
}

impl FederationDkgActivationRequest {
    /// Sign an activation confirmation after complete final config assembly.
    pub fn sign(
        ceremony_id: FederationDkgCeremonyId,
        final_public_config: &FederationConfig,
        private_config: &MemberConfigPrivate,
    ) -> Result<Self> {
        final_public_config.validate()?;
        Self::sign_for_validated_config(ceremony_id, final_public_config, private_config)
    }

    /// Sign after the caller has fully validated the finalized config.
    ///
    /// This avoids repeating threshold-key and transcript validation in DKG
    /// planner paths that have just assembled and validated the same immutable
    /// finalized config.
    pub fn sign_for_validated_config(
        ceremony_id: FederationDkgCeremonyId,
        final_public_config: &FederationConfig,
        private_config: &MemberConfigPrivate,
    ) -> Result<Self> {
        let mut setup_public_config = final_public_config.clone();
        setup_public_config.keysets.clear();
        setup_public_config.setup_transcript = None;
        setup_public_config.frost_wallet = None;
        let mut identity_config = private_config.clone();
        identity_config.keyset_secret_shares.clear();
        identity_config.setup_transcript_hash = None;
        identity_config.validate_against_public(&setup_public_config)?;
        let transcript = final_public_config.setup_transcript.as_ref().ok_or(
            FederationDkgError::Transcript {
                reason: "DKG activation requires a complete setup transcript",
            },
        )?;
        if !transcript
            .payload
            .ceremonies
            .iter()
            .any(|ceremony| ceremony.ceremony_id() == ceremony_id)
        {
            return Err(FederationDkgError::TranscriptCeremony {
                reason: "DKG activation ceremony is absent from the final transcript",
                ceremony_id,
            }
            .into());
        }
        let signer = private_config.member_id;
        let transcript_hash = transcript.transcript_hash;
        let final_config_digest = final_public_config.config_digest_for_validated_config()?;
        let signing_hash = dkg_activation_signing_hash(
            final_public_config.federation_id,
            ceremony_id,
            signer,
            transcript_hash,
            final_config_digest,
            final_public_config.setup_authorization,
        );
        let signature =
            FederationDkgTranscriptSignature::sign_no_aux_rand(signing_hash, private_config)?;
        Ok(Self {
            federation_id: final_public_config.federation_id,
            setup_authorization: final_public_config.setup_authorization,
            ceremony_id,
            signer,
            transcript_hash,
            final_config_digest,
            signature,
        })
    }

    /// Validate an activation confirmation against setup and finalized configs.
    pub fn validate_sender(
        &self,
        setup_public_config: &FederationConfig,
        final_public_config: &FederationConfig,
        sender: MemberId,
    ) -> Result<()> {
        setup_public_config.validate()?;
        final_public_config.validate()?;
        self.validate_sender_against_validated_configs(
            setup_public_config,
            final_public_config,
            sender,
        )
    }

    /// Validate after the caller has fully validated both federation configs.
    ///
    /// All activation binding and identity-signature checks remain mandatory;
    /// only repeated validation of the immutable configs is skipped.
    pub fn validate_sender_against_validated_configs(
        &self,
        setup_public_config: &FederationConfig,
        final_public_config: &FederationConfig,
        sender: MemberId,
    ) -> Result<()> {
        self.validate_signature_sender_against_validated_config(setup_public_config, sender)?;
        if self.federation_id != setup_public_config.federation_id
            || final_public_config.federation_id != setup_public_config.federation_id
        {
            return Err(FederationError::FederationIdMismatch {
                expected: setup_public_config.federation_id,
                found: self.federation_id,
            });
        }
        if self.setup_authorization != setup_public_config.setup_authorization
            || final_public_config.setup_authorization != setup_public_config.setup_authorization
        {
            return Err(FederationDkgError::Transcript {
                reason: "DKG activation setup authorization mismatch",
            }
            .into());
        }

        let mut expected_setup = final_public_config.clone();
        expected_setup.keysets.clear();
        expected_setup.setup_transcript = None;
        expected_setup.frost_wallet = None;
        if &expected_setup != setup_public_config {
            return Err(FederationDkgError::Transcript {
                reason: "DKG activation final config does not extend the setup config",
            }
            .into());
        }
        let transcript = final_public_config.setup_transcript.as_ref().ok_or(
            FederationDkgError::Transcript {
                reason: "DKG activation requires a complete setup transcript",
            },
        )?;
        if !transcript
            .payload
            .ceremonies
            .iter()
            .any(|ceremony| ceremony.ceremony_id() == self.ceremony_id)
        {
            return Err(FederationDkgError::TranscriptCeremony {
                reason: "DKG activation ceremony is absent from the final transcript",
                ceremony_id: self.ceremony_id,
            }
            .into());
        }
        if self.transcript_hash != transcript.transcript_hash {
            return Err(FederationDkgError::Transcript {
                reason: "DKG activation transcript hash mismatch",
            }
            .into());
        }
        let expected_digest = final_public_config.config_digest_for_validated_config()?;
        if self.final_config_digest != expected_digest {
            return Err(FederationError::FederationConfigDigestMismatch {
                member_id: self.signer,
                expected: expected_digest,
                found: self.final_config_digest,
            });
        }
        Ok(())
    }

    /// Validate the signed activation payload before final-config comparison.
    pub fn validate_signature_sender(
        &self,
        setup_public_config: &FederationConfig,
        sender: MemberId,
    ) -> Result<()> {
        setup_public_config.validate()?;
        self.validate_signature_sender_against_validated_config(setup_public_config, sender)
    }

    fn validate_signature_sender_against_validated_config(
        &self,
        setup_public_config: &FederationConfig,
        sender: MemberId,
    ) -> Result<()> {
        ensure_dkg_payload_sender(self.signer, sender)?;
        if self.federation_id != setup_public_config.federation_id {
            return Err(FederationError::FederationIdMismatch {
                expected: setup_public_config.federation_id,
                found: self.federation_id,
            });
        }
        if self.setup_authorization != setup_public_config.setup_authorization {
            return Err(FederationDkgError::Transcript {
                reason: "DKG activation setup authorization mismatch",
            }
            .into());
        }
        let member =
            setup_public_config
                .member(self.signer)
                .ok_or(FederationError::MissingMember {
                    member_id: self.signer,
                })?;
        self.signature.verify(
            dkg_activation_signing_hash(
                self.federation_id,
                self.ceremony_id,
                self.signer,
                self.transcript_hash,
                self.final_config_digest,
                self.setup_authorization,
            ),
            member,
        )
    }
}

pub(super) fn dkg_activation_signing_hash(
    federation_id: FederationId,
    ceremony_id: FederationDkgCeremonyId,
    signer: MemberId,
    transcript_hash: FederationDkgTranscriptHash,
    final_config_digest: FederationConfigDigest,
    setup_authorization: FederationSetupAuthorizationHash,
) -> FederationDkgTranscriptHash {
    let mut transcript = Vec::with_capacity(
        FEDERATION_DKG_ACTIVATION_SIGNATURE_VERSION.len() + 32 + 32 + 2 + 32 + 32 + 32,
    );
    transcript.extend_from_slice(FEDERATION_DKG_ACTIVATION_SIGNATURE_VERSION);
    transcript.extend_from_slice(&federation_id.to_bytes());
    transcript.extend_from_slice(&ceremony_id.to_bytes());
    transcript.extend_from_slice(&signer.get().to_be_bytes());
    transcript.extend_from_slice(&transcript_hash.to_bytes());
    transcript.extend_from_slice(&final_config_digest.to_bytes());
    transcript.extend_from_slice(&setup_authorization.to_bytes());
    FederationDkgTranscriptHash::from_bytes(Sha256Hash::hash(&transcript).to_byte_array())
}

/// Response acknowledging a validated DKG setup payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationDkgSetupResponse {
    /// Private REST payload version.
    pub version: u16,
    /// Federation that accepted the setup payload.
    pub federation_id: FederationId,
    /// Member that accepted the setup payload.
    pub receiver: MemberId,
    /// Request kind that was accepted.
    pub kind: FederationRestMessageKind,
    /// Member whose setup payload was accepted.
    pub accepted_member: MemberId,
}

impl FederationDkgSetupResponse {
    /// Create a DKG setup acknowledgement.
    #[must_use]
    pub fn new(
        federation_id: FederationId,
        receiver: MemberId,
        kind: FederationRestMessageKind,
        accepted_member: MemberId,
    ) -> Self {
        Self {
            version: FEDERATION_REST_API_VERSION,
            federation_id,
            receiver,
            kind,
            accepted_member,
        }
    }

    /// Validate this acknowledgement against the request that produced it.
    pub fn validate(
        &self,
        federation_id: FederationId,
        receiver: MemberId,
        kind: FederationRestMessageKind,
        accepted_member: MemberId,
    ) -> Result<()> {
        ensure_rest_version(self.version)?;
        ensure_rest_federation(federation_id, self.federation_id)?;
        if self.receiver != receiver {
            return Err(FederationError::RestReceiverMismatch {
                expected: receiver,
                found: self.receiver,
            });
        }
        if self.kind != kind {
            return Err(FederationError::RestMessageKindMismatch {
                expected: kind,
                found: self.kind,
            });
        }
        if self.accepted_member != accepted_member {
            return Err(FederationDkgError::Commitment {
                member_id: accepted_member,
                reason: "acknowledged member mismatch",
            }
            .into());
        }

        Ok(())
    }
}

/// Aggregated invalid-operation alert counters exposed to federation operators.
fn ensure_dkg_payload_sender(payload_member: MemberId, sender: MemberId) -> Result<()> {
    if payload_member != sender {
        return Err(FederationDkgError::Commitment {
            member_id: payload_member,
            reason: "request sender mismatch",
        }
        .into());
    }

    Ok(())
}
