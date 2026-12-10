//! DKG ceremony persistence owned independently from checkpoint and catch-up workflows.
//!
//! This module may validate and persist DKG/FROST ceremony records. It must not
//! select checkpoint targets, perform peer catch-up, or mutate readiness.

use std::sync::Arc;

use cdk::federation::{
    FederationConfig, FederationDkgActivationRequest, FederationDkgCeremonyId, FederationDkgError,
    FederationDkgFinalizedMemberConfig, FederationDkgMemberKeysetShare,
    FederationDkgParticipantCommitment, FederationDkgParticipantCommitmentReveal,
    FederationDkgSecretShareRequest, FederationDkgSetupState, FederationDkgTranscriptHash,
    FederationDkgTranscriptSignatureRequest, FederationError,
    FederationFrostDkgConfirmationRequest, FederationFrostDkgLocalState,
    FederationFrostDkgRound1Request, FederationFrostDkgRound2Record,
    FederationFrostDkgRound2Request, FederationFrostRootRecord, FederationRestMessageKind,
    MemberId,
};
use cdk_common::database::mint::{FederationDkgRecord, FederationFrostDkgRecord};

use crate::node::runtime::{runtime_unavailable, FederationNodeRuntime};

/// Typed domain error for inbound DKG protocol messages handled by [`FederationNodeRuntime`].
#[derive(Debug, thiserror::Error)]
pub enum DkgIngressError {
    /// DKG ceremony is not active on this node.
    #[error("federation DKG ceremony is not active")]
    CeremonyNotActive,
    /// Local member has not finished deriving its finalized config yet.
    #[error("federation DKG finalized config is not ready")]
    FinalizedConfigNotReady,
    /// Underlying CDK/federation/database error.
    #[error(transparent)]
    Cdk(#[from] cdk::Error),
}

impl From<FederationError> for DkgIngressError {
    fn from(error: FederationError) -> Self {
        Self::Cdk(cdk::Error::Federation(error))
    }
}

impl From<cdk_common::database::Error> for DkgIngressError {
    fn from(error: cdk_common::database::Error) -> Self {
        Self::Cdk(cdk::Error::Database(error))
    }
}

impl FederationNodeRuntime {
    async fn persist_dkg_sequence_for_kind(
        &self,
        kind: FederationRestMessageKind,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        let db = self.active_mint()?.localstore();
        let mut tx = db.begin_transaction().await?;
        tx.set_federation_dkg_member_sequence(sender, sequence)
            .await?;
        tx.commit().await?;
        self.record_sequence(kind, sender, sequence).await;
        Ok(())
    }

    async fn persist_dkg_record(
        &self,
        record: FederationDkgRecord<'_>,
        sequence_update: Option<(FederationRestMessageKind, MemberId, u64)>,
    ) -> Result<(), cdk::Error> {
        let db = self.active_mint()?.localstore();
        let mut tx = db.begin_transaction().await?;
        tx.add_federation_dkg_record(record).await?;
        if let Some((_, sender, sequence)) = sequence_update {
            tx.set_federation_dkg_member_sequence(sender, sequence)
                .await?;
        }
        tx.commit().await?;
        if let Some((kind, sender, sequence)) = sequence_update {
            self.record_sequence(kind, sender, sequence).await;
        }
        Ok(())
    }

    pub async fn persist_dkg_sequence(
        &self,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        self.persist_dkg_sequence_for_kind(
            FederationRestMessageKind::DkgCommitment,
            sender,
            sequence,
        )
        .await
    }

    pub async fn persist_dkg_commitment(
        &self,
        commitment: &FederationDkgParticipantCommitment,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        let public_config = self.public_config()?;
        let db = self.active_mint()?.localstore();
        let existing_commitments = db.get_federation_dkg_commitments().await?;
        if existing_commitments
            .iter()
            .any(|existing| existing == commitment)
        {
            commitment.validate_against_config(&public_config)?;
            return self
                .persist_dkg_sequence_for_kind(
                    FederationRestMessageKind::DkgCommitment,
                    sender,
                    sequence,
                )
                .await;
        }
        let mut setup_state = self
            .load_dkg_setup_state(&public_config, commitment.ceremony_id)
            .await?;
        setup_state.insert_commitment(&public_config, *commitment)?;

        self.persist_dkg_record(
            FederationDkgRecord::Commitment(commitment),
            Some((FederationRestMessageKind::DkgCommitment, sender, sequence)),
        )
        .await
    }

