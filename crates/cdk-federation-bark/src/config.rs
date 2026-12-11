//! Bark-owned FROST application configuration.

use core::marker::PhantomData;
use std::collections::BTreeMap;

use bitcoin::secp256k1::PublicKey;
use bitcoin::Network;
use cdk_common::federation::{
    FederationConfig, FederationFrostApplicationId, FederationFrostExtensionApplicationConfig,
    FederationFrostRootPublicConfig, FederationSetupFrostApplication, MemberId, Result,
};
use cdk_common::Amount;
use cdk_frost::bark::{
    application_registration_for_epoch, FrostBark,
    APPLICATION_DERIVATION_VERSION as BARK_APPLICATION_DERIVATION_VERSION,
    LOCATOR_DERIVATION_VERSION as BARK_LOCATOR_DERIVATION_VERSION,
};
use cdk_frost::{
    ApplicationAuthorization, ApplicationRegistration, AuthorizationRequest,
    AuthorizedSigningRequest, DerivedPublicPackage,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::{
    invalid_bark, FederationBarkFrostAuthorization, FederationBarkRecoveryApplicationConfig,
};

const BARK_APPLICATION_CONFIG_VERSION: u16 = 1;
const BARK_POLICY_CONFIG_VERSION: u16 = 1;

/// Accepted first-receive proof mode for a federated Bark application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederationBarkReceiveAntiDosPolicy {
    /// The accepted Ark deployment does not require a first-receive proof.
    NoProof,
    /// Each eligible actor must have the separately protected operator token.
    ProtectedToken,
    /// Each receive intent must reserve an accepted federation VTXO attestation.
    AcceptedVtxo,
}

/// Exact accepted fee, CLTV, retention, and recovery bounds for Bark v1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkPolicyConfig {
    /// Policy schema version.
    pub version: u16,
    /// Fixed component of the gross incoming invoice fee formula, in satoshis.
    pub receive_base_fee_sat: u64,
    /// Proportional component of the gross incoming invoice fee formula.
    pub receive_fee_ppm: u32,
    /// Fixed component of the maximum accepted outgoing fee, in satoshis.
    pub maximum_outgoing_base_fee_sat: u64,
    /// Proportional component of the maximum accepted outgoing fee.
    pub maximum_outgoing_fee_ppm: u32,
    /// Smallest accepted incoming invoice final-CLTV delta.
    pub minimum_incoming_cltv_delta: u32,
    /// Smallest accepted outgoing invoice final-CLTV delta.
    pub minimum_outgoing_cltv_delta: u32,
    /// Refresh must begin at least this many blocks before VTXO expiry.
    pub refresh_before_expiry_blocks: u32,
    /// Emergency exit must begin at least this many blocks before VTXO expiry.
    pub emergency_exit_before_expiry_blocks: u32,
    /// Minimum local retention after terminal checkpoint coverage.
    pub receive_secret_retention_days: u16,
    /// Accepted first-receive anti-DoS mode.
    pub receive_anti_dos: FederationBarkReceiveAntiDosPolicy,
}

