//! Virtual MuSig2 participant-local nonce and partial signing operations.

use frost_secp256k1_tr::rand_core::{CryptoRng, RngCore};

use super::{secret_aad, ParticipantKeyManager};
use crate::canonical::derive_signing_public;
use crate::nonce::{CustodyProtocol, NonceBurnReason, SigningSessionContext};
use crate::protocol::{VirtualMusigLifecycle, VirtualMusigRecord, VirtualMusigReservation};
use crate::types::{AuthorizationRequest, SignatureMode, SigningDerivation, SigningSessionId};
use crate::virtual_musig::{
    self, VirtualMusigNonceCommitment, VirtualMusigNonceCommitmentSet, VirtualMusigNonceId,
    VirtualMusigPartialShare, VirtualMusigTranscript,
};
use crate::{sealed, Error};

const VIRTUAL_MUSIG_SECRET_AAD_DOMAIN: &[u8; 8] = b"CDKFMUS1";

impl ParticipantKeyManager {
    /// Generate, seal, and durably reserve a virtual MuSig2 nonce before
    /// returning its public two-column commitment.
    pub fn commit_virtual_musig_nonce<R>(
        &mut self,
        context: &SigningSessionContext,
        derivation: SigningDerivation,
        rng: &mut R,
    ) -> Result<VirtualMusigNonceCommitment, Error>
    where
        R: CryptoRng + RngCore,
    {
        if context.protocol() != CustodyProtocol::VirtualMusig2 {
            return Err(Error::InvalidSigningSession(
                "virtual MuSig2 requires its protocol namespace".to_string(),
            ));
        }
        self.validate_session_membership(
            context,
            &derivation,
            true,
            "virtual MuSig2 session does not match the root, application, or signer set",
        )?;
        self.nonce_store.activate_virtual_musig_attempt(context)?;
        let (secret_nonce, public_nonce) = virtual_musig::create_nonce(rng)?;
        let commitment =
            VirtualMusigNonceCommitment::new(context, self.root.participant(), public_nonce)?;
        let encrypted_nonce = sealed::seal(
            &self.nonce_encryption_key,
            &secret_aad(
                VIRTUAL_MUSIG_SECRET_AAD_DOMAIN,
                context,
                commitment.nonce_id().to_bytes(),
                self.root.participant(),
            ),
            secret_nonce.as_ref(),
            rng,
        )?;
        let generated = VirtualMusigRecord::generated(
            context.clone(),
            derivation,
            commitment.clone(),
            encrypted_nonce,
        );
        match self.nonce_store.reserve_virtual_musig(generated.clone())? {
            VirtualMusigReservation::Existing(existing) => {
                if existing.context() != context
                    || existing.derivation() != generated.derivation()
                    || !matches!(
                        existing.lifecycle(),
                        VirtualMusigLifecycle::CommitmentSent
                            | VirtualMusigLifecycle::ShareProduced { .. }
                            | VirtualMusigLifecycle::Consumed { .. }
                    )
                {
                    return Err(Error::InvalidCommitment(
                        "virtual MuSig2 session exists in a non-retryable state".to_string(),
                    ));
                }
                Ok(existing.commitment().clone())
            }
            VirtualMusigReservation::Inserted => {
                let reserved = generated.transition(VirtualMusigLifecycle::Reserved, true, None)?;
                self.nonce_store
                    .compare_and_swap_virtual_musig(&generated, reserved.clone())?;
                let sent =
                    reserved.transition(VirtualMusigLifecycle::CommitmentSent, true, None)?;
                self.nonce_store
                    .compare_and_swap_virtual_musig(&reserved, sent)?;
                Ok(commitment)
            }
        }
    }