    pub async fn persist_dkg_reveal(
        &self,
        reveal: &FederationDkgParticipantCommitmentReveal,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        let public_config = self.public_config()?;
        let db = self.active_mint()?.localstore();
        let existing_reveals = db.get_federation_dkg_reveals().await?;
        if existing_reveals.iter().any(|existing| existing == reveal) {
            let commitments = db.get_federation_dkg_commitments().await?;
            let commitment = commitments
                .iter()
                .find(|commitment| {
                    commitment.ceremony_id == reveal.ceremony_id
                        && commitment.member_id == reveal.member_id
                })
                .ok_or_else(|| {
                    cdk::Error::Federation(FederationError::Dkg(FederationDkgError::Commitment {
                        member_id: reveal.member_id,
                        reason: "missing prior commitment",
                    }))
                })?;
            commitment.validate_reveal(reveal, &public_config)?;
            return self
                .persist_dkg_sequence_for_kind(
                    FederationRestMessageKind::DkgReveal,
                    sender,
                    sequence,
                )
                .await;
        }
        let mut setup_state = self
            .load_dkg_setup_state(&public_config, reveal.ceremony_id)
            .await?;
        setup_state.insert_reveal(&public_config, reveal.clone())?;

        self.persist_dkg_record(
            FederationDkgRecord::Reveal(reveal),
            Some((FederationRestMessageKind::DkgReveal, sender, sequence)),
        )
        .await
    }

    pub async fn persist_frost_dkg_round1(
        &self,
        request: &FederationFrostDkgRound1Request,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        self.persist_dkg_record(
            FederationDkgRecord::Frost(FederationFrostDkgRecord::Round1(request)),
            Some((FederationRestMessageKind::FrostDkgRound1, sender, sequence)),
        )
        .await
    }

    pub async fn persist_frost_dkg_round2(
        &self,
        record: &FederationFrostDkgRound2Record,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        self.persist_dkg_record(
            FederationDkgRecord::Frost(FederationFrostDkgRecord::Round2(record)),
            Some((FederationRestMessageKind::FrostDkgRound2, sender, sequence)),
        )
        .await
    }

    pub async fn persist_frost_dkg_local_state(
        &self,
        state: &FederationFrostDkgLocalState,
    ) -> Result<(), cdk::Error> {
        self.persist_dkg_record(
            FederationDkgRecord::Frost(FederationFrostDkgRecord::LocalState(state)),
            None,
        )
        .await
    }

    pub async fn persist_frost_root_record(
        &self,
        record: &FederationFrostRootRecord,
    ) -> Result<(), cdk::Error> {
        self.persist_dkg_record(
            FederationDkgRecord::Frost(FederationFrostDkgRecord::Root(record)),
            None,
        )
        .await
    }

    pub async fn persist_frost_dkg_confirmation(
        &self,
        request: &FederationFrostDkgConfirmationRequest,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        self.persist_dkg_record(
            FederationDkgRecord::Frost(FederationFrostDkgRecord::Confirmation(request)),
            Some((
                FederationRestMessageKind::FrostDkgConfirmation,
                sender,
                sequence,
            )),
        )
        .await
    }

