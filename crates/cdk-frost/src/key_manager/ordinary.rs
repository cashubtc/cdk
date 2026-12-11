//! Ordinary two-round FROST signing (single and batched) and aggregation.

use std::collections::{BTreeMap, BTreeSet};

use frost_secp256k1_tr as frost;
use frost_secp256k1_tr::rand_core::{CryptoRng, RngCore};

use super::{
    secret_aad, signing_package, signing_package_hash, validate_commitment_set,
    ParticipantKeyManager,
};
use crate::canonical::{
    apply_signature_mode_tweak, derive_signing_public, identifier, library_signing_public_package,
};
use crate::nonce::{
    CustodyProtocol, NonceBurnReason, NonceLifecycle, NonceRecord, NonceReservation,
    NonceTransitionChain, SigningSessionContext,
};
use crate::session::validate_retryable_existing_nonce;
use crate::types::{
    derive_nonce_id, AggregateSignature, ApplicationId, ApplicationRegistration,
    AuthorizationRequest, AuthorizedSigningRequest, DerivedPublicPackage,
    DerivedSigningPublicPackage, NonceCommitment, NonceCommitmentSet, NonceId, SignatureMode,
    SignatureShare, SigningDerivation, SigningSessionId, MAX_COMMITMENT_BYTES,
    MAX_SIGNING_BATCH_SIZE,
};
use crate::{sealed, Error};

const NONCE_SECRET_AAD_DOMAIN: &[u8; 8] = b"CDKFNON1";

struct ValidatedSignItem {
    registration: ApplicationRegistration,
    authorized: AuthorizedSigningRequest,
    package_hash: [u8; 32],
}

enum SignItemPlan {
    Replay(SignatureShare),
    Sign(ValidatedSignItem),
}

impl ParticipantKeyManager {
    /// Generate and retain a single-use nonce pair, returning only its public
    /// commitment.
    pub fn commit_nonce<R>(
        &mut self,
        context: &SigningSessionContext,
        rng: &mut R,
    ) -> Result<NonceCommitment, Error>
    where
        R: CryptoRng + RngCore,
    {
        self.commit_nonce_for_derivation(context, SigningDerivation::application_key(), rng)
    }

    /// Generate a single-use nonce for one exact child derivation and final
    /// signature mode.
    pub fn commit_nonce_for_derivation<R>(
        &mut self,
        context: &SigningSessionContext,
        derivation: SigningDerivation,
        rng: &mut R,
    ) -> Result<NonceCommitment, Error>
    where
        R: CryptoRng + RngCore,
    {
        let registration = self.validate_session_membership(
            context,
            &derivation,
            false,
            "session does not match the root, application, derivation, threshold, or participant",
        )?;
        self.nonce_store.activate_attempt(context)?;
        let (generated, public) =
            self.generate_ordinary_nonce_record(context, registration, derivation, rng)?;
        match self.nonce_store.reserve(generated.clone())? {
            NonceReservation::Existing(existing) => {
                validate_retryable_existing_nonce(&existing, &generated)?;
                Ok(existing.commitment().clone())
            }
            NonceReservation::Inserted => {
                let reserved = generated.transition(NonceLifecycle::Reserved, true, None)?;
                self.nonce_store
                    .compare_and_swap(&generated, reserved.clone())?;
                let sent = reserved.transition(NonceLifecycle::CommitmentSent, true, None)?;
                self.nonce_store.compare_and_swap(&reserved, sent)?;
                Ok(public)
            }
        }
    }