impl FederationBarkPolicyConfig {
    /// Construct the current Bark policy after checking deterministic bounds.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        receive_base_fee_sat: u64,
        receive_fee_ppm: u32,
        maximum_outgoing_base_fee_sat: u64,
        maximum_outgoing_fee_ppm: u32,
        minimum_incoming_cltv_delta: u32,
        minimum_outgoing_cltv_delta: u32,
        refresh_before_expiry_blocks: u32,
        emergency_exit_before_expiry_blocks: u32,
        receive_secret_retention_days: u16,
        receive_anti_dos: FederationBarkReceiveAntiDosPolicy,
    ) -> Result<Self> {
        let config = Self {
            version: BARK_POLICY_CONFIG_VERSION,
            receive_base_fee_sat,
            receive_fee_ppm,
            maximum_outgoing_base_fee_sat,
            maximum_outgoing_fee_ppm,
            minimum_incoming_cltv_delta,
            minimum_outgoing_cltv_delta,
            refresh_before_expiry_blocks,
            emergency_exit_before_expiry_blocks,
            receive_secret_retention_days,
            receive_anti_dos,
        };
        config.validate()?;
        Ok(config)
    }

    /// Validate deterministic Bark policy bounds.
    pub fn validate(&self) -> Result<()> {
        let outgoing_safety_window = self
            .refresh_before_expiry_blocks
            .saturating_sub(self.emergency_exit_before_expiry_blocks);
        if self.version != BARK_POLICY_CONFIG_VERSION
            || self.receive_fee_ppm > 1_000_000
            || self.maximum_outgoing_fee_ppm > 1_000_000
            || self.minimum_incoming_cltv_delta == 0
            || self.minimum_outgoing_cltv_delta == 0
            || self.emergency_exit_before_expiry_blocks == 0
            || self.refresh_before_expiry_blocks <= self.emergency_exit_before_expiry_blocks
            || outgoing_safety_window < self.minimum_outgoing_cltv_delta
            || self.receive_secret_retention_days < 30
        {
            return Err(invalid_bark("unsupported or unsafe Bark policy config"));
        }
        Ok(())
    }

    /// Return the conservative accepted outgoing fee bound.
    pub fn maximum_outgoing_fee(&self, amount: Amount) -> Result<Amount> {
        let proportional_numerator = u64::from(amount)
            .checked_mul(u64::from(self.maximum_outgoing_fee_ppm))
            .ok_or_else(|| invalid_bark("Bark outgoing fee calculation overflow"))?;
        let proportional = proportional_numerator
            .checked_add(999_999)
            .ok_or_else(|| invalid_bark("Bark outgoing fee calculation overflow"))?
            / 1_000_000;
        self.maximum_outgoing_base_fee_sat
            .checked_add(proportional)
            .map(Amount::from)
            .ok_or_else(|| invalid_bark("Bark outgoing fee calculation overflow"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FederationBarkPublicConfiguration {
    version: u16,
    network: Network,
    #[serde(with = "cdk_common::federation::hex_serde::fixed_array")]
    ark_server_public_key: [u8; 33],
    locator_derivation_version: u16,
    policy: FederationBarkPolicyConfig,
}

/// Bark-owned setup parameters embedded in a generic federation extension entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FederationBarkSetupConfig {
    /// Bark application key epoch.
    pub application_key_epoch: u64,
    /// Bitcoin network shared with the recovery wallet.
    pub network: Network,
    /// Exact Ark server public key.
    pub ark_server_public_key: PublicKey,
    /// Accepted Bark policy.
    pub policy: FederationBarkPolicyConfig,
}

pub(crate) fn encode_setup_extension<T>(
    registration: &ApplicationRegistration,
    configuration: &T,
) -> Result<FederationSetupFrostApplication>
where
    T: Serialize,
{
    Ok(FederationSetupFrostApplication::Extension {
        application_id: FederationFrostApplicationId::from_bytes(registration.id().to_bytes())?,
        application_key_epoch: registration.key_epoch().get(),
        derivation_version: registration.derivation_version().get(),
        authorization_policy: registration.authorization_policy(),
        configuration: serde_json::to_value(configuration)?,
    })
}

pub(crate) fn decode_setup_extension<T, F>(
    application: &FederationSetupFrostApplication,
    registration_for_epoch: F,
    mismatch_reason: &'static str,
) -> Result<Option<(u64, T)>>
where
    T: DeserializeOwned,
    F: FnOnce(u64) -> Result<ApplicationRegistration>,
{
    let FederationSetupFrostApplication::Extension {
        application_id,
        application_key_epoch,
        derivation_version,
        authorization_policy,
        configuration,
    } = application
    else {
        return Ok(None);
    };
    let registration = registration_for_epoch(*application_key_epoch)?;
    let expected_id = FederationFrostApplicationId::from_bytes(registration.id().to_bytes())?;
    if *application_id != expected_id {
        return Ok(None);
    }
    if *derivation_version != registration.derivation_version().get()
        || *authorization_policy != registration.authorization_policy()
    {
        return Err(invalid_bark(mismatch_reason));
    }
    let public: T = serde_json::from_value(configuration.clone())?;
    Ok(Some((*application_key_epoch, public)))
}

/// Encode Bark setup parameters as a generic extension application.
pub fn federation_bark_setup_application(
    setup: FederationBarkSetupConfig,
) -> Result<FederationSetupFrostApplication> {
    setup.policy.validate()?;
    let registration = application_registration_for_epoch(setup.application_key_epoch)
        .map_err(|_| invalid_bark("Bark application key epoch is not registered"))?;
    let configuration = FederationBarkPublicConfiguration {
        version: BARK_APPLICATION_CONFIG_VERSION,
        network: setup.network,
        ark_server_public_key: setup.ark_server_public_key.serialize(),
        locator_derivation_version: BARK_LOCATOR_DERIVATION_VERSION,
        policy: setup.policy,
    };
    encode_setup_extension(&registration, &configuration)
}

/// Decode a generic setup extension when it is Bark's registered application.
pub fn federation_bark_setup_config(
    application: &FederationSetupFrostApplication,
) -> Result<Option<FederationBarkSetupConfig>> {
    let Some((application_key_epoch, public)) =
        decode_setup_extension::<FederationBarkPublicConfiguration, _>(
            application,
            |epoch| {
                application_registration_for_epoch(epoch)
                    .map_err(|_| invalid_bark("Bark application key epoch is not registered"))
            },
            "Bark setup registration metadata is inconsistent",
        )?
    else {
        return Ok(None);
    };
    public.policy.validate()?;
    Ok(Some(FederationBarkSetupConfig {
        application_key_epoch,
        network: public.network,
        ark_server_public_key: PublicKey::from_slice(&public.ark_server_public_key)
            .map_err(|_| invalid_bark("Ark server public key is invalid"))?,
        policy: public.policy,
    }))
}

/// Validated typed view of Bark's generic FROST application registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FederationBarkFrostApplicationConfig {
    extension: FederationFrostExtensionApplicationConfig,
    public: FederationBarkPublicConfiguration,
}

impl FederationBarkFrostApplicationConfig {
    /// Derive a complete public Bark application config from the reusable root.
    pub fn new(
        federation: &FederationConfig,
        root: &FederationFrostRootPublicConfig,
        application_key_epoch: u64,
        network: Network,
        ark_server_public_key: PublicKey,
        policy: FederationBarkPolicyConfig,
    ) -> Result<Self> {
        let registration = application_registration_for_epoch(application_key_epoch)
            .map_err(|_| invalid_bark("Bark application key epoch is not registered"))?;
        let public = FederationBarkPublicConfiguration {
            version: BARK_APPLICATION_CONFIG_VERSION,
            network,
            ark_server_public_key: ark_server_public_key.serialize(),
            locator_derivation_version: BARK_LOCATOR_DERIVATION_VERSION,
            policy,
        };
        let extension = FederationFrostExtensionApplicationConfig::new(
            federation,
            root,
            registration,
            &public,
        )?;
        Self::from_extension(federation, root, &extension)
    }

    /// Decode and fully validate Bark's typed view of a generic registration.
    pub fn from_extension(
        federation: &FederationConfig,
        root: &FederationFrostRootPublicConfig,
        extension: &FederationFrostExtensionApplicationConfig,
    ) -> Result<Self> {
        extension.validate(federation, root)?;
        let public: FederationBarkPublicConfiguration = extension.decode_configuration()?;
        let config = Self {
            extension: extension.clone(),
            public,
        };
        config.validate(federation, root)?;
        Ok(config)
    }

    /// Generic registration stored in the federation wallet configuration.
    #[must_use]
    pub fn extension(&self) -> FederationFrostExtensionApplicationConfig {
        self.extension.clone()
    }

    /// Stable Bark application identifier.
    #[must_use]
    pub const fn application_id(&self) -> FederationFrostApplicationId {
        self.extension.application_id
    }

    /// Bark application key epoch.
    #[must_use]
    pub const fn application_key_epoch(&self) -> u64 {
        self.extension.application_key_epoch
    }

    /// Referenced reusable-root epoch.
    #[must_use]
    pub const fn root_key_epoch(&self) -> u64 {
        self.extension.root_key_epoch
    }

    /// Additive application derivation contract version.
    #[must_use]
    pub const fn derivation_version(&self) -> u16 {
        self.extension.derivation_version
    }

    /// Commitment to the accepted typed Bark authorization policy.
    #[must_use]
    pub const fn authorization_policy(&self) -> [u8; 32] {
        self.extension.authorization_policy
    }

    /// Derived Bark application signing threshold.
    #[must_use]
    pub const fn threshold(&self) -> u16 {
        self.extension.threshold
    }

    /// Derived Bark application verification shares.
    #[must_use]
    pub fn verification_shares(&self) -> &BTreeMap<MemberId, [u8; 33]> {
        &self.extension.verification_shares
    }

    /// Derived Bark application aggregate key before locator derivation.
    #[must_use]
    pub const fn derived_group_key(&self) -> [u8; 33] {
        self.extension.derived_group_key
    }

    /// Immutable Bitcoin network accepted for this application.
    #[must_use]
    pub const fn network(&self) -> Network {
        self.public.network
    }

    /// Exact compressed public key of the single accepted Ark server.
    #[must_use]
    pub const fn ark_server_public_key(&self) -> [u8; 33] {
        self.public.ark_server_public_key
    }

    /// Version of the CDK-owned VTXO locator derivation.
    #[must_use]
    pub const fn locator_derivation_version(&self) -> u16 {
        self.public.locator_derivation_version
    }

    /// Accepted fee, CLTV, recovery, retention, and anti-DoS bounds.
    #[must_use]
    pub const fn policy(&self) -> &FederationBarkPolicyConfig {
        &self.public.policy
    }

    /// Canonical FROST registration used by participant authorization adapters.
    pub fn registration(&self) -> Result<ApplicationRegistration> {
        self.extension.registration()
    }

    /// Reconstruct the public Bark application package after full validation.
    pub fn derived_public_package(
        &self,
        federation: &FederationConfig,
        root: &FederationFrostRootPublicConfig,
    ) -> Result<DerivedPublicPackage> {
        self.validate(federation, root)?;
        self.extension.derived_public_package(federation, root)
    }

    /// Open the public locator adapter only for the exact accepted runtime scope.
    pub fn open_public_adapter(
        &self,
        federation: &FederationConfig,
        root: &FederationFrostRootPublicConfig,
        expected_network: Network,
        expected_ark_server: PublicKey,
        expected_root_epoch: u64,
        expected_application_key_epoch: u64,
    ) -> Result<FrostBark> {
        if self.network() != expected_network
            || self.ark_server_public_key() != expected_ark_server.serialize()
            || self.root_key_epoch() != expected_root_epoch
            || self.application_key_epoch() != expected_application_key_epoch
        {
            return Err(invalid_bark(
                "Bark runtime network, Ark server, or application epoch mismatch",
            ));
        }
        FrostBark::new(self.derived_public_package(federation, root)?)
            .map_err(|_| invalid_bark("Bark FROST adapter rejected the derived public package"))
    }

    /// Validate registration, root derivation, roster, Ark key, and policy.
    pub fn validate(
        &self,
        federation: &FederationConfig,
        root: &FederationFrostRootPublicConfig,
    ) -> Result<()> {
        self.public.policy.validate()?;
        PublicKey::from_slice(&self.public.ark_server_public_key)
            .map_err(|_| invalid_bark("Ark server public key is invalid"))?;
        let expected = application_registration_for_epoch(self.application_key_epoch())
            .map_err(|_| invalid_bark("Bark application key epoch is not registered"))?;
        if self.public.version != BARK_APPLICATION_CONFIG_VERSION
            || self.root_key_epoch() != root.root_key_epoch
            || self.derivation_version() != BARK_APPLICATION_DERIVATION_VERSION
            || self.public.locator_derivation_version != BARK_LOCATOR_DERIVATION_VERSION
            || self.extension.registration()? != expected
        {
            return Err(invalid_bark("unsupported Bark application registration"));
        }
        self.extension.validate(federation, root)
    }
}

/// Construct the complete independently owned Bark application registry.
pub fn federation_bark_frost_applications(
    federation: &FederationConfig,
    root: &FederationFrostRootPublicConfig,
    bark: FederationBarkFrostApplicationConfig,
    recovery: FederationBarkRecoveryApplicationConfig,
) -> Result<BTreeMap<FederationFrostApplicationId, FederationFrostExtensionApplicationConfig>> {
    bark.validate(federation, root)?;
    let bark = bark.extension();
    let recovery = recovery.extension();
    if bark.application_id == recovery.application_id {
        return Err(invalid_bark(
            "Bark custody and recovery application IDs overlap",
        ));
    }
    Ok(BTreeMap::from([
        (bark.application_id, bark),
        (recovery.application_id, recovery),
    ]))
}

/// Decode the Bark registration from one validated federation config.
pub fn federation_bark_application(
    federation: &FederationConfig,
) -> Result<Option<FederationBarkFrostApplicationConfig>> {
    let Some(wallet) = federation.frost_wallet.as_ref() else {
        return Ok(None);
    };
    let registration = application_registration_for_epoch(1)
        .map_err(|_| invalid_bark("Bark application key epoch is not registered"))?;
    let application_id = FederationFrostApplicationId::from_bytes(registration.id().to_bytes())?;
    wallet
        .extension_application(application_id)
        .map(|extension| {
            FederationBarkFrostApplicationConfig::from_extension(
                federation,
                &wallet.root,
                extension,
            )
        })
        .transpose()
}

/// Typed FROST authorization payload decoded by [`FederationBarkAuthorizationAdapter`].
pub trait FederationBarkAuthorizationPayload {
    /// Error returned when the request's application, epoch, or derivation version mismatches.
    const EPOCH_MISMATCH_ERROR: &'static str;

    /// Decode and canonically validate one authorization payload into a signing request.
    fn decode_authorized_request(bytes: &[u8]) -> Result<AuthorizedSigningRequest>;
}

/// Shared `cdk_frost::ApplicationAuthorization` adapter for Bark custody and recovery.
#[derive(PartialEq, Eq)]
pub struct FederationBarkAuthorizationAdapter<P> {
    registration: ApplicationRegistration,
    _payload: PhantomData<fn() -> P>,
}

impl<P> core::fmt::Debug for FederationBarkAuthorizationAdapter<P> {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("FederationBarkAuthorizationAdapter")
            .field("registration", &self.registration)
            .finish()
    }
}