    pub async fn persist_dkg_secret_share_contribution(
        &self,
        contribution: &FederationDkgSecretShareRequest,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        let mint = self.active_mint()?;
        let runtime_config = mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        contribution.validate_sender_receiver(
            runtime_config.public_config(),
            sender,
            runtime_config.member_id(),
        )?;
        let public_config = runtime_config.public_config().clone();

        let db = mint.localstore();
        let existing_contributions = db.get_federation_dkg_secret_share_contributions().await?;
        if existing_contributions.iter().any(|existing| {
            existing.ceremony_id == contribution.ceremony_id
                && existing.sender == contribution.sender
                && existing.receiver == contribution.receiver
                && existing != contribution
        }) {
            return Err(cdk::Error::Federation(FederationError::Dkg(
                FederationDkgError::CommitmentForReceiver {
                    member_id: contribution.sender,
                    reason: "conflicting secret-share contribution",
                    receiver: contribution.receiver,
                },
            )));
        }
        if existing_contributions
            .iter()
            .any(|existing| existing == contribution)
        {
            return self
                .persist_dkg_sequence_for_kind(
                    FederationRestMessageKind::DkgSecretShare,
                    sender,
                    sequence,
                )
                .await;
        }
        let setup_state = self
            .load_dkg_setup_state(&public_config, contribution.ceremony_id)
            .await?;
        let ceremony_id = setup_state.ceremony_id.ok_or_else(|| {
            cdk::Error::Federation(FederationError::Dkg(FederationDkgError::Commitment {
                member_id: contribution.sender,
                reason: "missing commitment ceremony before secret contribution",
            }))
        })?;
        if contribution.ceremony_id != ceremony_id {
            return Err(cdk::Error::Federation(FederationError::Dkg(
                FederationDkgError::Commitment {
                    member_id: contribution.sender,
                    reason: "secret contribution belongs to another ceremony",
                },
            )));
        }
        let sender_reveal = setup_state
            .reveals
            .get(&contribution.sender)
            .cloned()
            .ok_or_else(|| {
                cdk::Error::Federation(FederationError::Dkg(FederationDkgError::Commitment {
                    member_id: contribution.sender,
                    reason: "missing sender reveal before secret contribution",
                }))
            })?;
        let validation_config = public_config.clone();
        let validation_contribution = contribution.clone();
        crate::run_federation_dkg_cpu_task(
            "federation DKG secret-share verification task failed",
            move || {
                sender_reveal
                    .validate_secret_share_request(&validation_config, &validation_contribution)
            },
        )
        .await?;

        // Final keyset derivation belongs to the restartable driver after this durable write.
        self.persist_dkg_record(
            FederationDkgRecord::SecretShareContribution(contribution),
            Some((FederationRestMessageKind::DkgSecretShare, sender, sequence)),
        )
        .await
    }

    pub async fn persist_dkg_transcript_signature(
        &self,
        signature: &FederationDkgTranscriptSignatureRequest,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        let public_config = self.public_config()?;
        signature.validate_sender(&public_config, sender)?;
        let db = self.active_mint()?.localstore();
        let existing_signatures = db.get_federation_dkg_transcript_signatures().await?;
        if existing_signatures.iter().any(|existing| {
            existing.signer == signature.signer
                && existing.transcript_hash == signature.transcript_hash
                && existing != signature
        }) {
            return Err(cdk::Error::Federation(FederationError::Dkg(
                FederationDkgError::TranscriptMember {
                    reason: "conflicting transcript signature",
                    member_id: signature.signer,
                },
            )));
        }
        if existing_signatures
            .iter()
            .any(|existing| existing == signature)
        {
            return self
                .persist_dkg_sequence_for_kind(
                    FederationRestMessageKind::DkgTranscriptSignature,
                    sender,
                    sequence,
                )
                .await;
        }
        let expected_hash = self.expected_dkg_transcript_hash(&public_config).await?;
        if signature.transcript_hash != expected_hash {
            return Err(cdk::Error::Federation(FederationError::Dkg(
                FederationDkgError::TranscriptHashMismatch {
                    found: signature.transcript_hash,
                    expected: expected_hash,
                },
            )));
        }

        self.persist_dkg_record(
            FederationDkgRecord::TranscriptSignature(signature),
            Some((
                FederationRestMessageKind::DkgTranscriptSignature,
                sender,
                sequence,
            )),
        )
        .await
    }

    pub async fn persist_dkg_activation(
        &self,
        activation: &FederationDkgActivationRequest,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), cdk::Error> {
        let public_config = self.public_config()?;
        activation.validate_signature_sender(&public_config, sender)?;
        let db = self.active_mint()?.localstore();
        let existing_activations = db.get_federation_dkg_activations().await?;
        if existing_activations.iter().any(|existing| {
            existing.ceremony_id == activation.ceremony_id
                && existing.signer == activation.signer
                && existing != activation
        }) {
            return Err(cdk::Error::Federation(FederationError::Dkg(
                FederationDkgError::ConflictingActivation {
                    member_id: activation.signer,
                    ceremony_id: activation.ceremony_id,
                },
            )));
        }
        if existing_activations
            .iter()
            .any(|existing| existing == activation)
        {
            return self
                .persist_dkg_sequence_for_kind(
                    FederationRestMessageKind::DkgActivation,
                    sender,
                    sequence,
                )
                .await;
        }

        self.persist_dkg_record(
            FederationDkgRecord::Activation(activation),
            Some((FederationRestMessageKind::DkgActivation, sender, sequence)),
        )
        .await
    }