    /// Generate and durably persist a unique single-use nonce for each input
    /// in a bounded batch using one atomic store write transaction.
    pub fn commit_nonces_batch<R>(
        &mut self,
        items: &[(&SigningSessionContext, SigningDerivation)],
        rng: &mut R,
    ) -> Result<Vec<NonceCommitment>, Error>
    where
        R: CryptoRng + RngCore,
    {
        if items.is_empty() {
            return Err(Error::InvalidSigningSession(
                "signing commitment batch cannot be empty".to_string(),
            ));
        }
        if items.len() > MAX_SIGNING_BATCH_SIZE {
            return Err(Error::OversizedInput {
                kind: "signing commitment batch",
                max: MAX_SIGNING_BATCH_SIZE,
            });
        }

        let mut seen_sessions = BTreeSet::new();
        let mut seen_slots = BTreeSet::new();
        let mut generated_records = Vec::with_capacity(items.len());
        let mut generated_commitments = Vec::with_capacity(items.len());

        for (context, derivation) in items {
            if context.protocol() != CustodyProtocol::OrdinaryFrost {
                return Err(Error::InvalidSigningSession(
                    "batch signing requires the ordinary FROST protocol".to_string(),
                ));
            }
            if !seen_sessions.insert(context.session_id()) || !seen_slots.insert(context.slot_id())
            {
                return Err(Error::InvalidSigningSession(
                    "duplicate signing session or slot in commitment batch".to_string(),
                ));
            }
            let registration = self.validate_session_membership(
                context,
                derivation,
                false,
                "session does not match the root, application, derivation, threshold, or participant",
            )?;
            let (generated, public) = self.generate_ordinary_nonce_record(
                context,
                registration,
                derivation.clone(),
                rng,
            )?;
            generated_records.push(generated);
            generated_commitments.push(public);
        }

        let reservations = self.nonce_store.commit_batch(generated_records)?;
        let commitments = generated_commitments
            .into_iter()
            .zip(reservations)
            .map(|(public, reservation)| match reservation {
                NonceReservation::Inserted => public,
                NonceReservation::Existing(existing) => existing.commitment().clone(),
            })
            .collect();
        Ok(commitments)
    }

    /// Authorize a request through its registered adapter, consume the local
    /// nonce, and produce one signature share.
    pub fn sign_share(
        &mut self,
        nonce_id: NonceId,
        request: &AuthorizationRequest,
        commitment_set: &NonceCommitmentSet,
    ) -> Result<SignatureShare, Error> {
        let record = self
            .nonce_store
            .load_nonce(nonce_id)?
            .ok_or_else(|| Error::InvalidCommitment("nonce is unknown".to_string()))?;
        let item = match self.validate_ordinary_sign_item(&record, request, commitment_set) {
            Ok(item) => item,
            Err(error) => {
                self.burn_record(&record, NonceBurnReason::InvalidPackage)?;
                return Err(error);
            }
        };

        match self.plan_ordinary_sign(&record, item)? {
            SignItemPlan::Replay(share) => Ok(share),
            SignItemPlan::Sign(validated) => {
                let nonces = match self.open_ordinary_nonces(&record, nonce_id) {
                    Ok(nonces) => nonces,
                    Err(error) => {
                        self.burn_record(&record, NonceBurnReason::InternalFailure)?;
                        return Err(error);
                    }
                };
                let package_hash = validated.package_hash;
                let signing = record.transition(
                    NonceLifecycle::Signing {
                        binding: package_hash,
                    },
                    false,
                    None,
                )?;
                if let Err(error) = self.nonce_store.compare_and_swap(&record, signing.clone()) {
                    if let Some(share) = self.try_replay_consumed_share(nonce_id, package_hash)? {
                        return Ok(share);
                    }
                    return Err(error);
                }

                let share = match self.compute_ordinary_share(
                    &signing,
                    &validated,
                    request.session_id(),
                    commitment_set,
                    &nonces,
                ) {
                    Ok(share) => share,
                    Err(error) => {
                        self.burn_record(&signing, NonceBurnReason::InternalFailure)?;
                        return Err(error);
                    }
                };
                let produced = signing.transition(
                    NonceLifecycle::ShareProduced {
                        binding: package_hash,
                    },
                    false,
                    Some(share.clone()),
                )?;
                self.nonce_store
                    .compare_and_swap(&signing, produced.clone())?;
                let consumed = produced.transition(
                    NonceLifecycle::Consumed {
                        binding: package_hash,
                    },
                    false,
                    Some(share.clone()),
                )?;
                self.nonce_store.compare_and_swap(&produced, consumed)?;
                Ok(share)
            }
        }
    }

