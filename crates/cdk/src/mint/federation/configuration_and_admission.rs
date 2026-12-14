use core::fmt;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
#[cfg(feature = "prometheus")]
use std::time::Instant;

use bitcoin::hashes::sha256::Hash as Sha256Hash;
use bitcoin::hashes::{Hash, HashEngine};
use cdk_common::error::Error;
use cdk_common::federation::{
    verify_evaluation_time_attestations, BoundedFifoMap, FederationAcceptedSigningRequest,
    FederationAddressAllocationOperation, FederationAddressKeychain,
    FederationBlindSignatureShareSet, FederationChainObservation, FederationConfig,
    FederationConfigDigest, FederationError, FederationFrostApplicationId, FederationId,
    FederationJournalEntry, FederationKeysetRotationOperation, FederationMeltOperation,
    FederationMeltQuoteMetadata, FederationMeltQuoteOperation,
    FederationMeltQuotePaymentObservation, FederationMintOperation, FederationMintQuoteOperation,
    FederationMintQuotePaymentObservation, FederationOperation, FederationOperationEnvelope,
    FederationOperationId, FederationPaymentObservationContext, FederationSignatureShareRecord,
    FederationSignedTransaction, FederationSwapOperation, FederationTimeAttestation,
    FederationTransactionBroadcastIntent, FederationTransactionBroadcastObservation,
    FederationTransactionProposal, FederationTransactionScope,
    FederationTransactionSettlementPolicy, MemberConfigPrivate, MemberId,
};
use cdk_common::payment::PaymentIdentifier;
use cdk_common::SpendingConditionVerification;
use cdk_common::{
    Amount, BlindedMessage, CurrencyUnit, MeltQuoteCreateResponse, MeltQuoteRequest, MeltRequest,
    MintQuoteRequest, MintQuoteResponse, MintQuoteState, MintResponse, PaymentMethod, Proof,
    Proofs, PublicKey, QuoteId, RestoreRequest, SwapRequest, SwapResponse,
};
#[cfg(feature = "federation-bark")]
use cdk_federation_bark::{
    validate_federation_bark_operation, FederationBarkEvidenceCertificate, FederationBarkOperation,
};

use super::helpers::{
    federation_share_signatures, melt_quote_request_string, mint_input_from_federation_request,
    mint_request_from_input, quote_id_from_federation, validate_payment_method_name,
};
use crate::mint::keysets::federated_keyset_to_mint_keyset_info;
use crate::mint::melt::ensure_melt_quote_matches_request;
use crate::mint::verification::{validate_proof_content_bounds, KeysetView};
use crate::mint::{Mint, MintInput};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::mint) enum FederationProofVerificationContext {
    SwapBuilder,
    SwapAdmission,
    SwapApply,
    MeltBuilder,
    MeltAdmission,
    MeltApply,
}

#[cfg(feature = "prometheus")]
impl FederationProofVerificationContext {
    const fn performance_labels(
        self,
    ) -> (
        cdk_prometheus::FederationPerformanceWork,
        cdk_prometheus::FederationPerformanceOperation,
    ) {
        use cdk_prometheus::{FederationPerformanceOperation, FederationPerformanceWork};

        match self {
            Self::SwapBuilder => (
                FederationPerformanceWork::SwapBuilderProofsVerified,
                FederationPerformanceOperation::SwapProofVerificationBuilder,
            ),
            Self::SwapAdmission => (
                FederationPerformanceWork::SwapAdmissionProofsVerified,
                FederationPerformanceOperation::SwapProofVerificationAdmission,
            ),
            Self::SwapApply => (
                FederationPerformanceWork::SwapApplyProofsVerified,
                FederationPerformanceOperation::SwapProofVerificationApply,
            ),
            Self::MeltBuilder => (
                FederationPerformanceWork::MeltBuilderProofsVerified,
                FederationPerformanceOperation::MeltProofVerificationBuilder,
            ),
            Self::MeltAdmission => (
                FederationPerformanceWork::MeltAdmissionProofsVerified,
                FederationPerformanceOperation::MeltProofVerificationAdmission,
            ),
            Self::MeltApply => (
                FederationPerformanceWork::MeltApplyProofsVerified,
                FederationPerformanceOperation::MeltProofVerificationApply,
            ),
        }
    }
}

pub(super) const FEDERATION_BLS_PROOF_BATCH_MIN: usize = 2;

/// Default maximum number of locally verified operations remembered per runtime config.
pub const FEDERATION_VERIFIED_OPERATION_CACHE_CAPACITY: usize = 8192;
/// Default maximum number of committed signature share sets retained per runtime config.
const FEDERATION_SIGNATURE_SHARE_CACHE_CAPACITY: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct VerifiedOperationCacheKey {
    operation_id: FederationOperationId,
    config_digest: FederationConfigDigest,
    proofs_digest: [u8; 32],
}

struct FederationVerifiedOperationCache {
    /// Maps `(operation_id, config_digest, proofs_digest)` to `admission_verified`.
    inner: Mutex<BoundedFifoMap<VerifiedOperationCacheKey, bool>>,
}

impl fmt::Debug for FederationVerifiedOperationCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let len = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();
        f.debug_struct("FederationVerifiedOperationCache")
            .field("len", &len)
            .finish()
    }
}

impl FederationVerifiedOperationCache {
    fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(BoundedFifoMap::new(capacity)),
        }
    }

    fn is_proofs_verified(&self, key: VerifiedOperationCacheKey) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&key)
    }

    fn is_admission_verified(&self, key: VerifiedOperationCacheKey) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .copied()
            .unwrap_or(false)
    }

    fn insert(&self, key: VerifiedOperationCacheKey, admission_verified: bool) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard.get_mut(&key) {
            *existing |= admission_verified;
            return;
        }
        guard.insert(key, admission_verified);
    }

    #[cfg(test)]
    fn clear(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

fn proofs_verification_digest(proofs: &[Proof]) -> [u8; 32] {
    let mut engine = Sha256Hash::engine();
    engine.input(b"cdk-federation-verified-proofs-v1");
    engine.input(&(proofs.len() as u64).to_be_bytes());
    for proof in proofs {
        engine.input(&proof.amount.to_u64().to_be_bytes());
        let keyset_bytes = proof.keyset_id.to_bytes();
        engine.input(&(keyset_bytes.len() as u32).to_be_bytes());
        engine.input(&keyset_bytes);
        let secret_bytes = proof.secret.as_bytes();
        engine.input(&(secret_bytes.len() as u32).to_be_bytes());
        engine.input(secret_bytes);
        let c_bytes = proof.c.to_bytes();
        engine.input(&(c_bytes.len() as u32).to_be_bytes());
        engine.input(&c_bytes);
        engine.input(&[u8::from(proof.dleq.is_some())]);
    }
    Sha256Hash::from_engine(engine).to_byte_array()
}

#[cfg(not(target_arch = "wasm32"))]
async fn run_blocking<T, F>(f: F) -> Result<T, Error>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, Error> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| Error::Internal)?
}

#[cfg(target_arch = "wasm32")]
async fn run_blocking<T, F>(f: F) -> Result<T, Error>
where
    F: FnOnce() -> Result<T, Error>,
{
    f()
}

/// Number of accepted journal items for which the accepted melt author holds
/// exclusive payment-attempt authority before it rotates to the next roster
/// member.
///
/// The lease is measured in consensus-ordered journal positions, not wall
/// time, so every member with the same journal frontier deterministically
/// computes the same single actor. A federation whose frontier never
/// advances has no concurrent work competing for the same payment anyway;
/// the first later operation expires the lease and lets the next member
/// safely continue with the already-durable external identity and recovery state.
pub(crate) const FEDERATION_EXTERNAL_ACTION_ACTOR_LEASE_ITEMS: u64 = 8;

/// Defines whether a mint runs as a standalone Cashu mint or as a federation member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FederationMode {
    /// Current single-operator mint behavior.
    #[default]
    Standalone,
    /// Consensus-backed federation member behavior.
    Member,
}

impl FederationMode {
    /// Returns true when this mint runs as a federation member.
    #[must_use]
    pub fn is_member(self) -> bool {
        matches!(self, Self::Member)
    }
}