    /// Validate, seal (or verify exact replay), and durably persist an inbound FROST DKG round-2 share.
    pub async fn ingest_frost_dkg_round2(
        &self,
        request: &FederationFrostDkgRound2Request,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), DkgIngressError> {
        let dkg_config = self
            .dkg_auto_start_config()
            .cloned()
            .ok_or(DkgIngressError::CeremonyNotActive)?;
        let mint = self.active_mint()?;
        let runtime_config = mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        if request.context.ceremony_id != dkg_config.ceremony_id
            || request.context.root_key_epoch != dkg_config.root_key_epoch
        {
            return Err(FederationError::Dkg(FederationDkgError::Transcript {
                reason: "FROST round two belongs to another ceremony or root epoch",
            })
            .into());
        }
        let package = request.decode_package(
            runtime_config.public_config(),
            sender,
            runtime_config.member_id(),
        )?;
        let storage_key = crate::dkg::driver::frost_storage_key(
            runtime_config.private_config(),
            &request.context,
        )?;
        let records = mint
            .localstore()
            .get_federation_frost_dkg_records()
            .await?
            .round2;
        let existing = records.into_iter().find(|record| {
            record.context == request.context
                && record.sender == sender
                && record.receiver == runtime_config.member_id()
        });
        let record = match existing {
            Some(record) => {
                let stored = record.open(runtime_config.public_config(), &storage_key)?;
                if stored != package {
                    return Err(FederationError::Dkg(FederationDkgError::Transcript {
                        reason:
                            "FROST round-two contribution conflicts with the durable retry record",
                    })
                    .into());
                }
                record
            }
            None => {
                let encrypted = package.seal(&storage_key, &mut crate::OsRng).map_err(|_| {
                    cdk::Error::Custom("failed to seal FROST round-two contribution".to_string())
                })?;
                FederationFrostDkgRound2Record {
                    context: request.context.clone(),
                    sender,
                    receiver: runtime_config.member_id(),
                    encrypted_package: encrypted.to_bytes(),
                }
            }
        };
        self.persist_frost_dkg_round2(&record, sender, sequence)
            .await?;
        Ok(())
    }

    /// Validate against any locally derived FROST root and durably persist an inbound confirmation.
    pub async fn ingest_frost_dkg_confirmation(
        &self,
        request: &FederationFrostDkgConfirmationRequest,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), DkgIngressError> {
        let dkg_config = self
            .dkg_auto_start_config()
            .cloned()
            .ok_or(DkgIngressError::CeremonyNotActive)?;
        let mint = self.active_mint()?;
        let runtime_config = mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        if request.context.ceremony_id != dkg_config.ceremony_id
            || request.context.root_key_epoch != dkg_config.root_key_epoch
        {
            return Err(FederationError::Dkg(FederationDkgError::Transcript {
                reason: "FROST confirmation belongs to another ceremony or root epoch",
            })
            .into());
        }
        let confirmed_public = request.validate(runtime_config.public_config(), sender)?;
        let local_roots = mint
            .localstore()
            .get_federation_frost_dkg_records()
            .await?
            .roots;
        if let Some(local_root) = local_roots.iter().find(|root| {
            root.context == request.context && root.member_id == runtime_config.member_id()
        }) {
            let local_public = local_root.validate(runtime_config.public_config())?;
            if local_public.encode() != confirmed_public.encode() {
                return Err(FederationError::Dkg(FederationDkgError::TranscriptMember {
                    reason: "FROST root confirmation differs from the local root",
                    member_id: sender,
                })
                .into());
            }
        }
        self.persist_frost_dkg_confirmation(request, sender, sequence)
            .await?;
        Ok(())
    }