impl<P> Clone for FederationBarkAuthorizationAdapter<P> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<P> Copy for FederationBarkAuthorizationAdapter<P> {}

impl<P> FederationBarkAuthorizationAdapter<P> {
    pub(crate) const fn from_registration(registration: ApplicationRegistration) -> Self {
        Self {
            registration,
            _payload: PhantomData,
        }
    }
}

impl<P> ApplicationAuthorization for FederationBarkAuthorizationAdapter<P>
where
    P: FederationBarkAuthorizationPayload,
{
    fn registration(&self) -> ApplicationRegistration {
        self.registration
    }

    fn authorize(
        &self,
        request: &AuthorizationRequest,
    ) -> std::result::Result<AuthorizedSigningRequest, cdk_frost::Error> {
        if request.application_id() != self.registration.id()
            || request.application_key_epoch() != self.registration.key_epoch()
            || request.derivation_version() != self.registration.derivation_version()
        {
            return Err(cdk_frost::Error::Application(
                P::EPOCH_MISMATCH_ERROR.to_string(),
            ));
        }
        P::decode_authorized_request(request.payload())
            .map_err(|error| cdk_frost::Error::Application(error.to_string()))
    }
}

impl FederationBarkAuthorizationPayload for FederationBarkFrostAuthorization {
    const EPOCH_MISMATCH_ERROR: &'static str =
        "Bark authorization uses an unregistered application epoch";

    fn decode_authorized_request(bytes: &[u8]) -> Result<AuthorizedSigningRequest> {
        let authorization = Self::from_bytes(bytes)?;
        let derivation = authorization.signing_derivation()?;
        Ok(AuthorizedSigningRequest::new(
            authorization.message,
            derivation,
        ))
    }
}

/// Bark adapter for a payload already revalidated against accepted state.
pub type FederationBarkFrostRegistrationAdapter =
    FederationBarkAuthorizationAdapter<FederationBarkFrostAuthorization>;

impl FederationBarkFrostRegistrationAdapter {
    /// Construct from a fully validated Bark application config.
    pub fn new(application: &FederationBarkFrostApplicationConfig) -> Result<Self> {
        Ok(Self::from_registration(application.registration()?))
    }
}