/// Which outputs a [`FederationKeysets`] view accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FederationOutputPolicy {
    /// Outputs of a mint or swap: every amount must exist in the keyset.
    Issued,
    /// Melt change outputs: blank zero-amount outputs are allowed.
    MeltChange,
}

/// Keysets of a federation config, as seen by transaction verification.
#[derive(Debug, Clone, Copy)]
pub(in crate::mint) struct FederationKeysets<'a> {
    config: &'a FederationConfig,
    outputs: FederationOutputPolicy,
}

impl KeysetView for FederationKeysets<'_> {
    fn keyset_info(&self, id: &cdk_common::Id) -> Option<cdk_common::mint::MintKeySetInfo> {
        self.config
            .keysets
            .iter()
            .find(|keyset| keyset.id == *id)
            .map(federated_keyset_to_mint_keyset_info)
    }

    fn check_output(&self, output: &BlindedMessage) -> Result<(), Error> {
        let checked = match self.outputs {
            FederationOutputPolicy::Issued => self.config.validate_blinded_output(output),
            FederationOutputPolicy::MeltChange => {
                self.config.validate_blinded_change_output(output)
            }
        };

        // Report keyset rules with the errors a standalone mint uses, so
        // wallets see the same error for the same request in both modes.
        match checked {
            Ok(_) => Ok(()),
            Err(FederationError::UnknownFederatedKeyset { .. }) => Err(Error::UnknownKeySet),
            Err(FederationError::InactiveFederatedKeyset { .. }) => Err(Error::InactiveKeyset),
            Err(err) => Err(err.into()),
        }
    }
}

/// Validated federation config held by a mint member at runtime.
#[derive(Debug, Clone)]
pub struct FederationRuntimeConfig {
    public_config: FederationConfig,
    config_digest: FederationConfigDigest,
    private_config: MemberConfigPrivate,
    verified_operations: Arc<FederationVerifiedOperationCache>,
    signature_shares:
        Arc<Mutex<BoundedFifoMap<FederationOperationId, Vec<FederationSignatureShareRecord>>>>,
}

impl PartialEq for FederationRuntimeConfig {
    fn eq(&self, other: &Self) -> bool {
        self.public_config == other.public_config
            && self.config_digest == other.config_digest
            && self.private_config == other.private_config
    }
}

impl Eq for FederationRuntimeConfig {}

impl FederationRuntimeConfig {
    #[cfg(test)]
    pub(super) fn private_config_mut(&mut self) -> &mut MemberConfigPrivate {
        &mut self.private_config
    }

    #[cfg(test)]
    pub(super) fn public_config_mut(&mut self) -> &mut FederationConfig {
        self.verified_operations.clear();
        &mut self.public_config
    }

    #[cfg(test)]
    pub(super) fn with_verified_operation_cache_capacity(&self, capacity: usize) -> Self {
        Self {
            public_config: self.public_config.clone(),
            config_digest: self.config_digest,
            private_config: self.private_config.clone(),
            verified_operations: Arc::new(FederationVerifiedOperationCache::new(capacity)),
            signature_shares: Arc::clone(&self.signature_shares),
        }
    }

    #[cfg(test)]
    pub(super) fn verified_operation_cache_len(&self) -> usize {
        self.verified_operations.len()
    }

    /// Create a runtime federation config from public and local private config.
    pub fn new(
        public_config: FederationConfig,
        private_config: MemberConfigPrivate,
    ) -> Result<Self, Error> {
        public_config.validate()?;
        private_config.validate_against_public(&public_config)?;
        let config_digest = public_config.config_digest_for_validated_config()?;

        Ok(Self {
            public_config,
            config_digest,
            private_config,
            verified_operations: Arc::new(FederationVerifiedOperationCache::new(
                FEDERATION_VERIFIED_OPERATION_CACHE_CAPACITY,
            )),
            signature_shares: Arc::new(Mutex::new(BoundedFifoMap::new(
                FEDERATION_SIGNATURE_SHARE_CACHE_CAPACITY,
            ))),
        })
    }

    pub(super) fn cache_signature_shares(
        &self,
        operation_id: FederationOperationId,
        shares: Vec<FederationSignatureShareRecord>,
    ) {
        if shares.is_empty() {
            return;
        }
        self.signature_shares
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(operation_id, shares);
    }