    /// Authorize every input in a bounded batch, durably consume and burn every
    /// single-use nonce in one atomic store write transaction, and return the
    /// signature shares only after persistence succeeds.
    pub fn sign_shares_batch(
        &mut self,
        items: &[(NonceId, &AuthorizationRequest, &NonceCommitmentSet)],
    ) -> Result<Vec<SignatureShare>, Error> {
        if items.is_empty() {
            return Err(Error::InvalidSigningSession(
                "signing share batch cannot be empty".to_string(),
            ));
        }
        if items.len() > MAX_SIGNING_BATCH_SIZE {
            return Err(Error::OversizedInput {
                kind: "signing share batch",
                max: MAX_SIGNING_BATCH_SIZE,
            });
        }
        let mut seen_nonces = BTreeSet::new();
        let mut seen_sessions = BTreeSet::new();
        let mut nonce_ids = Vec::with_capacity(items.len());
        for (nonce_id, request, _) in items {
            if !seen_nonces.insert(*nonce_id) || !seen_sessions.insert(request.session_id()) {
                return Err(Error::InvalidSigningSession(
                    "duplicate nonce or signing session in share batch".to_string(),
                ));
            }
            nonce_ids.push(*nonce_id);
        }

        let loaded_results = self.nonce_store.load_nonces_batch(&nonce_ids)?;
        let mut records = Vec::with_capacity(items.len());
        let mut first_load_error: Option<Error> = None;
        for result in loaded_results {
            match result {
                Ok(Some(record)) => records.push(Some(record)),
                Ok(None) => {
                    first_load_error.get_or_insert_with(|| {
                        Error::InvalidCommitment("nonce is unknown".to_string())
                    });
                    records.push(None);
                }
                Err(error) => {
                    first_load_error.get_or_insert(error);
                    records.push(None);
                }
            }
        }
        if let Some(error) = first_load_error {
            self.burn_nonterminal_batch(records.iter().flatten(), NonceBurnReason::InvalidPackage)?;
            return Err(error);
        }
        let records = records
            .into_iter()
            .map(|record| {
                record.ok_or_else(|| Error::InvalidCommitment("nonce is unknown".to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?;

        // Phase 1: Validate every input BEFORE decrypting any secret nonce.
        let mut plans = Vec::with_capacity(items.len());
        let mut expected_package_hashes = Vec::with_capacity(items.len());
        let mut validation_error: Option<Error> = None;
        for ((_, request, commitment_set), record) in items.iter().zip(&records) {
            let planned = self
                .validate_ordinary_sign_item(record, request, commitment_set)
                .and_then(|item| {
                    let hash = item.package_hash;
                    self.plan_ordinary_sign(record, item)
                        .map(|plan| (plan, hash))
                });
            match planned {
                Ok((plan, package_hash)) => {
                    plans.push(plan);
                    expected_package_hashes.push(package_hash);
                }
                Err(error) => {
                    validation_error = Some(error);
                    break;
                }
            }
        }
        if let Some(error) = validation_error {
            self.burn_nonterminal_batch(records.iter(), NonceBurnReason::InvalidPackage)?;
            return Err(error);
        }

        // Pure idempotent replay of already-consumed shares requires no write.
        if plans
            .iter()
            .all(|plan| matches!(plan, SignItemPlan::Replay(_)))
        {
            return Ok(plans
                .into_iter()
                .map(|plan| match plan {
                    SignItemPlan::Replay(share) => share,
                    SignItemPlan::Sign(_) => unreachable!("all batch items are replays"),
                })
                .collect());
        }

        // Phase 2: Decrypt each nonterminal nonce, produce its share, and build
        // its validated lifecycle transition chain.
        let mut shares = Vec::with_capacity(items.len());
        let mut chains = Vec::with_capacity(items.len());
        let mut signing_error: Option<Error> = None;
        for (((nonce_id, request, commitment_set), record), plan) in
            items.iter().zip(&records).zip(plans)
        {
            match plan {
                SignItemPlan::Replay(share) => shares.push(share),
                SignItemPlan::Sign(validated) => {
                    let produced_item =
                        (|| -> Result<(SignatureShare, NonceTransitionChain), Error> {
                            let nonces = self.open_ordinary_nonces(record, *nonce_id)?;
                            let package_hash = validated.package_hash;
                            let signing = record.transition(
                                NonceLifecycle::Signing {
                                    binding: package_hash,
                                },
                                false,
                                None,
                            )?;
                            let share = self.compute_ordinary_share(
                                &signing,
                                &validated,
                                request.session_id(),
                                commitment_set,
                                &nonces,
                            )?;
                            let produced = signing.transition(
                                NonceLifecycle::ShareProduced {
                                    binding: package_hash,
                                },
                                false,
                                Some(share.clone()),
                            )?;
                            let consumed = produced.transition(
                                NonceLifecycle::Consumed {
                                    binding: package_hash,
                                },
                                false,
                                Some(share.clone()),
                            )?;
                            let chain = NonceTransitionChain::new(
                                record.clone(),
                                vec![signing, produced, consumed],
                            )?;
                            Ok((share, chain))
                        })();
                    match produced_item {
                        Ok((share, chain)) => {
                            shares.push(share);
                            chains.push(chain);
                        }
                        Err(error) => {
                            signing_error = Some(error);
                            break;
                        }
                    }
                }
            }
        }
        if let Some(error) = signing_error {
            self.burn_nonterminal_batch(records.iter(), NonceBurnReason::InternalFailure)?;
            return Err(error);
        }

        // Phase 3: Atomically persist every consumed nonce (with secrets erased)
        // in ONE durable write transaction BEFORE returning any signature share.
        if let Err(error) = self.nonce_store.apply_batch_transitions(chains) {
            if let Some(replayed) =
                self.try_replay_consumed_batch(&nonce_ids, &expected_package_hashes)
            {
                return Ok(replayed);
            }
            return Err(error);
        }

        Ok(shares)
    }

    /// Permanently burn one nonce after abort, timeout, ambiguity, or failover.
    pub fn burn_nonce(&self, nonce_id: NonceId, reason: NonceBurnReason) -> Result<(), Error> {
        let record = self
            .nonce_store
            .load_nonce(nonce_id)?
            .ok_or_else(|| Error::InvalidCommitment("nonce is unknown".to_string()))?;
        self.burn_record(&record, reason)
    }

    /// Permanently burn the nonce for one exact session, if it was generated.
    pub fn burn_session(
        &self,
        session_id: SigningSessionId,
        reason: NonceBurnReason,
    ) -> Result<(), Error> {
        let Some(record) = self.nonce_store.load_session(session_id)? else {
            return Ok(());
        };
        self.burn_record(&record, reason)
    }

    /// Permanently burn every nonterminal nonce for a batch of sessions in one
    /// atomic store write transaction.
    pub fn burn_sessions_batch(
        &self,
        session_ids: &[SigningSessionId],
        reason: NonceBurnReason,
    ) -> Result<(), Error> {
        self.nonce_store.burn_sessions_batch(session_ids, reason)
    }

    /// Compact old terminal detail while preserving replay tombstones.
    pub fn cleanup_terminal_nonces(&self, retain_detailed: usize) -> Result<usize, Error> {
        self.nonce_store.compact_terminal(retain_detailed)
    }

    /// Verify and aggregate shares for an already-authorized 32-byte message.
    ///
    /// This coordinator operation has no root share and cannot create missing
    /// participant shares.
    pub fn aggregate(
        public: &DerivedPublicPackage,
        session_id: SigningSessionId,
        message: &[u8; 32],
        commitment_set: &NonceCommitmentSet,
        shares: impl IntoIterator<Item = SignatureShare>,
    ) -> Result<AggregateSignature, Error> {
        Self::aggregate_for_derivation(
            public,
            &SigningDerivation::application_key(),
            session_id,
            message,
            commitment_set,
            shares,
        )
    }

    /// Verify and aggregate shares for one exact derived signing target.
    pub fn aggregate_for_derivation(
        public: &DerivedPublicPackage,
        derivation: &SigningDerivation,
        session_id: SigningSessionId,
        message: &[u8; 32],
        commitment_set: &NonceCommitmentSet,
        shares: impl IntoIterator<Item = SignatureShare>,
    ) -> Result<AggregateSignature, Error> {
        let target = derive_signing_public(public, derivation)?;
        validate_commitment_set(
            commitment_set,
            public.root_epoch,
            public.registration,
            session_id,
            derivation.binding(),
            public.threshold,
        )?;
        let signing_package = signing_package(commitment_set, message)?;
        let mut library_shares = BTreeMap::new();
        for share in shares {
            if share.root_epoch != public.root_epoch
                || share.registration != public.registration
                || share.session_id != session_id
                || share.derivation_binding != derivation.binding()
            {
                return Err(Error::WrongSession);
            }
            if !commitment_set
                .commitments()
                .contains_key(&share.participant)
            {
                return Err(Error::InvalidShare(
                    "share participant is absent from commitment set".to_string(),
                ));
            }
            let library_share = frost::round2::SignatureShare::deserialize(&share.share)
                .map_err(|err| Error::InvalidShare(err.to_string()))?;
            if library_shares
                .insert(identifier(share.participant)?, library_share)
                .is_some()
            {
                return Err(Error::InvalidShare(
                    "duplicate participant signature share".to_string(),
                ));
            }
        }
        if library_shares.len() < usize::from(public.threshold) {
            return Err(Error::InsufficientThreshold {
                required: public.threshold,
                provided: library_shares.len(),
            });
        }
        if library_shares.len() != commitment_set.commitments().len() {
            return Err(Error::InvalidShare(
                "signature-share set differs from commitment signer set".to_string(),
            ));
        }
        let library_public = library_signing_public_package(&target)?;
        let signature = match derivation.signature_mode() {
            SignatureMode::Plain => {
                frost::aggregate(&signing_package, &library_shares, &library_public)
            }
            SignatureMode::TaprootKeyPath { merkle_root } => frost::aggregate_with_tweak(
                &signing_package,
                &library_shares,
                &library_public,
                merkle_root.as_ref().map(|root| root.as_slice()),
            ),
        }
        .map_err(|err| Error::InvalidShare(err.to_string()))?;
        let output_public = apply_signature_mode_tweak(library_public, derivation.signature_mode());
        output_public
            .verifying_key()
            .verify(message, &signature)
            .map_err(|_| Error::AggregateVerification)?;
        let encoded: [u8; 64] = signature
            .serialize()
            .map_err(|err| Error::Frost(err.to_string()))?
            .try_into()
            .map_err(|_| Error::Internal("FROST signature is not 64 bytes".to_string()))?;
        Ok(AggregateSignature::from_bytes_unchecked(encoded))
    }

    /// Independently verify an aggregate signature for one exact derived target.
    pub fn verify_aggregate_for_derivation(
        public: &DerivedPublicPackage,
        derivation: &SigningDerivation,
        message: &[u8; 32],
        signature: AggregateSignature,
    ) -> Result<(), Error> {
        let target = derive_signing_public(public, derivation)?;
        let library_public = apply_signature_mode_tweak(
            library_signing_public_package(&target)?,
            derivation.signature_mode(),
        );
        let signature = frost::Signature::deserialize(&signature.to_bytes())
            .map_err(|error| Error::InvalidShare(error.to_string()))?;
        library_public
            .verifying_key()
            .verify(message, &signature)
            .map_err(|_| Error::AggregateVerification)
    }

    /// Publicly derive one registered application's exact signing target.
    pub fn signing_public_package(
        &self,
        application_id: ApplicationId,
        derivation: &SigningDerivation,
    ) -> Result<DerivedSigningPublicPackage, Error> {
        derive_signing_public(self.public_package(application_id)?, derivation)
    }

    fn generate_ordinary_nonce_record<R>(
        &self,
        context: &SigningSessionContext,
        registration: ApplicationRegistration,
        derivation: SigningDerivation,
        rng: &mut R,
    ) -> Result<(NonceRecord, NonceCommitment), Error>
    where
        R: CryptoRng + RngCore,
    {
        let derived = self.root.derive_signing_target(registration, &derivation)?;
        let (nonces, commitments) = frost::round1::commit(derived.key.signing_share(), rng);
        let encoded = commitments
            .serialize()
            .map_err(|err| Error::Frost(err.to_string()))?;
        if encoded.len() > MAX_COMMITMENT_BYTES {
            return Err(Error::OversizedInput {
                kind: "nonce commitment",
                max: MAX_COMMITMENT_BYTES,
            });
        }
        let nonce_id = derive_nonce_id(
            self.root.public().epoch(),
            registration,
            context.session_id(),
            derivation.binding(),
            self.root.participant(),
            &encoded,
        );
        let public = NonceCommitment {
            root_epoch: self.root.public().epoch(),
            registration,
            session_id: context.session_id(),
            derivation_binding: derivation.binding(),
            nonce_id,
            participant: self.root.participant(),
            commitments: encoded,
        };
        let serialized_nonces = nonces
            .serialize()
            .map_err(|error| Error::Frost(error.to_string()))?;
        let encrypted_nonces = sealed::seal(
            &self.nonce_encryption_key,
            &secret_aad(
                NONCE_SECRET_AAD_DOMAIN,
                context,
                nonce_id.to_bytes(),
                self.root.participant(),
            ),
            &serialized_nonces,
            rng,
        )?;
        let generated = NonceRecord::generated(
            context.clone(),
            nonce_id,
            derivation,
            public.clone(),
            encrypted_nonces,
        );
        Ok((generated, public))
    }

    fn validate_ordinary_sign_item(
        &self,
        record: &NonceRecord,
        request: &AuthorizationRequest,
        commitment_set: &NonceCommitmentSet,
    ) -> Result<ValidatedSignItem, Error> {
        let (_, registration, authorized) = self.authorize_for_session(
            request,
            record.context(),
            record.derivation(),
            None,
            false,
        )?;
        validate_commitment_set(
            commitment_set,
            self.root.public().epoch(),
            registration,
            request.session_id(),
            record.derivation().binding(),
            self.root.public().threshold(),
        )?;
        let commitment_signers = commitment_set
            .commitments()
            .keys()
            .copied()
            .collect::<Vec<_>>();
        if commitment_signers != record.context().signer_set() {
            return Err(Error::InvalidCommitment(
                "commitment signer set differs from the accepted session".to_string(),
            ));
        }
        let own_commitment = commitment_set
            .commitments()
            .get(&self.root.participant())
            .ok_or_else(|| {
                Error::InvalidCommitment("local participant is absent from signer set".to_string())
            })?;
        if own_commitment != record.commitment() {
            return Err(Error::InvalidCommitment(
                "coordinator supplied another local commitment".to_string(),
            ));
        }
        let package_hash =
            signing_package_hash(request.session_id(), &authorized.message(), commitment_set)?;
        Ok(ValidatedSignItem {
            registration,
            authorized,
            package_hash,
        })
    }

    fn plan_ordinary_sign(
        &self,
        record: &NonceRecord,
        item: ValidatedSignItem,
    ) -> Result<SignItemPlan, Error> {
        match record.lifecycle() {
            NonceLifecycle::Consumed { binding } if binding == &item.package_hash => {
                let share = record.cached_share().cloned().ok_or_else(|| {
                    Error::InvalidCommitment(
                        "consumed nonce retry metadata was unavailable".to_string(),
                    )
                })?;
                Ok(SignItemPlan::Replay(share))
            }
            NonceLifecycle::CommitmentSent => Ok(SignItemPlan::Sign(item)),
            _ => Err(Error::InvalidCommitment(
                "nonce is not available for round two".to_string(),
            )),
        }
    }

    fn open_ordinary_nonces(
        &self,
        record: &NonceRecord,
        nonce_id: NonceId,
    ) -> Result<frost::round1::SigningNonces, Error> {
        let encrypted = record.encrypted_nonces().ok_or_else(|| {
            Error::InvalidCommitment("nonce secret is unavailable before round two".to_string())
        })?;
        let serialized_nonces = sealed::open(
            &self.nonce_encryption_key,
            &secret_aad(
                NONCE_SECRET_AAD_DOMAIN,
                record.context(),
                nonce_id.to_bytes(),
                self.root.participant(),
            ),
            encrypted,
        )?;
        frost::round1::SigningNonces::deserialize(&serialized_nonces)
            .map_err(|error| Error::Frost(error.to_string()))
    }

    fn compute_ordinary_share(
        &self,
        signing: &NonceRecord,
        validated: &ValidatedSignItem,
        session_id: SigningSessionId,
        commitment_set: &NonceCommitmentSet,
        nonces: &frost::round1::SigningNonces,
    ) -> Result<SignatureShare, Error> {
        let package = signing_package(commitment_set, &validated.authorized.message())?;
        let derived = self
            .root
            .derive_signing_target(validated.registration, signing.derivation())?;
        let share_result = match signing.derivation().signature_mode() {
            SignatureMode::Plain => frost::round2::sign(&package, nonces, &derived.key),
            SignatureMode::TaprootKeyPath { merkle_root } => frost::round2::sign_with_tweak(
                &package,
                nonces,
                &derived.key,
                merkle_root.as_ref().map(|root| root.as_slice()),
            ),
        };
        let share = share_result.map_err(|error| Error::InvalidShare(error.to_string()))?;
        let share: [u8; 32] = share
            .serialize()
            .try_into()
            .map_err(|_| Error::Internal("FROST signature share is not 32 bytes".to_string()))?;
        Ok(SignatureShare {
            root_epoch: self.root.public().epoch(),
            registration: validated.registration,
            session_id,
            derivation_binding: signing.derivation().binding(),
            participant: self.root.participant(),
            share,
        })
    }

    fn try_replay_consumed_share(
        &self,
        nonce_id: NonceId,
        expected_hash: [u8; 32],
    ) -> Result<Option<SignatureShare>, Error> {
        let Some(latest) = self.nonce_store.load_nonce(nonce_id)? else {
            return Ok(None);
        };
        match latest.lifecycle() {
            NonceLifecycle::Consumed { binding } if *binding == expected_hash => {
                latest.cached_share().cloned().map(Some).ok_or_else(|| {
                    Error::InvalidCommitment(
                        "consumed nonce retry metadata was unavailable".to_string(),
                    )
                })
            }
            _ => Ok(None),
        }
    }

    fn try_replay_consumed_batch(
        &self,
        nonce_ids: &[NonceId],
        expected_hashes: &[[u8; 32]],
    ) -> Option<Vec<SignatureShare>> {
        let latest_results = self.nonce_store.load_nonces_batch(nonce_ids).ok()?;
        let mut replayed = Vec::with_capacity(nonce_ids.len());
        for (result, expected_hash) in latest_results.into_iter().zip(expected_hashes) {
            let latest = result.ok()??;
            match latest.lifecycle() {
                NonceLifecycle::Consumed { binding } if binding == expected_hash => {
                    replayed.push(latest.cached_share().cloned()?);
                }
                _ => return None,
            }
        }
        (replayed.len() == nonce_ids.len()).then_some(replayed)
    }

    fn burn_nonterminal_batch<'a>(
        &self,
        records: impl IntoIterator<Item = &'a NonceRecord>,
        reason: NonceBurnReason,
    ) -> Result<(), Error> {
        let mut chains = Vec::new();
        for record in records {
            if record.lifecycle().is_terminal() {
                continue;
            }
            let burned = record.transition(NonceLifecycle::Burned { reason }, false, None)?;
            chains.push(NonceTransitionChain::new(record.clone(), vec![burned])?);
        }
        if !chains.is_empty() {
            self.nonce_store.apply_batch_transitions(chains)?;
        }
        Ok(())
    }
}