    /// Authorize and consume one virtual MuSig2 nonce, returning a verified
    /// participant partial for the exact finalized outer transcript.
    pub fn virtual_musig_partial(
        &mut self,
        nonce_id: VirtualMusigNonceId,
        authorization: &AuthorizationRequest,
        commitment_set: &VirtualMusigNonceCommitmentSet,
        transcript: &VirtualMusigTranscript,
    ) -> Result<VirtualMusigPartialShare, Error> {
        let record = self
            .nonce_store
            .load_virtual_musig_nonce(nonce_id)?
            .ok_or_else(|| {
                Error::InvalidCommitment("virtual MuSig2 nonce is unknown".to_string())
            })?;
        let validated = (|| {
            if transcript.session_id() != record.context().session_id() {
                return Err(Error::WrongSession);
            }
            let (application, registration, authorized) = self.authorize_for_session(
                authorization,
                record.context(),
                record.derivation(),
                Some(CustodyProtocol::VirtualMusig2),
                true,
            )?;
            if authorized.message() != transcript.message() {
                return Err(Error::WrongSession);
            }
            let target = derive_signing_public(&application.public, record.derivation())?;
            if target.signature_mode() != SignatureMode::Plain
                || target.output_group_key() != transcript.user_pubkey()
            {
                return Err(Error::WrongSession);
            }
            let commitment_signers = commitment_set
                .commitments()
                .keys()
                .copied()
                .collect::<Vec<_>>();
            if commitment_signers != record.context().signer_set()
                || commitment_set.aggregate_public_nonce()? != transcript.user_public_nonce()
            {
                return Err(Error::InvalidCommitment(
                    "virtual MuSig2 commitment set differs from the accepted session".to_string(),
                ));
            }
            let own = commitment_set
                .commitments()
                .get(&self.root.participant())
                .ok_or_else(|| {
                    Error::InvalidCommitment(
                        "local participant is absent from virtual MuSig2 set".to_string(),
                    )
                })?;
            if own != record.commitment() {
                return Err(Error::InvalidCommitment(
                    "coordinator supplied another local virtual MuSig2 nonce".to_string(),
                ));
            }
            Ok((registration, target, transcript.binding()))
        })();
        let (registration, target, transcript_binding) = match validated {
            Ok(validated) => validated,
            Err(error) => {
                self.burn_virtual_musig_record(&record, NonceBurnReason::InvalidPackage)?;
                return Err(error);
            }
        };

        match record.lifecycle() {
            VirtualMusigLifecycle::Consumed { binding }
            | VirtualMusigLifecycle::ShareProduced { binding }
                if binding == &transcript_binding =>
            {
                let partial = record.cached_partial().cloned().ok_or_else(|| {
                    Error::InvalidCommitment(
                        "virtual MuSig2 retry metadata is unavailable".to_string(),
                    )
                })?;
                virtual_musig::verify_partial_share(
                    &target,
                    record.context().signer_set(),
                    record.commitment(),
                    transcript,
                    &partial,
                )?;
                if matches!(
                    record.lifecycle(),
                    VirtualMusigLifecycle::ShareProduced { .. }
                ) {
                    let consumed = record.transition(
                        VirtualMusigLifecycle::Consumed {
                            binding: transcript_binding,
                        },
                        false,
                        Some(partial.clone()),
                    )?;
                    self.nonce_store
                        .compare_and_swap_virtual_musig(&record, consumed)?;
                }
                return Ok(partial);
            }
            VirtualMusigLifecycle::CommitmentSent => {}
            _ => {
                return Err(Error::InvalidCommitment(
                    "virtual MuSig2 nonce is not available for partial signing".to_string(),
                ));
            }
        }

        let secret_nonce = (|| {
            let encrypted = record.encrypted_nonce().ok_or_else(|| {
                Error::InvalidCommitment("virtual MuSig2 nonce secret is unavailable".to_string())
            })?;
            let plaintext = sealed::open(
                &self.nonce_encryption_key,
                &secret_aad(
                    VIRTUAL_MUSIG_SECRET_AAD_DOMAIN,
                    record.context(),
                    nonce_id.to_bytes(),
                    self.root.participant(),
                ),
                encrypted,
            )?;
            plaintext.as_slice().try_into().map_err(|_| {
                Error::InvalidCommitment("virtual MuSig2 nonce is not 64 bytes".to_string())
            })
        })();
        let secret_nonce: [u8; 64] = match secret_nonce {
            Ok(secret) => secret,
            Err(error) => {
                self.burn_virtual_musig_record(&record, NonceBurnReason::InternalFailure)?;
                return Err(error);
            }
        };
        let signing = record.transition(
            VirtualMusigLifecycle::Signing {
                binding: transcript_binding,
            },
            false,
            None,
        )?;
        self.nonce_store
            .compare_and_swap_virtual_musig(&record, signing.clone())?;
        let partial = match (|| {
            let derived = self
                .root
                .derive_signing_target(registration, signing.derivation())?;
            virtual_musig::create_partial_share(
                self.root.participant(),
                derived.signing_share_bytes()?,
                &target,
                signing.context().signer_set(),
                &secret_nonce,
                signing.commitment(),
                transcript,
            )
        })() {
            Ok(partial) => partial,
            Err(error) => {
                self.burn_virtual_musig_record(&signing, NonceBurnReason::InternalFailure)?;
                return Err(error);
            }
        };
        let produced = signing.transition(
            VirtualMusigLifecycle::ShareProduced {
                binding: transcript_binding,
            },
            false,
            Some(partial.clone()),
        )?;
        self.nonce_store
            .compare_and_swap_virtual_musig(&signing, produced.clone())?;
        let consumed = produced.transition(
            VirtualMusigLifecycle::Consumed {
                binding: transcript_binding,
            },
            false,
            Some(partial.clone()),
        )?;
        self.nonce_store
            .compare_and_swap_virtual_musig(&produced, consumed)?;
        Ok(partial)
    }

    /// Permanently burn a virtual MuSig2 attempt by exact protocol session.
    pub fn burn_virtual_musig_session(
        &self,
        session_id: SigningSessionId,
        reason: NonceBurnReason,
    ) -> Result<(), Error> {
        let Some(record) = self.nonce_store.load_virtual_musig_session(session_id)? else {
            return Ok(());
        };
        self.burn_virtual_musig_record(&record, reason)
    }
}