    /// Validate against the ready finalized config (or exact durable replay) and persist activation.
    pub async fn ingest_dkg_activation(
        &self,
        activation: &FederationDkgActivationRequest,
        sender: MemberId,
        sequence: u64,
    ) -> Result<(), DkgIngressError> {
        let dkg_config = self
            .dkg_auto_start_config()
            .cloned()
            .ok_or(DkgIngressError::CeremonyNotActive)?;
        if activation.ceremony_id != dkg_config.ceremony_id {
            return Err(FederationError::Dkg(FederationDkgError::Transcript {
                reason: "DKG activation belongs to another ceremony",
            })
            .into());
        }
        let mint = self.active_mint()?;
        let runtime_config = mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        let exact_durable_replay = mint
            .localstore()
            .get_federation_dkg_activations()
            .await?
            .into_iter()
            .any(|existing| existing == *activation && existing.signer == sender);
        if !exact_durable_replay {
            let finalized = self
                .ready_dkg_finalized_member_config()
                .ok_or(DkgIngressError::FinalizedConfigNotReady)?;
            activation.validate_sender_against_validated_configs(
                runtime_config.public_config(),
                &finalized.public_config,
                sender,
            )?;
        }
        self.persist_dkg_activation(activation, sender, sequence)
            .await?;
        Ok(())
    }

    pub fn ready_dkg_finalized_member_config(
        &self,
    ) -> Option<Arc<FederationDkgFinalizedMemberConfig>> {
        self.components
            .dkg
            .member_admission
            .as_ref()?
            .finalized_config
            .get()
            .cloned()
    }

    pub async fn remember_dkg_finalized_member_config(
        &self,
        finalized: Arc<FederationDkgFinalizedMemberConfig>,
    ) -> Result<(), cdk::Error> {
        let Some(admission) = self.components.dkg.member_admission.as_ref() else {
            return Ok(());
        };
        let cached = admission
            .finalized_config
            .get_or_init(|| async { finalized.clone() })
            .await;
        if cached.as_ref() != finalized.as_ref() {
            return Err(cdk::Error::Federation(FederationError::Dkg(
                FederationDkgError::Transcript {
                    reason: "cached finalized DKG config changed during one process",
                },
            )));
        }
        Ok(())
    }

    async fn expected_dkg_transcript_hash(
        &self,
        setup_public_config: &FederationConfig,
    ) -> Result<FederationDkgTranscriptHash, cdk::Error> {
        let mint = self.active_mint()?;
        let runtime_config = mint
            .federation_config()
            .ok_or_else(|| runtime_unavailable("mint configuration"))?;
        let local_member = runtime_config.member_id();
        let keyset_shares = mint
            .localstore()
            .get_federation_dkg_member_keyset_shares()
            .await?;
        for share in &keyset_shares {
            if share.member_id != local_member {
                return Err(cdk::Error::Federation(FederationError::MemberIdMismatch {
                    expected: local_member,
                    found: share.member_id,
                }));
            }
        }
        Ok(
            FederationDkgMemberKeysetShare::transcript_hash_for_locally_derived_records(
                setup_public_config,
                &keyset_shares,
            )?,
        )
    }

    fn public_config(&self) -> Result<FederationConfig, cdk::Error> {
        self.active_mint()?
            .federation_config()
            .map(|config| config.public_config().clone())
            .ok_or_else(|| runtime_unavailable("mint configuration"))
    }

    async fn load_dkg_setup_state(
        &self,
        public_config: &FederationConfig,
        ceremony_id: FederationDkgCeremonyId,
    ) -> Result<FederationDkgSetupState, cdk::Error> {
        let db = self.active_mint()?.localstore();
        let commitments = db.get_federation_dkg_commitments().await?;
        let reveals = db.get_federation_dkg_reveals().await?;
        let mut setup_state = FederationDkgSetupState::new(public_config);
        for commitment in commitments
            .into_iter()
            .filter(|commitment| commitment.ceremony_id == ceremony_id)
        {
            setup_state.insert_commitment(public_config, commitment)?;
        }
        for reveal in reveals
            .into_iter()
            .filter(|reveal| reveal.ceremony_id == ceremony_id)
        {
            setup_state.insert_reveal(public_config, reveal)?;
        }
        Ok(setup_state)
    }
}