    pub(super) fn cached_signature_shares(
        &self,
        operation_id: FederationOperationId,
    ) -> Option<Vec<FederationSignatureShareRecord>> {
        self.signature_shares
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&operation_id)
            .cloned()
    }

    /// Public federation config shared by all members.
    #[must_use]
    pub fn public_config(&self) -> &FederationConfig {
        &self.public_config
    }

    /// Keysets for verifying inputs, fees, and mint or swap outputs.
    pub(in crate::mint) fn keysets(&self) -> FederationKeysets<'_> {
        FederationKeysets {
            config: &self.public_config,
            outputs: FederationOutputPolicy::Issued,
        }
    }

    /// Keysets for verifying melt change outputs.
    pub(in crate::mint) fn change_keysets(&self) -> FederationKeysets<'_> {
        FederationKeysets {
            config: &self.public_config,
            outputs: FederationOutputPolicy::MeltChange,
        }
    }

    /// Digest of the public config validated when this runtime was created.
    #[must_use]
    pub fn config_digest(&self) -> FederationConfigDigest {
        self.config_digest
    }

    /// Return the federation's immutable CDK on-chain FROST application.
    pub fn cdk_onchain_application(
        &self,
    ) -> Result<&cdk_common::federation::FederationFrostApplicationConfig, Error> {
        let wallet = self.public_config.frost_wallet.as_ref().ok_or({
            FederationError::AddressAllocationInvalid {
                reason: "federation has no accepted FROST wallet configuration",
            }
        })?;
        wallet.cdk_onchain_application.as_ref().ok_or_else(|| {
            FederationError::AddressAllocationInvalid {
                reason: "federation has no CDK on-chain payment application",
            }
            .into()
        })
    }

    /// Resolve the versioned outgoing settlement policy for an accepted wallet scope.
    pub fn onchain_transaction_settlement_policy(
        &self,
        scope: FederationTransactionScope,
    ) -> Result<FederationTransactionSettlementPolicy, Error> {
        let wallet = self
            .public_config
            .frost_wallet
            .as_ref()
            .ok_or(Error::Internal)?;
        let application = wallet
            .cdk_onchain_application
            .as_ref()
            .ok_or_else(|| Error::Custom("CDK on-chain payments are disabled".to_string()))?;
        if application.root_key_epoch != scope.root_key_epoch
            || application.application_id != scope.application_id
            || application.application_key_epoch != scope.application_key_epoch
            || application.network != scope.network
            || application.fee_policy_version != scope.policy_version
        {
            return Err(Error::Custom(
                "accepted transaction scope has no FROST application policy".to_string(),
            ));
        }
        let observation_policy = self
            .public_config
            .payment_verification_policy(FederationPaymentObservationContext::MeltQuote);
        Ok(FederationTransactionSettlementPolicy::new(
            application.confirmation_policy.minimum_confirmations,
            observation_policy.required_matching_observations(),
        )?)
    }

    /// Build and authorize one consensus-controlled descriptor allocation.
    pub fn address_allocation_operation(
        &self,
        quote: impl Into<String>,
        application_id: FederationFrostApplicationId,
        application_key_epoch: u64,
        keychain: FederationAddressKeychain,
    ) -> Result<FederationOperationEnvelope, Error> {
        let operation = FederationAddressAllocationOperation::new(
            quote,
            application_id,
            application_key_epoch,
            keychain,
        )?;
        self.validate_federated_address_allocation_submission(&operation)?;
        Ok(FederationOperationEnvelope::new(
            self.public_config.federation_id,
            FederationOperation::AddressAllocation(operation),
        )
        .authorize(&self.private_config)?)
    }

    pub(super) fn validate_federated_address_allocation_submission(
        &self,
        operation: &FederationAddressAllocationOperation,
    ) -> Result<(), Error> {
        operation.validate()?;
        let wallet = self.public_config.frost_wallet.as_ref().ok_or({
            FederationError::AddressAllocationInvalid {
                reason: "federation has no accepted FROST wallet configuration",
            }
        })?;
        let cdk_application_matches =
            wallet
                .cdk_onchain_application
                .as_ref()
                .is_some_and(|application| {
                    application.application_id == operation.application_id
                        && application.application_key_epoch == operation.application_key_epoch
                });
        #[cfg(feature = "federation-bark")]
        let bark_recovery_matches =
            cdk_federation_bark::federation_bark_recovery_application(&self.public_config)?
                .is_some_and(|application| {
                    application.application_id() == operation.application_id
                        && application.application_key_epoch() == operation.application_key_epoch
                });
        #[cfg(not(feature = "federation-bark"))]
        let bark_recovery_matches = false;
        if !cdk_application_matches && !bark_recovery_matches {
            return Err(FederationError::AddressAllocationInvalid {
                reason: "allocation references an unknown descriptor application epoch",
            }
            .into());
        }
        #[cfg(feature = "federation-bark")]
        if bark_recovery_matches {
            if (operation.quote.starts_with("bark-exit-")
                || operation.quote.starts_with("bark-cpfp-"))
                && operation.keychain != FederationAddressKeychain::Internal
            {
                return Err(FederationError::AddressAllocationInvalid {
                    reason:
                        "Bark recovery exit/CPFP allocation keys must use the internal keychain",
                }
                .into());
            }
            if operation.quote.starts_with("bark-recovery-reserve/")
                && operation.keychain != FederationAddressKeychain::External
            {
                return Err(FederationError::AddressAllocationInvalid {
                    reason: "Bark recovery reserve allocation keys must use the external keychain",
                }
                .into());
            }
        }
        Ok(())
    }

    /// Build an authenticated operation from one bounded member-local chain observation.
    pub fn chain_observation_operation(
        &self,
        observation: FederationChainObservation,
    ) -> Result<FederationOperationEnvelope, Error> {
        self.validate_federated_chain_observation_submission(&observation)?;
        Ok(self.operation_envelope(FederationOperation::ChainObservation(observation)))
    }

    fn validate_federated_chain_observation_submission(
        &self,
        observation: &FederationChainObservation,
    ) -> Result<(), Error> {
        observation.validate()?;
        self.validate_federation_observer(observation.observer())?;
        if observation.observer() != self.member_id() {
            return Err(FederationError::OperationAuthorMismatch {
                author: self.member_id(),
                claimed_member: observation.observer(),
            }
            .into());
        }
        if let FederationChainObservation::Deposit(observation) = observation {
            let allocation_operation = FederationAddressAllocationOperation::new(
                observation.allocation.quote.clone(),
                observation.allocation.application_id,
                observation.allocation.application_key_epoch,
                observation.allocation.keychain,
            )?;
            self.validate_federated_address_allocation_submission(&allocation_operation)?;
        }
        Ok(())
    }

    fn validate_federation_observer(&self, observer: MemberId) -> Result<(), Error> {
        if self.public_config.members.contains_key(&observer) {
            return Ok(());
        }

        Err(FederationError::UnknownMember {
            member_id: observer,
        }
        .into())
    }

    pub(crate) fn has_active_non_auth_keyset(&self) -> bool {
        self.public_config
            .keysets
            .iter()
            .any(|keyset| keyset.active && keyset.unit != CurrencyUnit::Auth)
    }

    /// Return a new runtime config with a replaced public config.
    pub fn with_public_config(&self, public_config: FederationConfig) -> Result<Self, Error> {
        Self::new(public_config, self.private_config.clone())
    }

    /// Return a validated runtime config view after applying one keyset rotation.
    pub fn apply_keyset_rotation(
        &self,
        operation: &FederationKeysetRotationOperation,
    ) -> Result<Self, Error> {
        let secret_shares = self
            .private_config
            .keyset_secret_shares
            .get(&operation.keyset.id)
            .ok_or(FederationError::MissingPrivateKeyset {
                keyset_id: operation.keyset.id,
            })?;
        operation
            .keyset
            .validate_member_rotation_proof_of_possession(
                self.public_config.federation_id,
                self.private_config.member_id,
                secret_shares,
            )?;
        self.with_public_config(self.public_config.apply_keyset_rotation(operation)?)
    }

    /// Local member private federation config.
    #[must_use]
    pub fn private_config(&self) -> &MemberConfigPrivate {
        &self.private_config
    }

    /// Local member ID.
    #[must_use]
    pub fn member_id(&self) -> MemberId {
        self.private_config.member_id
    }

    /// Federation roster ID.
    #[must_use]
    pub fn federation_id(&self) -> FederationId {
        self.public_config.federation_id
    }

    /// Wrap a federation operation in this mint member's federation envelope.
    ///
    /// # Panics
    ///
    /// Panics if the validated member identity cannot sign the envelope.
    #[must_use]
    pub fn operation_envelope(
        &self,
        operation: FederationOperation,
    ) -> FederationOperationEnvelope {
        FederationOperationEnvelope::new(self.federation_id(), operation)
            .authorize(&self.private_config)
            .expect("validated federation identity key signs operation envelopes")
    }

    /// Stamp this member's envelope with the active AlephBFT `session` and
    /// sign it again, so it is valid for the full window from now.
    ///
    /// An envelope authored by another member keeps its stamp: only its author
    /// can re-stamp it.
    pub fn stamp_operation_envelope(
        &self,
        envelope: FederationOperationEnvelope,
        session: u64,
    ) -> Result<FederationOperationEnvelope, Error> {
        match envelope.authorization {
            Some(authorization) if authorization.author == self.private_config.member_id => {
                Ok(envelope.for_session(session, &self.private_config)?)
            }
            _ => Ok(envelope),
        }
    }

    /// Build the consensus operation for creating a mint quote.
    #[must_use]
    pub fn mint_quote_operation<Q>(
        &self,
        quote: Q,
        request: MintQuoteRequest,
        response: MintQuoteResponse<String>,
    ) -> FederationOperationEnvelope
    where
        Q: ToString,
    {
        let quote = quote.to_string();
        let request_lookup_id = match QuoteId::from_str(&quote) {
            Ok(quote_id) => PaymentIdentifier::QuoteId(quote_id),
            Err(_) => PaymentIdentifier::CustomId(quote.clone()),
        };
        self.mint_quote_operation_with_lookup_id(quote, request_lookup_id, request, response)
    }

    /// Build the consensus operation for creating a mint quote with the
    /// backend's stable payment lookup identifier.
    #[must_use]
    pub fn mint_quote_operation_with_lookup_id<Q>(
        &self,
        quote: Q,
        request_lookup_id: PaymentIdentifier,
        request: MintQuoteRequest,
        response: MintQuoteResponse<String>,
    ) -> FederationOperationEnvelope
    where
        Q: ToString,
    {
        self.operation_envelope(FederationOperation::MintQuote(
            FederationMintQuoteOperation {
                quote: quote.to_string(),
                request_lookup_id,
                request,
                response,
            },
        ))
    }

    /// Validate a federated mint quote before consensus admission.
    ///
    /// This checks only operation-local transcript material. Payment state and
    /// quote persistence remain in accepted consensus apply.
    pub fn validate_federated_mint_quote_submission(
        &self,
        operation: &FederationMintQuoteOperation,
    ) -> Result<(), Error> {
        let _quote_id = quote_id_from_federation(&operation.quote)?;
        validate_payment_method_name(&operation.request.payment_method())?;
        validate_payment_method_name(&operation.response.method())?;
        if operation.request.payment_method() != operation.response.method() {
            return Err(Error::InvalidPaymentMethod);
        }
        if operation.response.quote() != &operation.quote {
            return Err(Error::UnknownQuote);
        }
        if operation.response.request().is_empty() {
            return Err(Error::Custom(
                "federation mint quote response has empty payment request".to_string(),
            ));
        }
        operation.validate()?;

        Ok(())
    }

    /// Build the consensus operation for observing a mint quote payment state.
    #[must_use]
    pub fn mint_quote_payment_observation<Q>(
        &self,
        quote: Q,
        method: PaymentMethod,
        state: MintQuoteState,
        amount_paid: Amount,
        amount_issued: Amount,
        payment_proof: Option<String>,
    ) -> FederationOperationEnvelope
    where
        Q: ToString,
    {
        self.mint_quote_payment_observation_with_metadata(
            quote,
            method,
            state,
            amount_paid,
            amount_issued,
            payment_proof,
            None,
        )
    }

    /// Build the consensus operation for observing a mint quote payment state
    /// with optional backend payment metadata.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn mint_quote_payment_observation_with_metadata<Q>(
        &self,
        quote: Q,
        method: PaymentMethod,
        state: MintQuoteState,
        amount_paid: Amount,
        amount_issued: Amount,
        payment_proof: Option<String>,
        payment_id: Option<PaymentIdentifier>,
    ) -> FederationOperationEnvelope
    where
        Q: ToString,
    {
        self.operation_envelope(FederationOperation::MintQuotePayment(
            FederationMintQuotePaymentObservation {
                quote: quote.to_string(),
                observer: self.member_id(),
                method,
                state,
                amount_paid,
                amount_issued,
                payment_id,
                payment_proof,
            },
        ))
    }

    /// Validate a federated mint quote payment observation before consensus admission.
    ///
    /// This is side-effect free: it verifies structural safety and roster
    /// membership without mutating quote state or recording payment evidence.
    pub fn validate_federated_mint_payment_observation_submission(
        &self,
        observation: &FederationMintQuotePaymentObservation,
    ) -> Result<(), Error> {
        let _quote_id = quote_id_from_federation(&observation.quote)?;
        self.validate_federation_observer(observation.observer)?;
        validate_payment_method_name(&observation.method)?;
        if observation.amount_issued > observation.amount_paid {
            return Err(Error::Custom(
                "federation mint payment observation issues more than was paid".to_string(),
            ));
        }
        FederationOperation::MintQuotePayment(observation.clone())
            .balance_audit()
            .map_err(Error::from)?;

        Ok(())
    }

    /// Build the consensus operation for creating a melt quote.
    pub fn melt_quote_operation<Q>(
        &self,
        quote: Q,
        request: MeltQuoteRequest,
        response: MeltQuoteCreateResponse<QuoteId>,
        metadata: FederationMeltQuoteMetadata,
    ) -> FederationOperationEnvelope
    where
        Q: ToString,
    {
        self.operation_envelope(FederationOperation::MeltQuote(
            FederationMeltQuoteOperation {
                quote: quote.to_string(),
                request,
                response: response.into(),
                metadata,
            },
        ))
    }

    /// Validate a federated melt quote before consensus admission.
    ///
    /// This checks only request-local material. Payment attempts and quote
    /// persistence remain in accepted consensus apply.
    pub fn validate_federated_melt_quote_submission(
        &self,
        operation: &FederationMeltQuoteOperation,
    ) -> Result<(), Error> {
        let _quote_id = quote_id_from_federation(&operation.quote)?;
        validate_payment_method_name(&operation.request.method())?;
        if melt_quote_request_string(&operation.request).is_empty() {
            return Err(Error::Custom(
                "federation melt quote request has empty payment request".to_string(),
            ));
        }
        let quote = operation.into_melt_quote(quote_id_from_federation(&operation.quote)?)?;
        ensure_melt_quote_matches_request(&quote, &operation.request)?;
        self.validate_federated_onchain_melt_quote_policy(&quote, operation)?;

        Ok(())
    }

    fn validate_federated_onchain_melt_quote_policy(
        &self,
        quote: &cdk_common::mint::MeltQuote,
        operation: &FederationMeltQuoteOperation,
    ) -> Result<(), Error> {
        let cdk_common::mint::MeltPaymentRequest::Onchain { address } = &quote.request else {
            return Ok(());
        };
        if self.public_config().frost_wallet.is_none() {
            return Ok(());
        }
        let application = self.cdk_onchain_application()?;
        if quote.unit != CurrencyUnit::Sat {
            return Err(FederationError::TransactionProposalInvalid {
                reason: "FROST on-chain melt quotes must use sat units",
            }
            .into());
        }
        let unchecked = cdk_common::bitcoin::Address::<
            cdk_common::bitcoin::address::NetworkUnchecked,
        >::from_str(address)
        .map_err(|_| FederationError::TransactionProposalInvalid {
            reason: "on-chain melt destination address is invalid",
        })?;
        let destination = unchecked
            .require_network(application.network)
            .map_err(|_| FederationError::TransactionProposalInvalid {
                reason: "on-chain melt destination uses the wrong Bitcoin network",
            })?;
        if destination.script_pubkey().is_op_return() {
            return Err(FederationError::TransactionProposalInvalid {
                reason: "on-chain melt destination script cannot be OP_RETURN",
            }
            .into());
        }
        let policy =
            super::FederationOnchainTransactionPolicy::for_version(application.fee_policy_version)?;
        if let Some(blocks) = operation.metadata.estimated_blocks {
            if !policy.permits_fee_target(blocks) {
                return Err(FederationError::TransactionProposalInvalid {
                    reason: "on-chain melt quote confirmation target is not permitted by policy",
                }
                .into());
            }
        }
        for option in quote.fee_options() {
            if option.fee_index > 255 {
                return Err(FederationError::TransactionProposalInvalid {
                    reason: "on-chain melt quote fee index exceeds maximum tier",
                }
                .into());
            }
            if !policy.permits_fee_target(option.estimated_blocks) {
                return Err(FederationError::TransactionProposalInvalid {
                    reason:
                        "on-chain melt quote fee option confirmation target is not permitted by policy",
                }
                .into());
            }
        }
        Ok(())
    }

    /// Validate a federated melt quote payment observation before consensus admission.
    ///
    /// This is side-effect free: it verifies structural safety and roster
    /// membership without mutating quote state or attempting external payment.
    pub fn validate_federated_melt_payment_observation_submission(
        &self,
        observation: &FederationMeltQuotePaymentObservation,
    ) -> Result<(), Error> {
        let _quote_id = quote_id_from_federation(&observation.quote)?;
        self.validate_federation_observer(observation.observer)?;
        validate_payment_method_name(&observation.method)?;
        FederationOperation::MeltQuotePayment(observation.clone())
            .balance_audit()
            .map_err(Error::from)?;

        Ok(())
    }

    /// Validate side-effect-free federation operation admission rules.
    ///
    /// This protects consensus submission paths with the same pure checks used
    /// by wallet-facing operation builders. Accepted-state apply remains the
    /// authoritative validity decision against ordered quote and proof state.
    pub fn validate_federated_operation_submission(
        &self,
        operation: &FederationOperation,
    ) -> Result<(), Error> {
        match operation {
            FederationOperation::AddressAllocation(operation) => {
                self.validate_federated_address_allocation_submission(operation)
            }
            FederationOperation::ChainObservation(observation) => {
                observation.validate()?;
                self.validate_federation_observer(observation.observer())
            }
            FederationOperation::MintQuote(operation) => {
                self.validate_federated_mint_quote_submission(operation)
            }
            FederationOperation::MintQuotePayment(observation) => {
                self.validate_federated_mint_payment_observation_submission(observation)
            }
            FederationOperation::MeltQuote(operation) => {
                self.validate_federated_melt_quote_submission(operation)
            }
            FederationOperation::MeltQuotePayment(observation) => {
                self.validate_federated_melt_payment_observation_submission(observation)
            }
            FederationOperation::Mint(operation) => {
                self.validate_federated_mint_operation_submission(operation)
            }
            FederationOperation::Melt(operation) => {
                self.validate_federated_melt_operation_submission(operation)
            }
            FederationOperation::Swap(operation) => {
                self.validate_federated_swap_operation_submission(operation)
            }
            FederationOperation::KeysetRotation(operation) => {
                self.validate_federated_keyset_rotation_submission(operation)
            }
            FederationOperation::TransactionProposal(proposal) => {
                proposal.validate()?;
                self.validate_federation_observer(proposal.proposer)
            }
            FederationOperation::TransactionSigned(_) => Ok(()),
            FederationOperation::TransactionBroadcastIntent(intent) => {
                intent.settlement_policy.validate()?;
                Ok(())
            }
            FederationOperation::TransactionBroadcastObservation(observation) => {
                observation.validate()?;
                self.validate_federation_observer(observation.observer)
            }
            #[cfg(feature = "federation-bark")]
            FederationOperation::Application(_) => {
                let operation = validate_federation_bark_operation(operation)?;
                operation.validate()?;
                let evidence_certificate = match &operation {
                    FederationBarkOperation::ActionTransition(transition) => {
                        transition.evidence_certificate.as_deref()
                    }
                    FederationBarkOperation::ActionPlan(plan) => plan
                        .certified_receive_htlcs()
                        .map(|certified| &certified.certificate),
                    FederationBarkOperation::EvidenceCertificate(certificate) => Some(certificate),
                    FederationBarkOperation::ReceiveIntent(_)
                    | FederationBarkOperation::ReceivePrepared(_)
                    | FederationBarkOperation::MemberObservation(_) => None,
                };
                if let Some(certificate) = evidence_certificate {
                    self.validate_bark_evidence_certificate(certificate)?;
                }
                if let Some(author) = operation.claimed_author() {
                    self.validate_federation_observer(author)?;
                }
                if let FederationBarkOperation::ReceiveIntent(intent) = &operation {
                    intent.validate_secret_acknowledgements(&self.public_config)?;
                }
                Ok(())
            }
            #[cfg(not(feature = "federation-bark"))]
            FederationOperation::Application(_) => {
                Err(FederationError::ApplicationOperationInvalid {
                    reason: "federation application support is disabled",
                }
                .into())
            }
        }
    }

    #[cfg(feature = "federation-bark")]
    fn validate_bark_evidence_certificate(
        &self,
        certificate: &FederationBarkEvidenceCertificate,
    ) -> Result<(), Error> {
        super::projection::verify_bark_evidence_certificate(&self.public_config, certificate)
    }

    /// Validate outputs against the active v3/BLS aggregate keysets.
    pub fn validate_output_keysets(&self, outputs: &[BlindedMessage]) -> Result<(), Error> {
        Mint::check_outputs_unique(outputs)?;
        Ok(self.public_config.validate_blinded_outputs(outputs)?)
    }

    /// Validate outputs from a swap request.
    pub fn validate_swap_outputs(&self, request: &SwapRequest) -> Result<(), Error> {
        self.validate_output_keysets(request.outputs())
    }

    /// Validate outputs from a restore request.
    pub fn validate_restore_outputs(&self, request: &RestoreRequest) -> Result<(), Error> {
        Ok(self
            .public_config
            .validate_blinded_restore_outputs(&request.outputs)?)
    }

    /// Validate change outputs from a melt request.
    pub fn validate_melt_change_outputs(
        &self,
        request: &MeltRequest<QuoteId>,
    ) -> Result<(), Error> {
        match request.outputs() {
            Some(outputs) => {
                Mint::check_outputs_unique(outputs)?;
                Ok(self
                    .public_config
                    .validate_blinded_change_outputs(outputs)?)
            }
            None => Ok(()),
        }
    }

    /// Validate proof secret and witness content before consensus admission.
    pub fn validate_proof_content_bounds(proofs: &Proofs) -> Result<(), Error> {
        validate_proof_content_bounds(proofs)
    }

    /// Verify spent proofs against the federation aggregate BLS keysets.
    pub fn verify_proofs(&self, proofs: &Proofs) -> Result<(), Error> {
        if proofs.len() < FEDERATION_BLS_PROOF_BATCH_MIN {
            for proof in proofs {
                cdk_common::dhke::verify_bls_message(
                    self.aggregate_public_key_for_proof(proof)?,
                    proof.c,
                    proof.secret.as_bytes(),
                )?;
            }
            return Ok(());
        }

        let mint_pubkeys = proofs
            .iter()
            .map(|proof| self.aggregate_public_key_for_proof(proof))
            .collect::<Result<Vec<_>, _>>()?;
        let signatures = proofs.iter().map(|proof| proof.c).collect::<Vec<_>>();
        let messages = proofs
            .iter()
            .map(|proof| proof.secret.as_bytes())
            .collect::<Vec<_>>();
        cdk_common::dhke::batch_verify_bls_messages(&mint_pubkeys, &signatures, &messages)?;
        Ok(())
    }

    fn aggregate_public_key_for_proof(
        &self,
        proof: &cdk_common::Proof,
    ) -> Result<PublicKey, Error> {
        if proof.keyset_id.get_version() != cdk_common::nuts::KeySetVersion::Version02 {
            return Err(FederationError::InvalidFederatedKeysetVersion {
                keyset_id: proof.keyset_id,
            }
            .into());
        }

        let keyset = self
            .public_config
            .keysets
            .iter()
            .find(|keyset| keyset.id == proof.keyset_id)
            .ok_or(FederationError::UnknownFederatedKeyset {
                keyset_id: proof.keyset_id,
            })?;
        let aggregate_key = keyset.aggregate_keys.get(&proof.amount).ok_or(
            FederationError::UnknownFederatedKeysetAmount {
                keyset_id: keyset.id,
                amount: proof.amount,
            },
        )?;

        if proof.dleq.is_some() {
            return Err(cdk_common::dhke::Error::TokenNotVerified.into());
        }

        Ok(PublicKey::from(*aggregate_key))
    }

    pub(in crate::mint) fn verify_proofs_with_performance_context(
        &self,
        proofs: &Proofs,
        context: FederationProofVerificationContext,
    ) -> Result<(), Error> {
        #[cfg(feature = "prometheus")]
        let started_at = Instant::now();
        let result = self.verify_proofs(proofs);
        #[cfg(feature = "prometheus")]
        {
            let (work, operation) = context.performance_labels();
            cdk_prometheus::METRICS.record_federation_performance_work(
                work,
                u64::try_from(proofs.len()).unwrap_or(u64::MAX),
            );
            cdk_prometheus::METRICS.record_federation_performance_operation(
                operation,
                cdk_prometheus::FederationPerformanceOutcome::from_success(result.is_ok()),
                started_at.elapsed().as_secs_f64(),
            );
        }
        #[cfg(not(feature = "prometheus"))]
        let _ = context;
        result
    }

    /// Build the consensus operation for signing mint outputs.
    pub fn mint_operation(&self, input: MintInput) -> Result<FederationOperationEnvelope, Error> {
        self.validate_federated_mint_submission(&input)?;
        Ok(
            self.operation_envelope(FederationOperation::Mint(FederationMintOperation {
                request: mint_request_from_input(input),
            })),
        )
    }

    /// Validate a federated mint submission before consensus admission.
    ///
    /// This validation is intentionally side-effect free: it may reject malformed
    /// wallet requests, but it must not persist state or create signature shares.
    pub fn validate_federated_mint_submission(&self, input: &MintInput) -> Result<(), Error> {
        input.validate()?;
        if input.outputs().len() > cdk_common::federation::FEDERATION_MAX_OUTPUTS {
            return Err(Error::MaxOutputsExceeded {
                actual: input.outputs().len(),
                max: cdk_common::federation::FEDERATION_MAX_OUTPUTS,
            });
        }
        self.validate_output_keysets(input.outputs())
    }

    /// Validate a federated mint operation envelope before consensus admission.
    pub fn validate_federated_mint_operation_submission(
        &self,
        operation: &FederationMintOperation,
    ) -> Result<(), Error> {
        let input = mint_input_from_federation_request(&operation.request)?;
        self.validate_federated_mint_submission(&input)
    }

    fn verified_operation_cache_key(
        &self,
        operation_id: FederationOperationId,
        proofs: &[Proof],
    ) -> VerifiedOperationCacheKey {
        VerifiedOperationCacheKey {
            operation_id,
            config_digest: self.config_digest,
            proofs_digest: proofs_verification_digest(proofs),
        }
    }

    /// Return true when `proofs` for `operation_id` were already cryptographically
    /// verified by this member against this exact `config_digest`.
    #[must_use]
    pub fn is_operation_proofs_verified(
        &self,
        operation_id: FederationOperationId,
        proofs: &[Proof],
    ) -> bool {
        self.verified_operations
            .is_proofs_verified(self.verified_operation_cache_key(operation_id, proofs))
    }

    /// Return true when static admission (outputs, bounds, uniqueness, BLS proofs,
    /// and spending conditions) for `operation_id` already succeeded against this
    /// exact `config_digest`.
    #[must_use]
    pub fn is_operation_admission_verified(
        &self,
        operation_id: FederationOperationId,
        proofs: &[Proof],
    ) -> bool {
        self.verified_operations
            .is_admission_verified(self.verified_operation_cache_key(operation_id, proofs))
    }

    /// Record that `proofs` for `operation_id` were cryptographically verified
    /// by this member against this exact `config_digest`.
    pub fn record_verified_operation_proofs(
        &self,
        operation_id: FederationOperationId,
        proofs: &[Proof],
    ) {
        self.verified_operations.insert(
            self.verified_operation_cache_key(operation_id, proofs),
            false,
        );
    }

    /// Record that full static admission (including BLS proof verification) for
    /// `operation_id` succeeded on this member against this exact `config_digest`.
    pub fn record_verified_operation_admission(
        &self,
        operation_id: FederationOperationId,
        proofs: &[Proof],
    ) {
        self.verified_operations.insert(
            self.verified_operation_cache_key(operation_id, proofs),
            true,
        );
    }

    /// Verify spent proofs for `operation_id`, skipping BLS pairings when this
    /// member already verified the exact `(operation_id, config_digest, proofs)`.
    pub fn verify_proofs_for_operation(
        &self,
        operation_id: FederationOperationId,
        proofs: &Proofs,
    ) -> Result<(), Error> {
        if self.is_operation_proofs_verified(operation_id, proofs) {
            return Ok(());
        }
        self.verify_proofs(proofs)?;
        self.record_verified_operation_proofs(operation_id, proofs);
        Ok(())
    }

    pub(in crate::mint) fn verify_proofs_for_operation_with_performance_context(
        &self,
        operation_id: FederationOperationId,
        proofs: &Proofs,
        context: FederationProofVerificationContext,
    ) -> Result<(), Error> {
        if self.is_operation_proofs_verified(operation_id, proofs) {
            return Ok(());
        }
        self.verify_proofs_with_performance_context(proofs, context)?;
        self.record_verified_operation_proofs(operation_id, proofs);
        Ok(())
    }

    /// Pre-verify all uncached Swap/Melt input proofs across a finalized unit off
    /// the async worker threads using one unit-wide batched BLS pairing check.
    ///
    /// Valid operations are recorded in the per-config verified-operation cache
    /// so subsequent apply-loop calls avoid redundant BLS verification. If any
    /// proof in the unit is invalid, this falls back to per-operation verification
    /// so valid sibling operations still cache while invalid operations remain
    /// uncached and fail deterministically during apply.
    pub async fn preverify_journal_entries(
        self: &Arc<Self>,
        entries: &[FederationJournalEntry],
    ) -> Result<(), Error> {
        let mut uncached: Vec<(FederationOperationId, Proofs)> = Vec::new();
        for entry in entries {
            let proofs = match &entry.envelope.operation {
                FederationOperation::Swap(operation) => operation.request.inputs(),
                FederationOperation::Melt(operation) => operation.request.inputs(),
                _ => continue,
            };
            if proofs.is_empty() || self.is_operation_proofs_verified(entry.operation_id, proofs) {
                continue;
            }
            uncached.push((entry.operation_id, proofs.clone()));
        }
        if uncached.is_empty() {
            return Ok(());
        }

        let config = Arc::clone(self);
        run_blocking(move || {
            let total_proofs: usize = uncached.iter().map(|(_, proofs)| proofs.len()).sum();
            let batch_verified = if total_proofs >= FEDERATION_BLS_PROOF_BATCH_MIN {
                let mut mint_pubkeys = Vec::with_capacity(total_proofs);
                let mut signatures = Vec::with_capacity(total_proofs);
                let mut messages = Vec::with_capacity(total_proofs);
                let mut all_keys_resolved = true;
                'collect: for (_, proofs) in &uncached {
                    for proof in proofs {
                        match config.aggregate_public_key_for_proof(proof) {
                            Ok(pubkey) => {
                                mint_pubkeys.push(pubkey);
                                signatures.push(proof.c);
                                messages.push(proof.secret.as_bytes());
                            }
                            Err(_) => {
                                all_keys_resolved = false;
                                break 'collect;
                            }
                        }
                    }
                }
                all_keys_resolved
                    && cdk_common::dhke::batch_verify_bls_messages(
                        &mint_pubkeys,
                        &signatures,
                        &messages,
                    )
                    .is_ok()
            } else {
                false
            };

            if batch_verified {
                for (operation_id, proofs) in &uncached {
                    config.record_verified_operation_proofs(*operation_id, proofs);
                }
                return Ok(());
            }

            // Per-operation fallback isolates any invalid proof so valid
            // sibling operations in the same unit still benefit from caching.
            for (operation_id, proofs) in &uncached {
                if config.verify_proofs(proofs).is_ok() {
                    config.record_verified_operation_proofs(*operation_id, proofs);
                }
            }
            Ok(())
        })
        .await
    }

    /// Sign the outputs of an accepted operation into local threshold BLS signature shares.
    ///
    /// The journal entry is the signing authority: outputs that the accepted
    /// operation does not commit to are refused. `operation` labels the
    /// signing latency metric.
    pub(in crate::mint) fn sign_accepted_outputs(
        &self,
        entry: &FederationJournalEntry,
        outputs: &[BlindedMessage],
        operation: &'static str,
    ) -> Result<FederationBlindSignatureShareSet, Error> {
        #[cfg(feature = "prometheus")]
        let started = Instant::now();
        let request = FederationAcceptedSigningRequest::from_journal_entry_with_config_digest(
            self.config_digest,
            entry,
            outputs,
        )?;
        let result = self
            .private_config
            .sign_accepted_blinded_messages_with_config_digest(
                &self.public_config,
                self.config_digest,
                &request,
            );
        #[cfg(feature = "prometheus")]
        cdk_prometheus::METRICS.record_federation_signing_share_latency(
            &self.member_id().to_string(),
            operation,
            started.elapsed().as_secs_f64(),
        );
        #[cfg(not(feature = "prometheus"))]
        let _ = operation;
        Ok(result?)
    }

    /// Sign accepted outputs off the async worker threads.
    pub async fn sign_accepted_outputs_async(
        self: &Arc<Self>,
        entry: FederationJournalEntry,
        outputs: Vec<BlindedMessage>,
        operation: &'static str,
    ) -> Result<FederationBlindSignatureShareSet, Error> {
        let config = Arc::clone(self);
        run_blocking(move || config.sign_accepted_outputs(&entry, &outputs, operation)).await
    }

    /// Sign a batch of accepted operations off the async worker threads.
    ///
    /// Intended for pre-signing accepted outputs of a finalized unit outside
    /// the database write transaction while preserving per-operation error
    /// isolation.
    pub async fn batch_sign_accepted_outputs(
        self: &Arc<Self>,
        requests: Vec<(FederationJournalEntry, Vec<BlindedMessage>, &'static str)>,
    ) -> Result<Vec<Result<FederationBlindSignatureShareSet, Error>>, Error> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let config = Arc::clone(self);
        run_blocking(move || {
            let mut results = Vec::with_capacity(requests.len());
            for (entry, outputs, operation) in requests {
                results.push(config.sign_accepted_outputs(&entry, &outputs, operation));
            }
            Ok(results)
        })
        .await
    }

    /// Sign an accepted mint operation into local threshold BLS signature shares.
    pub fn mint_signature_shares(
        &self,
        entry: &FederationJournalEntry,
        input: &MintInput,
    ) -> Result<FederationBlindSignatureShareSet, Error> {
        self.sign_accepted_outputs(entry, input.outputs(), "mint")
    }

    /// Convert an accepted mint operation into this member's wallet-facing share response.
    pub fn mint_share_response(
        &self,
        entry: &FederationJournalEntry,
        input: &MintInput,
    ) -> Result<MintResponse, Error> {
        let share_set = self.mint_signature_shares(entry, input)?;
        Ok(MintResponse {
            signatures: federation_share_signatures(share_set),
        })
    }

    /// Sign a wall-clock attestation with this member's identity key.
    pub fn sign_time_attestation(
        &self,
        timestamp: u64,
    ) -> Result<FederationTimeAttestation, Error> {
        Ok(FederationTimeAttestation::sign(
            self.public_config.federation_id,
            &self.private_config,
            timestamp,
        )?)
    }

    fn resolve_evaluation_time_with_attestations(
        &self,
        now: u64,
        peer_attestations: Vec<FederationTimeAttestation>,
    ) -> Result<(u64, Vec<FederationTimeAttestation>), Error> {
        const MAX_FUTURE_DRIFT_SECS: u64 = 60;
        let max_allowed = now.saturating_add(MAX_FUTURE_DRIFT_SECS);
        let required = usize::from(self.public_config.threshold_params.signature_threshold);

        let mut by_member = std::collections::BTreeMap::new();
        let self_attestation = self.sign_time_attestation(now)?;
        by_member.insert(self_attestation.member_id, self_attestation);

        for attestation in peer_attestations {
            if attestation.timestamp > max_allowed {
                continue;
            }
            if attestation.verify(&self.public_config).is_err() {
                continue;
            }
            by_member
                .entry(attestation.member_id)
                .and_modify(|existing: &mut FederationTimeAttestation| {
                    if attestation.timestamp > existing.timestamp {
                        *existing = attestation.clone();
                    }
                })
                .or_insert(attestation);
        }

        let mut valid: Vec<FederationTimeAttestation> = by_member.into_values().collect();
        if valid.len() < required {
            return Err(FederationError::OperationStateInvalid {
                reason: "insufficient member time attestations to unlock locktime",
            }
            .into());
        }
        valid.sort_by(|a, b| {
            b.timestamp
                .cmp(&a.timestamp)
                .then_with(|| a.member_id.cmp(&b.member_id))
        });
        valid.truncate(required);
        let evaluation_time = valid
            .iter()
            .map(|attestation| attestation.timestamp)
            .min()
            .unwrap_or(now);
        verify_evaluation_time_attestations(&self.public_config, Some(evaluation_time), &valid)?;
        Ok((evaluation_time, valid))
    }

    /// Build the consensus operation for spending proofs against a melt quote.
    pub fn melt_operation(
        &self,
        request: MeltRequest<QuoteId>,
    ) -> Result<FederationOperationEnvelope, Error> {
        self.melt_operation_with_time_attestations(request, Vec::new())
    }

    /// Build the consensus melt operation with peer-signed time attestations
    /// for locktime-gated inputs.
    pub fn melt_operation_with_time_attestations(
        &self,
        request: MeltRequest<QuoteId>,
        time_attestations: Vec<FederationTimeAttestation>,
    ) -> Result<FederationOperationEnvelope, Error> {
        let now = crate::util::unix_time();
        let (evaluation_time, evaluation_time_attestations) =
            if request.verify_spending_conditions_at(0).is_ok() {
                (None, Vec::new())
            } else {
                let (ts, attestations) =
                    self.resolve_evaluation_time_with_attestations(now, time_attestations)?;
                (Some(ts), attestations)
            };
        self.validate_federated_melt_submission_with_context_at(
            &request,
            FederationProofVerificationContext::MeltBuilder,
            evaluation_time.unwrap_or(0),
        )?;
        let mut consensus_request = MeltRequest::new(
            request.quote().to_string(),
            request.inputs().clone(),
            request.outputs().clone(),
        )
        .prefer_async(request.is_prefer_async());
        if let Some(fee_index) = request.selected_fee_index() {
            consensus_request = consensus_request.fee_index(fee_index);
        }

        let envelope =
            self.operation_envelope(FederationOperation::Melt(FederationMeltOperation {
                request: consensus_request,
                evaluation_time,
                evaluation_time_attestations,
            }));
        let operation_id = envelope.operation_id()?;
        if let FederationOperation::Melt(ref melt) = envelope.operation {
            self.record_verified_operation_admission(operation_id, melt.request.inputs());
        }
        Ok(envelope)
    }

    /// Build the consensus melt operation off the async worker threads.
    pub async fn melt_operation_async(
        self: &Arc<Self>,
        request: MeltRequest<QuoteId>,
    ) -> Result<FederationOperationEnvelope, Error> {
        let config = Arc::clone(self);
        run_blocking(move || config.melt_operation(request)).await
    }

    /// Build the consensus melt operation with peer time attestations off the
    /// async worker threads.
    pub async fn melt_operation_with_time_attestations_async(
        self: &Arc<Self>,
        request: MeltRequest<QuoteId>,
        time_attestations: Vec<FederationTimeAttestation>,
    ) -> Result<FederationOperationEnvelope, Error> {
        let config = Arc::clone(self);
        run_blocking(move || {
            config.melt_operation_with_time_attestations(request, time_attestations)
        })
        .await
    }

    /// Build an authorized consensus operation for a validated on-chain proposal.
    pub fn transaction_proposal_operation(
        &self,
        proposal: FederationTransactionProposal,
    ) -> Result<FederationOperationEnvelope, Error> {
        proposal.validate()?;
        self.validate_federation_observer(proposal.proposer)?;
        if proposal.proposer != self.member_id() {
            return Err(FederationError::OperationAuthorMismatch {
                author: self.member_id(),
                claimed_member: proposal.proposer,
            }
            .into());
        }
        Ok(self.operation_envelope(FederationOperation::TransactionProposal(proposal)))
    }

    /// Build an authorized consensus operation for one exact signed transaction.
    pub fn transaction_signed_operation(
        &self,
        signed: FederationSignedTransaction,
    ) -> FederationOperationEnvelope {
        self.operation_envelope(FederationOperation::TransactionSigned(signed))
    }

    /// Build an authorized consensus operation that precedes network broadcast.
    pub fn transaction_broadcast_intent_operation(
        &self,
        intent: FederationTransactionBroadcastIntent,
    ) -> FederationOperationEnvelope {
        self.operation_envelope(FederationOperation::TransactionBroadcastIntent(intent))
    }

    /// Build an authenticated local-backend broadcast observation.
    pub fn transaction_broadcast_observation_operation(
        &self,
        observation: FederationTransactionBroadcastObservation,
    ) -> Result<FederationOperationEnvelope, Error> {
        observation.validate()?;
        if observation.observer != self.member_id() {
            return Err(FederationError::OperationAuthorMismatch {
                author: self.member_id(),
                claimed_member: observation.observer,
            }
            .into());
        }
        Ok(
            self.operation_envelope(FederationOperation::TransactionBroadcastObservation(
                observation,
            )),
        )
    }

    /// Validate a federated melt submission before consensus admission.
    ///
    /// This checks only request-local material. Quote state, proof state, payment
    /// attempts, and change signing remain in accepted consensus apply.
    pub fn validate_federated_melt_submission(
        &self,
        request: &MeltRequest<QuoteId>,
    ) -> Result<(), Error> {
        self.validate_federated_melt_submission_with_context_at(
            request,
            FederationProofVerificationContext::MeltAdmission,
            crate::util::unix_time(),
        )
    }

    fn validate_federated_melt_submission_with_context_at(
        &self,
        request: &MeltRequest<QuoteId>,
        context: FederationProofVerificationContext,
        evaluation_time: u64,
    ) -> Result<(), Error> {
        self.validate_melt_change_outputs(request)?;
        if request.inputs().len() > cdk_common::federation::FEDERATION_MAX_INPUTS {
            return Err(Error::MaxInputsExceeded {
                actual: request.inputs().len(),
                max: cdk_common::federation::FEDERATION_MAX_INPUTS,
            });
        }
        if let Some(outputs) = request.outputs() {
            if outputs.len() > cdk_common::federation::FEDERATION_MAX_OUTPUTS {
                return Err(Error::MaxOutputsExceeded {
                    actual: outputs.len(),
                    max: cdk_common::federation::FEDERATION_MAX_OUTPUTS,
                });
            }
        }
        Self::validate_proof_content_bounds(request.inputs())?;
        Mint::check_inputs_unique(request.inputs())?;
        self.verify_proofs_with_performance_context(request.inputs(), context)?;
        request.verify_spending_conditions_at(evaluation_time)?;
        Ok(())
    }

    fn validate_locktime_evaluation_time(evaluation_time: Option<u64>) -> Result<(), Error> {
        const MAX_FUTURE_DRIFT_SECS: u64 = 60;
        if let Some(ts) = evaluation_time {
            if ts > crate::util::unix_time().saturating_add(MAX_FUTURE_DRIFT_SECS) {
                return Err(Error::NUT11(
                    cdk_common::nut11::Error::SpendConditionsNotMet,
                ));
            }
        }
        Ok(())
    }

    /// Validate a federated melt operation envelope before consensus admission.
    pub fn validate_federated_melt_operation_submission(
        &self,
        operation: &FederationMeltOperation,
    ) -> Result<(), Error> {
        Self::validate_locktime_evaluation_time(operation.evaluation_time)?;
        verify_evaluation_time_attestations(
            &self.public_config,
            operation.evaluation_time,
            &operation.evaluation_time_attestations,
        )?;
        let request: MeltRequest<QuoteId> = operation.request.clone().try_into()?;
        self.validate_federated_melt_submission_with_context_at(
            &request,
            FederationProofVerificationContext::MeltAdmission,
            operation.evaluation_time(),
        )
    }

    /// Validate a federated melt operation envelope off the async worker threads.
    pub async fn validate_federated_melt_operation_submission_async(
        self: &Arc<Self>,
        operation: FederationMeltOperation,
    ) -> Result<(), Error> {
        let config = Arc::clone(self);
        run_blocking(move || config.validate_federated_melt_operation_submission(&operation)).await
    }

    /// Build the consensus operation for signing swap outputs.
    pub fn swap_operation(
        &self,
        request: SwapRequest,
    ) -> Result<FederationOperationEnvelope, Error> {
        self.swap_operation_with_time_attestations(request, Vec::new())
    }

    /// Build the consensus swap operation with peer-signed time attestations
    /// for locktime-gated inputs.
    pub fn swap_operation_with_time_attestations(
        &self,
        request: SwapRequest,
        time_attestations: Vec<FederationTimeAttestation>,
    ) -> Result<FederationOperationEnvelope, Error> {
        let now = crate::util::unix_time();
        let (evaluation_time, evaluation_time_attestations) =
            if request.verify_spending_conditions_at(0).is_ok() {
                (None, Vec::new())
            } else {
                let (ts, attestations) =
                    self.resolve_evaluation_time_with_attestations(now, time_attestations)?;
                (Some(ts), attestations)
            };
        self.validate_federated_swap_submission_with_context_at(
            &request,
            FederationProofVerificationContext::SwapBuilder,
            evaluation_time.unwrap_or(0),
        )?;
        let envelope =
            self.operation_envelope(FederationOperation::Swap(FederationSwapOperation {
                request,
                evaluation_time,
                evaluation_time_attestations,
            }));
        let operation_id = envelope.operation_id()?;
        if let FederationOperation::Swap(ref swap) = envelope.operation {
            self.record_verified_operation_admission(operation_id, swap.request.inputs());
        }
        Ok(envelope)
    }

    /// Build the consensus swap operation off the async worker threads.
    pub async fn swap_operation_async(
        self: &Arc<Self>,
        request: SwapRequest,
    ) -> Result<FederationOperationEnvelope, Error> {
        let config = Arc::clone(self);
        run_blocking(move || config.swap_operation(request)).await
    }

    /// Build the consensus swap operation with peer time attestations off the
    /// async worker threads.
    pub async fn swap_operation_with_time_attestations_async(
        self: &Arc<Self>,
        request: SwapRequest,
        time_attestations: Vec<FederationTimeAttestation>,
    ) -> Result<FederationOperationEnvelope, Error> {
        let config = Arc::clone(self);
        run_blocking(move || {
            config.swap_operation_with_time_attestations(request, time_attestations)
        })
        .await
    }

    /// Validate a federated swap submission before consensus admission.
    ///
    /// This is a pure admission check. It does not inspect or mutate local proof
    /// state; accepted consensus apply is still the authoritative spend gate.
    pub fn validate_federated_swap_submission(&self, request: &SwapRequest) -> Result<(), Error> {
        self.validate_federated_swap_submission_with_context_at(
            request,
            FederationProofVerificationContext::SwapAdmission,
            crate::util::unix_time(),
        )
    }

    /// Validate a federated swap submission off the async worker threads.
    pub async fn validate_federated_swap_submission_async(
        self: &Arc<Self>,
        request: SwapRequest,
    ) -> Result<(), Error> {
        let config = Arc::clone(self);
        run_blocking(move || config.validate_federated_swap_submission(&request)).await
    }

    /// Validate a federated swap operation envelope before consensus admission.
    pub fn validate_federated_swap_operation_submission(
        &self,
        operation: &FederationSwapOperation,
    ) -> Result<(), Error> {
        Self::validate_locktime_evaluation_time(operation.evaluation_time)?;
        verify_evaluation_time_attestations(
            &self.public_config,
            operation.evaluation_time,
            &operation.evaluation_time_attestations,
        )?;
        self.validate_federated_swap_submission_with_context_at(
            &operation.request,
            FederationProofVerificationContext::SwapAdmission,
            operation.evaluation_time(),
        )
    }

    /// Validate a federated swap operation envelope off the async worker threads.
    pub async fn validate_federated_swap_operation_submission_async(
        self: &Arc<Self>,
        operation: FederationSwapOperation,
    ) -> Result<(), Error> {
        let config = Arc::clone(self);
        run_blocking(move || config.validate_federated_swap_operation_submission(&operation)).await
    }

    fn validate_federated_swap_submission_with_context_at(
        &self,
        request: &SwapRequest,
        context: FederationProofVerificationContext,
        evaluation_time: u64,
    ) -> Result<(), Error> {
        self.validate_swap_outputs(request)?;
        if request.inputs().len() > cdk_common::federation::FEDERATION_MAX_INPUTS {
            return Err(Error::MaxInputsExceeded {
                actual: request.inputs().len(),
                max: cdk_common::federation::FEDERATION_MAX_INPUTS,
            });
        }
        if request.outputs().len() > cdk_common::federation::FEDERATION_MAX_OUTPUTS {
            return Err(Error::MaxOutputsExceeded {
                actual: request.outputs().len(),
                max: cdk_common::federation::FEDERATION_MAX_OUTPUTS,
            });
        }
        Self::validate_proof_content_bounds(request.inputs())?;
        Mint::check_inputs_unique(request.inputs())?;
        self.verify_proofs_with_performance_context(request.inputs(), context)?;
        request.verify_spending_conditions_at(evaluation_time)?;
        Ok(())
    }

    /// Validate a federated keyset rotation operation before consensus admission.
    pub fn validate_federated_keyset_rotation_submission(
        &self,
        operation: &FederationKeysetRotationOperation,
    ) -> Result<(), Error> {
        self.apply_keyset_rotation(operation)?;
        Ok(())
    }

    /// Sign an accepted swap operation into local threshold BLS signature shares.
    pub fn swap_signature_shares(
        &self,
        entry: &FederationJournalEntry,
        request: &SwapRequest,
    ) -> Result<FederationBlindSignatureShareSet, Error> {
        self.sign_accepted_outputs(entry, request.outputs(), "swap")
    }

    /// Convert an accepted swap operation into this member's wallet-facing share response.
    pub fn swap_share_response(
        &self,
        entry: &FederationJournalEntry,
        request: &SwapRequest,
    ) -> Result<SwapResponse, Error> {
        let share_set = self.swap_signature_shares(entry, request)?;
        Ok(SwapResponse {
            signatures: federation_share_signatures(share_set),
        })
    }
}

#[cfg(all(test, feature = "prometheus"))]
mod performance_instrumentation_tests {
    use std::collections::HashSet;

    use super::FederationProofVerificationContext;

    #[test]
    fn proof_verification_contexts_have_distinct_fixed_metric_labels() {
        let contexts = [
            FederationProofVerificationContext::SwapBuilder,
            FederationProofVerificationContext::SwapAdmission,
            FederationProofVerificationContext::SwapApply,
            FederationProofVerificationContext::MeltBuilder,
            FederationProofVerificationContext::MeltAdmission,
            FederationProofVerificationContext::MeltApply,
        ];
        let mut work = HashSet::new();
        let mut operations = HashSet::new();

        for context in contexts {
            let (context_work, context_operation) = context.performance_labels();
            assert!(work.insert(context_work));
            assert!(operations.insert(context_operation));
        }

        assert_eq!(work.len(), contexts.len());
        assert_eq!(operations.len(), contexts.len());
    }
}
