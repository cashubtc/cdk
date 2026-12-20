//! Federation mode support for CDK mints.
//!
//! This module applies accepted federation operations to local mint state,
//! validates aggregate BLS keysets, and produces member signature shares while
//! preserving standalone mint behavior outside federation mode.

mod address_allocation;
#[cfg(feature = "federation-bark")]
mod bark;
mod chain_observation;
#[cfg(feature = "federation-bark")]
mod projection;
mod retention;
mod state_install;
mod state_transfer;
mod transaction_policy;
mod transaction_state;

mod application;
mod configuration_and_admission;
mod helpers;
pub(crate) mod melt;

pub(super) use self::configuration_and_admission::FederationProofVerificationContext;
pub use self::configuration_and_admission::{FederationMode, FederationRuntimeConfig};
pub(super) use self::helpers::{
    federation_operation_uuid, federation_restore_share_matches_output,
    federation_share_signatures, federation_signature_share_to_blind_signature,
};
pub use self::state_install::FederationStateTransferInstaller;
pub use self::transaction_policy::{
    FederationCpfpPolicy, FederationFeeRateSource, FederationOnchainTransactionPolicy,
};
pub use cdk_common::federation::FederationTransactionPolicyAudit;

use std::collections::HashSet;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

use cdk_common::database::DynMintDatabase;
use cdk_common::federation::{
    FederationDkgCeremonyState, FederationDkgError, FederationDkgFinalizedMemberConfig,
    FederationDkgSetupMethod, FederationError,
};
use cdk_common::quote_id::QuoteId;
use tokio::sync::{broadcast, Mutex};

use crate::mint::MintFederationParts;
use crate::Error;

const FEDERATION_PAYMENT_EVENT_CHANNEL_CAPACITY: usize = 256;

/// Federation-only runtime state held by [`crate::Mint`].
#[derive(Clone)]
pub(crate) struct FederationMintState {
    /// Validated federation config for member mode.
    pub(crate) config: Option<FederationRuntimeConfig>,
    /// Keyed reads of the accepted Bark projection, when Bark is enabled.
    #[cfg(feature = "federation-bark")]
    pub(crate) bark_store: Option<cdk_federation_bark::DynFederationBarkStore>,
    /// Federation config after applying accepted keyset rotations.
    ///
    /// The one source of federation keysets once built. Empty until the first
    /// rebuild; keyset accessors fall back to `config` until then.
    pub(crate) effective_config: Arc<arc_swap::ArcSwapOption<FederationRuntimeConfig>>,
    /// Serializes rebuilds of `effective_config`.
    pub(crate) effective_config_rebuild: Arc<Mutex<()>>,
    /// Number of journal replays used to rebuild the effective federation config in tests.
    #[cfg(test)]
    pub(crate) effective_config_rebuild_count: Arc<AtomicUsize>,
    /// Backend payment events consumed by the consensus-aware observer.
    pub(crate) payment_events: broadcast::Sender<cdk_common::payment::Event>,
    /// Quote-scoped local guard for outgoing federation payment probes.
    pub(crate) active_melt_payments: Arc<std::sync::Mutex<HashSet<QuoteId>>>,
}

impl FederationMintState {
    pub(crate) fn from_parts(parts: MintFederationParts) -> Self {
        let (payment_events, _) = broadcast::channel(FEDERATION_PAYMENT_EVENT_CHANNEL_CAPACITY);
        Self {
            config: parts.config,
            #[cfg(feature = "federation-bark")]
            bark_store: parts.bark_store,
            effective_config: Arc::new(arc_swap::ArcSwapOption::empty()),
            effective_config_rebuild: Arc::new(Mutex::new(())),
            #[cfg(test)]
            effective_config_rebuild_count: Arc::new(AtomicUsize::new(0)),
            payment_events,
            active_melt_payments: Arc::new(std::sync::Mutex::new(HashSet::new())),
        }
    }
}

