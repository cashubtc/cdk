//! Verifiable threshold Diffie-Hellman operations and protocol compaction.

use frost_secp256k1_tr::rand_core::{CryptoRng, RngCore};

use super::ParticipantKeyManager;
use crate::canonical::derive_signing_public;
use crate::nonce::{CustodyProtocol, NonceBurnReason, SigningSessionContext};
use crate::protocol::{ThresholdDhLifecycle, ThresholdDhRecord, ThresholdDhReservation};
use crate::threshold_dh::{self, ThresholdDhRequest, ThresholdDhShare};
use crate::types::{AuthorizationRequest, SignatureMode, SigningDerivation, SigningSessionId};
use crate::Error;

impl ParticipantKeyManager {
    /// Authorize an exact threshold-DH request, cache its verified result, and
    /// return the identical result for safe retries.
    pub fn threshold_dh_share<R>(
        &mut self,
        context: &SigningSessionContext,
        derivation: SigningDerivation,
        authorization: &AuthorizationRequest,
        request: &ThresholdDhRequest,
        rng: &mut R,
    ) -> Result<ThresholdDhShare, Error>
    where
        R: CryptoRng + RngCore,
    {
        if context.protocol() != CustodyProtocol::ThresholdDh
            || request.session_id() != context.session_id()
            || context.derivation_binding() != derivation.binding()
            || context.message_commitment() != request.context()
            || derivation.signature_mode() != SignatureMode::Plain
            || context.root_epoch() != self.root.public().epoch()
            || context.signer_set().len() < usize::from(self.root.public().threshold())
            || !context.signer_set().contains(&self.root.participant())
        {
            return Err(Error::WrongSession);
        }
        let (application, registration, _) = self.authorize_for_session(
            authorization,
            context,
            &derivation,
            Some(CustodyProtocol::ThresholdDh),
            true,
        )?;
        let target = derive_signing_public(&application.public, &derivation)?;
        self.nonce_store.activate_threshold_dh_attempt(context)?;
        let pending =
            ThresholdDhRecord::pending(context.clone(), derivation.clone(), request.binding());
        match self.nonce_store.reserve_threshold_dh(pending.clone())? {
            ThresholdDhReservation::Existing(existing) => {
                if existing.context() != context
                    || existing.derivation() != &derivation
                    || existing.request_binding() != request.binding()
                {
                    return Err(Error::InvalidSigningSession(
                        "threshold-DH retry conflicts with the claimed session".to_string(),
                    ));
                }
                return match existing.lifecycle() {
                    ThresholdDhLifecycle::Completed => {
                        let result = existing.cached_result().cloned().ok_or_else(|| {
                            Error::NoncePersistence(
                                "threshold-DH completed result is unavailable".to_string(),
                            )
                        })?;
                        threshold_dh::verify_share(
                            &target,
                            context.signer_set(),
                            request,
                            &result,
                        )?;
                        Ok(result)
                    }
                    _ => Err(Error::InvalidSigningSession(
                        "threshold-DH session is pending or terminally burned".to_string(),
                    )),
                };
            }
            ThresholdDhReservation::Inserted => {}
        }
        let result = match (|| {
            let derived = self.root.derive_signing_target(registration, &derivation)?;
            threshold_dh::create_share(
                self.root.participant(),
                derived.signing_share_bytes()?,
                &target,
                context.signer_set(),
                request,
                rng,
            )
        })() {
            Ok(result) => result,
            Err(error) => {
                let burned = pending.transition(
                    ThresholdDhLifecycle::Burned {
                        reason: NonceBurnReason::InternalFailure,
                    },
                    None,
                )?;
                self.nonce_store
                    .compare_and_swap_threshold_dh(&pending, burned)?;
                return Err(error);
            }
        };
        let completed =
            pending.transition(ThresholdDhLifecycle::Completed, Some(result.clone()))?;
        self.nonce_store
            .compare_and_swap_threshold_dh(&pending, completed)?;
        Ok(result)
    }

    /// Compact protocol-specific terminal details while retaining permanent
    /// replay evidence.
    pub fn cleanup_terminal_protocols(&self, retain_detailed: usize) -> Result<usize, Error> {
        let virtual_count = self.nonce_store.compact_virtual_musig(retain_detailed)?;
        let dh_count = self.nonce_store.compact_threshold_dh(retain_detailed)?;
        virtual_count
            .checked_add(dh_count)
            .ok_or_else(|| Error::NoncePersistence("protocol cleanup count overflow".to_string()))
    }

    /// Permanently tombstone a pending threshold-DH attempt.
    pub fn burn_threshold_dh_session(
        &self,
        session_id: SigningSessionId,
        reason: NonceBurnReason,
    ) -> Result<(), Error> {
        let Some(record) = self.nonce_store.load_threshold_dh_session(session_id)? else {
            return Ok(());
        };
        if record.lifecycle().is_terminal() {
            return Ok(());
        }
        let burned = record.transition(ThresholdDhLifecycle::Burned { reason }, None)?;
        self.nonce_store
            .compare_and_swap_threshold_dh(&record, burned)
    }
}