/// Promote durable DKG ceremony records into the active member runtime config when complete.
pub(crate) async fn activate_federation_dkg_records_if_complete(
    localstore: &DynMintDatabase,
    federation_config: &mut Option<FederationRuntimeConfig>,
) -> Result<(), Error> {
    let Some(runtime_config) = federation_config.as_ref() else {
        return Ok(());
    };
    if !runtime_config.public_config().keysets.is_empty()
        || runtime_config.public_config().setup_transcript.is_some()
    {
        let public_config = runtime_config.public_config();
        if public_config
            .setup_transcript
            .as_ref()
            .is_some_and(|transcript| {
                transcript.payload.setup_method == FederationDkgSetupMethod::PedersenDkg
            })
        {
            let mut setup_public_config = public_config.clone();
            setup_public_config.keysets.clear();
            setup_public_config.setup_transcript = None;
            setup_public_config.frost_wallet = None;
            let finalized = FederationDkgFinalizedMemberConfig {
                public_config: public_config.clone(),
                private_config: runtime_config.private_config().clone(),
            };
            let activations = localstore.get_federation_dkg_activations().await?;
            finalized.validate_activation_records(&setup_public_config, &activations)?;
        }
        return Ok(());
    }

    let setup_public_config = runtime_config.public_config().clone();
    let local_private_config = runtime_config.private_config().clone();
    let ceremonies = localstore.get_federation_dkg_ceremonies().await?;
    let current_ceremonies = ceremonies
        .iter()
        .filter(|record| record.replacement_ceremony_id.is_none())
        .filter(|record| record.state != FederationDkgCeremonyState::Aborted)
        .collect::<Vec<_>>();
    if current_ceremonies.len() > 1 {
        return Err(FederationError::Dkg(FederationDkgError::Transcript {
            reason: "multiple unreplaced DKG ceremony lifecycle records are durable",
        })
        .into());
    }
    let current_ceremony_id = current_ceremonies.first().map(|record| record.ceremony_id);

    let mut keyset_shares = localstore.get_federation_dkg_member_keyset_shares().await?;
    if let Some(ceremony_id) = current_ceremony_id {
        keyset_shares.retain(|share| share.public_ceremony.ceremony_id() == ceremony_id);
    } else if !ceremonies.is_empty() {
        keyset_shares.clear();
    }
    let transcript_signatures = localstore
        .get_federation_dkg_transcript_signatures()
        .await?;
    let mut activations = localstore.get_federation_dkg_activations().await?;
    if let Some(ceremony_id) = current_ceremony_id {
        activations.retain(|activation| activation.ceremony_id == ceremony_id);
    } else if !ceremonies.is_empty() {
        activations.clear();
    }

    if keyset_shares.is_empty() && transcript_signatures.is_empty() {
        return Ok(());
    }
    if keyset_shares.is_empty() {
        tracing::info!("Federation DKG startup activation waiting for keyset shares");
        return Ok(());
    }
    if transcript_signatures.is_empty() {
        tracing::info!("Federation DKG startup activation waiting for transcript signatures");
        return Ok(());
    }

    match FederationDkgFinalizedMemberConfig::from_records(
        &setup_public_config,
        &local_private_config,
        &keyset_shares,
        &transcript_signatures,
    ) {
        Ok(finalized) => {
            match finalized.validate_activation_records(&setup_public_config, &activations) {
                Ok(()) => {}
                Err(FederationError::Dkg(FederationDkgError::MissingActivation { .. })) => {
                    tracing::info!(
                        "Federation DKG startup activation waiting for all-member confirmation"
                    );
                    return Ok(());
                }
                Err(err) => return Err(err.into()),
            }
            let member_id = finalized.private_config.member_id;
            let keyset_count = finalized.public_config.keysets.len();
            *federation_config = Some(FederationRuntimeConfig::new(
                finalized.public_config,
                finalized.private_config,
            )?);
            tracing::info!(
                %member_id,
                keyset_count,
                "Activated finalized federation DKG config from durable records"
            );
            Ok(())
        }
        Err(FederationError::Dkg(FederationDkgError::MissingTranscriptSignature { .. })) => {
            tracing::info!(
                "Federation DKG startup activation waiting for complete transcript signatures"
            );
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

/// Whether an apply error is a deterministic rejection of an ordered operation.
///
/// Every member applies the same accepted order to the same state, so such an
/// error is recorded as the operation's rejection and application continues
/// past it. Any other error leaves the operation `Failed` for retry.
///
/// Wallet proof-release policy is deliberately conservative for spent or
/// reserved inputs. At ordered application, those states instead identify a
/// deterministic losing operation: its transaction rolled back, and replay
/// records the rejection and continues beyond it.
pub fn is_definitive_federation_apply_rejection(error: &Error) -> bool {
    error.is_definitive_failure()
        || matches!(
            error,
            Error::PendingQuote
                | Error::TokenAlreadySpent
                | Error::TokenPending
                | Error::BlindedMessageAlreadySigned
        )
}

#[cfg(test)]
mod tests;
