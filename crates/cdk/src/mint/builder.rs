//! Mint Builder

use std::collections::HashMap;
use std::sync::Arc;

use bitcoin::bip32::DerivationPath;
use cdk_common::database::{DynMintAuthDatabase, DynMintDatabase, MintKeysDatabase};
use cdk_common::error::Error;
use cdk_common::nut00::KnownMethod;
use cdk_common::nut02::KeySetVersion;
use cdk_common::nut04::MintMethodOptions;
use cdk_common::nut05::MeltMethodOptions;
use cdk_common::payment::DynMintPayment;
use cdk_common::{nut21, nut22};
use cdk_signatory::signatory::{RotateKeyArguments, Signatory};

use super::nut17::SupportedMethods;
use super::nut19::{self, CachedEndpoint};
use super::verification::validate_custom_payment_method;
use super::Nuts;
use crate::amount::Amount;
use crate::cdk_database;
use crate::mint::Mint;
use crate::nuts::{
    AuthRequired, ContactInfo, CurrencyUnit, MeltMethodSettings, MintInfo, MintMethodSettings,
    MintVersion, MppMethodSettings, PaymentMethod, ProtectedEndpoint,
};
use crate::types::PaymentProcessorKey;

/// Configuration for a mint unit (keyset)
#[derive(Debug, Clone)]
pub struct UnitConfig {
    /// List of amounts to support (e.g., [1, 2, 4, 8, 16, 32])
    pub amounts: Vec<u64>,
    /// Input fee in parts per thousand
    pub input_fee_ppk: u64,
}

impl Default for UnitConfig {
    fn default() -> Self {
        Self {
            amounts: (0..32).map(|i| 2_u64.pow(i)).collect(),
            input_fee_ppk: 0,
        }
    }
}

/// Describes an extra keyset rotation to perform during mint build.
/// Used to create inactive/expired keysets for testing.
#[derive(Debug, Clone)]
pub struct KeysetRotation {
    /// Currency unit for this rotation
    pub unit: CurrencyUnit,
    /// Amounts for the keyset
    pub amounts: Vec<u64>,
    /// Input fee
    pub input_fee_ppk: u64,
    /// Keyset version to create.
    pub keyset_id_type: KeySetVersion,
    /// Optional expiry timestamp (unix seconds)
    pub final_expiry: Option<u64>,
}

/// Cashu Mint Builder
pub struct MintBuilder {
    mint_info: MintInfo,
    localstore: DynMintDatabase,
    auth_localstore: Option<DynMintAuthDatabase>,
    clear_auth_endpoints: Vec<ProtectedEndpoint>,
    blind_auth_endpoints: Vec<ProtectedEndpoint>,
    blind_auth_configured: bool,
    payment_processors: HashMap<PaymentProcessorKey, DynMintPayment>,
    supported_units: HashMap<CurrencyUnit, (u64, Vec<u64>)>,
    custom_paths: HashMap<CurrencyUnit, DerivationPath>,
    use_keyset_v2: Option<bool>,
    keyset_version: Option<KeySetVersion>,
    keyset_rotations: Vec<KeysetRotation>,
    max_inputs: usize,
    max_outputs: usize,
    max_batch_size: Option<u64>,
    /// Interval at which the built signatory reloads keysets from the shared
    /// database. `None` (the default) disables the reload for a single-instance
    /// deployment that owns its database; set an interval only to run several
    /// mints/signatories against one shared database.
    keyset_refresh_interval: Option<std::time::Duration>,
    /// Age at which the embedded signatory rotates an active keyset
    /// automatically. The default is `None`, and `None` is off.
    keyset_rotation_interval: Option<std::time::Duration>,
    /// Rolling lifetime (TTL) applied to newly created and auto-rotated
    /// keysets' NUT-02 `final_expiry` (`now + ttl`). The default is `None`
    /// (off): initial keysets receive no expiry and auto-rotated keysets
    /// inherit the active keyset's `final_expiry` verbatim.
    keyset_final_expiry_ttl: Option<std::time::Duration>,
}

impl std::fmt::Debug for MintBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MintBuilder")
            .field("mint_info", &self.mint_info)
            .field("supported_units", &self.supported_units)
            .finish_non_exhaustive()
    }
}

impl MintBuilder {
    /// New [`MintBuilder`]
    pub fn new(localstore: DynMintDatabase) -> MintBuilder {
        let mint_info = MintInfo {
            nuts: Nuts::new()
                .nut07(true)
                .nut08(true)
                .nut09(true)
                .nut10(true)
                .nut11(true)
                .nut12(true)
                .nut14(true)
                .nut20(true)
                .nut29(cdk_common::nut29::Settings::default()),
            ..Default::default()
        };

        MintBuilder {
            mint_info,
            localstore,
            auth_localstore: None,
            clear_auth_endpoints: Vec::new(),
            blind_auth_endpoints: Vec::new(),
            blind_auth_configured: false,
            payment_processors: HashMap::new(),
            supported_units: HashMap::new(),
            custom_paths: HashMap::new(),
            use_keyset_v2: None,
            keyset_version: None,
            keyset_rotations: Vec::new(),
            max_inputs: 1000,
            max_outputs: 1000,
            max_batch_size: None,
            keyset_refresh_interval: None,
            keyset_rotation_interval: None,
            keyset_final_expiry_ttl: None,
        }
    }

    /// Set use keyset v2
    pub fn with_keyset_v2(mut self, use_keyset_v2: Option<bool>) -> Self {
        self.use_keyset_v2 = use_keyset_v2;
        self
    }

    /// Set the keyset version for new keysets.
    ///
    /// Takes precedence over [`Self::with_keyset_v2`]. When set, an active
    /// keyset of a different version is rotated on startup.
    pub fn with_keyset_version(mut self, keyset_version: Option<KeySetVersion>) -> Self {
        self.keyset_version = keyset_version;
        self
    }

    /// Keyset version explicitly requested by the operator, if any.
    fn explicit_keyset_version(&self) -> Option<KeySetVersion> {
        self.keyset_version
            .or(self.use_keyset_v2.map(|use_v2| match use_v2 {
                true => KeySetVersion::Version01,
                false => KeySetVersion::Version00,
            }))
    }

    fn preferred_keyset_version(&self) -> KeySetVersion {
        self.explicit_keyset_version()
            .unwrap_or(KeySetVersion::Version01)
    }

    /// Set how often the built signatory reloads keysets from the shared
    /// database. `None` (the default) disables the reload: a single mint owns
    /// its database and needs no polling. Set an interval only to run several
    /// mints/signatories against one shared database, so each picks up peers'
    /// rotations without a restart. A few seconds is a reasonable cadence.
    pub fn with_keyset_refresh_interval(mut self, interval: Option<std::time::Duration>) -> Self {
        self.keyset_refresh_interval = interval;
        self
    }

    /// Rotate an active keyset automatically at the age `interval`.
    ///
    /// Only the embedded signatory from [`MintBuilder::build_with_seed`] runs
    /// the loop. A remote signatory keeps its own schedule. `None` and an
    /// interval below one second are both off, so an upgrade rotates no keyset
    /// of an existing mint. The rotation compares whole seconds of age, so a
    /// sub-second interval would make every active keyset due on every tick.
    ///
    /// [`Mint::start`] spawns the loop and [`Mint::stop`] halts it. A later
    /// `start()` spawns it again, like the other background services.
    pub fn with_keyset_rotation_interval(mut self, interval: Option<std::time::Duration>) -> Self {
        self.keyset_rotation_interval = interval.filter(|i| i.as_secs() > 0);
        self
    }

    /// Set a rolling lifetime (TTL) for keyset NUT-02 `final_expiry` on the
    /// embedded signatory.
    ///
    /// Only the embedded signatory from [`MintBuilder::build_with_seed`] uses
    /// this setting (a remote signatory manages its own rotation and expiry
    /// policy). When configured (at least one second), initial keysets, startup
    /// mismatch rotations (fee, amounts, or keyset version), and automatic
    /// keyset rotations set `final_expiry = Some(now + ttl)`. Existing keysets
    /// are never modified retroactively, including if a pinned custom path
    /// re-derives an existing V1 keyset ID.
    ///
    /// `None` and a duration below one second are both off: initial keysets
    /// receive no `final_expiry` and auto-rotated keysets inherit the active
    /// keyset's `final_expiry` verbatim. `final_expiry` is a Unix timestamp in
    /// whole seconds, so a sub-second TTL would truncate to zero.
    ///
    /// When both [`Self::with_keyset_rotation_interval`] and this TTL are
    /// enabled, the TTL must be strictly greater than the rotation interval,
    /// otherwise building the mint returns an error.
    pub fn with_keyset_final_expiry_ttl(mut self, ttl: Option<std::time::Duration>) -> Self {
        self.keyset_final_expiry_ttl = ttl.filter(|ttl| ttl.as_secs() > 0);
        self
    }

    /// Add a keyset rotation to execute during build.
    /// Used to create inactive/expired keysets for testing.
    pub fn with_keyset_rotation(mut self, rotation: KeysetRotation) -> Self {
        self.keyset_rotations.push(rotation);
        self
    }

    /// Set clear auth settings
    pub fn with_auth(
        mut self,
        auth_localstore: DynMintAuthDatabase,
        openid_discovery: String,
        client_id: String,
        protected_endpoints: Vec<ProtectedEndpoint>,
    ) -> Self {
        self.auth_localstore = Some(auth_localstore);
        self.clear_auth_endpoints = protected_endpoints.clone();
        self.mint_info.nuts.nut21 = Some(nut21::Settings::new(
            openid_discovery,
            client_id,
            protected_endpoints,
        ));
        self
    }

    /// Initialize builder's MintInfo from the database if present.
    /// If not present or parsing fails, keeps the current MintInfo.
    pub async fn init_from_db_if_present(&mut self) -> Result<(), cdk_database::Error> {
        // Attempt to read existing mint_info from the KV store
        let bytes_opt = self
            .localstore
            .kv_read(
                super::CDK_MINT_PRIMARY_NAMESPACE,
                super::CDK_MINT_CONFIG_SECONDARY_NAMESPACE,
                super::CDK_MINT_CONFIG_KV_KEY,
            )
            .await?;

        if let Some(bytes) = bytes_opt {
            if let Ok(info) = serde_json::from_slice::<MintInfo>(&bytes) {
                self.mint_info = info;
            } else {
                // If parsing fails, leave the current builder state untouched
                tracing::warn!("Failed to parse existing mint_info from DB; using builder state");
            }
        }

        Ok(())
    }

    /// Set blind auth settings
    pub fn with_blind_auth(
        mut self,
        bat_max_mint: u64,
        protected_endpoints: Vec<ProtectedEndpoint>,
    ) -> Self {
        let mut nuts = self.mint_info.nuts;

        self.blind_auth_endpoints = protected_endpoints.clone();
        self.blind_auth_configured = true;

        nuts.nut22 = Some(nut22::Settings::new(bat_max_mint, protected_endpoints));

        self.mint_info.nuts = nuts;

        self
    }

    /// Set mint info
    pub fn with_mint_info(mut self, mint_info: MintInfo) -> Self {
        self.mint_info = mint_info;
        self
    }

    /// Set name
    pub fn with_name(mut self, name: String) -> Self {
        self.mint_info.name = Some(name);
        self
    }

    /// Set initial mint URLs
    pub fn with_urls(mut self, urls: Vec<String>) -> Self {
        self.mint_info.urls = Some(urls);
        self
    }

    /// Set icon url
    pub fn with_icon_url(mut self, icon_url: String) -> Self {
        self.mint_info.icon_url = Some(icon_url);
        self
    }

    /// Set icon url
    pub fn with_motd(mut self, motd: String) -> Self {
        self.mint_info.motd = Some(motd);
        self
    }

    /// Get a clone of the current MintInfo configured on the builder
    /// This allows using config-derived settings to initialize persistent state
    /// before any attempt to read from the database, which avoids first-run
    /// failures when the DB is empty.
    pub fn current_mint_info(&self) -> MintInfo {
        self.mint_info.clone()
    }

    /// Set terms of service URL
    pub fn with_tos_url(mut self, tos_url: String) -> Self {
        self.mint_info.tos_url = Some(tos_url);
        self
    }

    /// Mark the mint's ecash as not backed by real funds
    pub fn with_demo(mut self, demo: bool) -> Self {
        self.mint_info.demo = demo.then_some(true);
        self
    }

    /// Set description
    pub fn with_description(mut self, description: String) -> Self {
        self.mint_info.description = Some(description);
        self
    }

    /// Set long description
    pub fn with_long_description(mut self, description: String) -> Self {
        self.mint_info.description_long = Some(description);
        self
    }

    /// Set version
    pub fn with_version(mut self, version: MintVersion) -> Self {
        self.mint_info.version = Some(version);
        self
    }

    /// Set contact info
    pub fn with_contact_info(mut self, contact_info: ContactInfo) -> Self {
        let mut contacts = self.mint_info.contact.clone().unwrap_or_default();
        contacts.push(contact_info);
        self.mint_info.contact = Some(contacts);
        self
    }

    /// Set pubkey
    pub fn with_pubkey(mut self, pubkey: crate::nuts::PublicKey) -> Self {
        self.mint_info.pubkey = Some(pubkey);

        self
    }

    /// Support websockets
    pub fn with_supported_websockets(mut self, supported_method: SupportedMethods) -> Self {
        let mut supported_settings = self.mint_info.nuts.nut17.supported.clone();

        if !supported_settings.contains(&supported_method) {
            supported_settings.push(supported_method);

            self.mint_info.nuts = self.mint_info.nuts.nut17(supported_settings);
        }

        self
    }

    /// Add support for NUT19
    pub fn with_cache(mut self, ttl: Option<u64>, cached_endpoints: Vec<CachedEndpoint>) -> Self {
        let nut19_settings = nut19::Settings {
            ttl,
            cached_endpoints,
        };

        self.mint_info.nuts.nut19 = nut19_settings;

        self
    }

    /// Set custom derivation paths for mint units
    ///
    /// Keyset auto-rotation excludes a unit with a pin. The path is fixed, so a
    /// rotation derives the keys that the unit has. Rotate such a unit
    /// explicitly, or remove the pin.
    pub fn with_custom_derivation_paths(
        mut self,
        custom_paths: HashMap<CurrencyUnit, DerivationPath>,
    ) -> Self {
        self.custom_paths = custom_paths;
        self
    }

    /// Set transaction limits for DoS protection
    pub fn with_limits(mut self, max_inputs: usize, max_outputs: usize) -> Self {
        self.max_inputs = max_inputs;
        self.max_outputs = max_outputs;
        self
    }

    /// Set batch minting settings (NUT-29)
    ///
    /// Configures the maximum number of quotes allowed in a single batch request
    /// and optionally specifies which payment methods support batch minting.
    ///
    /// # Arguments
    /// * `max_batch_size` - Maximum number of quotes in a batch request
    /// * `methods` - Optional list of payment methods that support batch minting
    pub fn with_batch_minting(
        mut self,
        max_batch_size: Option<u64>,
        methods: Option<Vec<String>>,
    ) -> Self {
        self.max_batch_size = max_batch_size;
        self.mint_info.nuts.nut29 = cdk_common::nut29::Settings::new(max_batch_size, methods);
        self
    }

    /// Configure a unit with custom amounts and fee
    ///
    /// This is optional - if not called before [`add_payment_processor`](Self::add_payment_processor),
    /// the unit will be auto-configured with default values (powers of 2 amounts, zero fee).
    ///
    /// # Arguments
    /// * `unit` - The currency unit to configure
    /// * `config` - The unit configuration (amounts and fee)
    ///
    /// # Example
    /// ```rust,ignore
    /// mint_builder.configure_unit(
    ///     CurrencyUnit::Sat,
    ///     UnitConfig {
    ///         amounts: vec![1, 2, 4, 8, 16, 32],
    ///         input_fee_ppk: 100,
    ///     }
    /// );
    /// ```
    pub fn configure_unit(&mut self, unit: CurrencyUnit, config: UnitConfig) -> Result<(), Error> {
        // Validate amounts
        if config.amounts.is_empty() {
            return Err(Error::Custom("Amounts list cannot be empty".to_string()));
        }

        // Check for duplicates and ensure sorted
        let mut sorted = config.amounts.clone();
        sorted.sort_unstable();
        sorted.dedup();
        if sorted.len() != config.amounts.len() {
            return Err(Error::Custom(
                "Amounts list contains duplicates".to_string(),
            ));
        }
        if sorted != config.amounts {
            return Err(Error::Custom(
                "Amounts must be sorted in ascending order".to_string(),
            ));
        }

        // Check all amounts are positive
        if config.amounts.contains(&0) {
            return Err(Error::Custom("Amounts must be greater than 0".to_string()));
        }

        self.supported_units
            .insert(unit, (config.input_fee_ppk, config.amounts));
        Ok(())
    }

    /// Add a payment processor for the given unit and payment method
    ///
    /// If the unit has not been configured via [`configure_unit`](Self::configure_unit),
    /// it will be auto-configured with default values (powers of 2 amounts, zero fee).
    ///
    /// # Arguments
    /// * `unit` - The currency unit for this payment processor
    /// * `method` - The payment method (e.g., bolt11, bolt12)
    /// * `limits` - Mint and melt amount limits
    /// * `payment_processor` - The payment processor implementation
    pub async fn add_payment_processor(
        &mut self,
        unit: CurrencyUnit,
        method: PaymentMethod,
        limits: MintMeltLimits,
        payment_processor: DynMintPayment,
    ) -> Result<(), Error> {
        validate_custom_payment_method(&method)?;

        let key = PaymentProcessorKey {
            unit: unit.clone(),
            method: method.clone(),
        };
        if self.payment_processors.contains_key(&key) {
            return Err(Error::Custom(format!(
                "Duplicate payment processor for unit {} and method {}",
                unit, method
            )));
        }

        let settings = payment_processor.get_settings().await?;

        match method {
            // Handle bolt11 methods
            PaymentMethod::Known(KnownMethod::Bolt11) => {
                if let Some(ref bolt11_settings) = settings.bolt11 {
                    // Add MPP support if available
                    if bolt11_settings.mpp {
                        let mpp_settings = MppMethodSettings {
                            method: method.clone(),
                            unit: unit.clone(),
                        };

                        let mut mpp = self.mint_info.nuts.nut15.clone();
                        mpp.methods.push(mpp_settings);
                        self.mint_info.nuts.nut15 = mpp;
                    }

                    // Add to NUT04 (mint)
                    let mint_method_settings = MintMethodSettings {
                        method: method.clone(),
                        unit: unit.clone(),
                        method_name: Some("Bolt11".to_string()),
                        min_amount: Some(limits.mint_min),
                        max_amount: Some(limits.mint_max),
                        options: Some(MintMethodOptions::Bolt11 {
                            description: bolt11_settings.invoice_description,
                        }),
                    };
                    self.mint_info.nuts.nut04.methods.push(mint_method_settings);
                    self.mint_info.nuts.nut04.disabled = false;

                    // Add to NUT05 (melt)
                    let melt_method_settings = MeltMethodSettings {
                        method: method.clone(),
                        unit: unit.clone(),
                        method_name: Some("Bolt11".to_string()),
                        min_amount: Some(limits.melt_min),
                        max_amount: Some(limits.melt_max),
                        options: Some(MeltMethodOptions::Bolt11 {
                            amountless: bolt11_settings.amountless,
                        }),
                    };
                    self.mint_info.nuts.nut05.methods.push(melt_method_settings);
                    self.mint_info.nuts.nut05.disabled = false;
                }
            }
            // Handle bolt12 methods
            PaymentMethod::Known(KnownMethod::Bolt12) => {
                if let Some(bolt12_settings) = &settings.bolt12 {
                    // Add to NUT04 (mint)
                    let mint_method_settings = MintMethodSettings {
                        method: method.clone(),
                        unit: unit.clone(),
                        method_name: Some("Bolt12".to_string()),
                        min_amount: Some(limits.mint_min),
                        max_amount: Some(limits.mint_max),
                        options: Some(MintMethodOptions::Bolt12 {
                            description: bolt12_settings.invoice_description,
                        }),
                    };
                    self.mint_info.nuts.nut04.methods.push(mint_method_settings);
                    self.mint_info.nuts.nut04.disabled = false;

                    // Add to NUT05 (melt) - bolt12 doesn't have specific options in MeltMethodOptions yet
                    let melt_method_settings = MeltMethodSettings {
                        method: method.clone(),
                        unit: unit.clone(),
                        method_name: Some("Bolt12".to_string()),
                        min_amount: Some(limits.melt_min),
                        max_amount: Some(limits.melt_max),
                        options: None, // No bolt12-specific options in NUT05 yet
                    };
                    self.mint_info.nuts.nut05.methods.push(melt_method_settings);
                    self.mint_info.nuts.nut05.disabled = false;
                }
            }
            // Handle custom methods
            PaymentMethod::Custom(_) => {
                // Check if this custom method is supported by the payment processor
                if settings.custom.contains_key(method.as_str()) {
                    // Add to NUT04 (mint)
                    let mint_method_settings = MintMethodSettings {
                        method: method.clone(),
                        unit: unit.clone(),
                        method_name: None,
                        min_amount: Some(limits.mint_min),
                        max_amount: Some(limits.mint_max),
                        options: Some(MintMethodOptions::Custom {}),
                    };
                    self.mint_info.nuts.nut04.methods.push(mint_method_settings);
                    self.mint_info.nuts.nut04.disabled = false;

                    // Add to NUT05 (melt)
                    let melt_method_settings = MeltMethodSettings {
                        method: method.clone(),
                        unit: unit.clone(),
                        method_name: None,
                        min_amount: Some(limits.melt_min),
                        max_amount: Some(limits.melt_max),
                        options: None, // No custom-specific options in NUT05 yet
                    };
                    self.mint_info.nuts.nut05.methods.push(melt_method_settings);
                    self.mint_info.nuts.nut05.disabled = false;
                }
            }
            // Handle onchain methods
            PaymentMethod::Known(KnownMethod::Onchain) => {
                if let Some(onchain_settings) = settings.onchain {
                    let mint_min = Amount::from(
                        limits
                            .mint_min
                            .to_u64()
                            .max(onchain_settings.min_receive_amount_sat),
                    );
                    let melt_min = Amount::from(
                        limits
                            .melt_min
                            .to_u64()
                            .max(onchain_settings.min_send_amount_sat),
                    );

                    // Add to NUT04 (mint)
                    let mint_method_settings = MintMethodSettings {
                        method: method.clone(),
                        unit: unit.clone(),
                        method_name: Some("Onchain".to_string()),
                        min_amount: Some(mint_min),
                        max_amount: Some(limits.mint_max),
                        options: Some(MintMethodOptions::Onchain {
                            confirmations: onchain_settings.confirmations,
                        }),
                    };
                    self.mint_info.nuts.nut04.methods.push(mint_method_settings);
                    self.mint_info.nuts.nut04.disabled = false;

                    // Add to NUT05 (melt)
                    let melt_method_settings = MeltMethodSettings {
                        method: method.clone(),
                        unit: unit.clone(),
                        method_name: Some("Onchain".to_string()),
                        min_amount: Some(melt_min),
                        max_amount: Some(limits.melt_max),
                        options: None,
                    };
                    self.mint_info.nuts.nut05.methods.push(melt_method_settings);
                    self.mint_info.nuts.nut05.disabled = false;
                }
            }
        }

        // Check that the unit has been pre-configured
        if !self.supported_units.contains_key(&key.unit) {
            self.configure_unit(key.unit.clone(), Default::default())?;
        }

        self.payment_processors.insert(key, payment_processor);
        Ok(())
    }
    /// Sets the input fee ppk for a given unit
    ///
    /// The unit **MUST** already have been added with a payment backend
    pub fn set_unit_fee(&mut self, unit: &CurrencyUnit, input_fee_ppk: u64) -> Result<(), Error> {
        let (input_fee, _) = self
            .supported_units
            .get_mut(unit)
            .ok_or(Error::UnsupportedUnit)?;

        *input_fee = input_fee_ppk;

        Ok(())
    }

    fn validate_keyset_rotation_settings(&self) -> Result<(), Error> {
        cdk_signatory::db_signatory::validate_auto_rotation_config(
            self.keyset_rotation_interval,
            self.keyset_final_expiry_ttl,
        )
    }

    /// Build the mint with the provided signatory
    pub async fn build_with_signatory(
        self,
        signatory: Arc<dyn Signatory + Send + Sync>,
    ) -> Result<Arc<Mint>, Error> {
        self.build_mint_with_signatory(signatory, None)
            .await
            .map(Arc::new)
    }

    async fn build_mint_with_signatory(
        #[allow(unused_mut)] mut self,
        signatory: Arc<dyn Signatory + Send + Sync>,
        embedded_signatory: Option<&cdk_signatory::db_signatory::DbSignatory>,
    ) -> Result<Mint, Error> {
        // Validate rotation/TTL invariants up front even if no startup rotation runs.
        self.validate_keyset_rotation_settings()?;

        // Check active keysets and rotate if necessary
        let active_keysets = signatory.keysets().await?;

        // Ensure Auth keyset is created when auth is enabled
        if self.auth_localstore.is_some() {
            self.supported_units
                .entry(CurrencyUnit::Auth)
                .or_insert((0, vec![1]));
        }

        for (unit, (fee, amounts)) in &self.supported_units {
            // Check if we have an active keyset for this unit
            let keyset = active_keysets
                .keysets
                .iter()
                .find(|k| k.active && k.unit == *unit);

            let mut rotate = false;

            if let Some(keyset) = keyset {
                if keyset.is_expired() {
                    tracing::warn!("Active keyset for unit {} has expired; not rotating", unit);
                    continue;
                }
                // Check if fee matches
                if keyset.input_fee_ppk != *fee {
                    tracing::info!(
                        "Rotating keyset for unit {} due to fee mismatch (current: {}, expected: {})",
                        unit,
                        keyset.input_fee_ppk,
                        fee
                    );
                    rotate = true;
                }

                // Check if amounts match
                if keyset.amounts != *amounts {
                    tracing::info!("Rotating keyset for unit {} due to amounts mismatch", unit);
                    rotate = true;
                }

                // Check if version matches explicit preference
                if let Some(desired_version) = self.explicit_keyset_version() {
                    if keyset.id.get_version() != desired_version {
                        tracing::info!(
                            "Rotating keyset for unit {} due to explicit {} preference (current is {})",
                            unit,
                            desired_version,
                            keyset.id.get_version()
                        );
                        rotate = true;
                    }
                }
            } else {
                // No active keyset for this unit
                tracing::info!("Rotating keyset for unit {} (no active keyset found)", unit);
                rotate = true;
            }

            if rotate {
                let keyset_id_type = self.preferred_keyset_version();
                let preserves_existing_v1_expiry = keyset.and_then(|existing| {
                    (self.custom_paths.contains_key(unit)
                        && keyset_id_type == KeySetVersion::Version00
                        && existing.id.get_version() == KeySetVersion::Version00
                        && existing.amounts == *amounts)
                        .then_some(existing.final_expiry)
                        .flatten()
                });
                let base_args = RotateKeyArguments {
                    unit: unit.clone(),
                    amounts: amounts.clone(),
                    input_fee_ppk: *fee,
                    keyset_id_type,
                    final_expiry: preserves_existing_v1_expiry,
                };

                match (self.keyset_final_expiry_ttl, embedded_signatory) {
                    (Some(ttl), Some(db_signatory)) => {
                        if db_signatory
                            .rotate_keyset_with_ttl(base_args, ttl)
                            .await?
                            .is_none()
                        {
                            tracing::warn!(
                                "Active keyset for unit {} expired before startup rotation; not rotating",
                                unit
                            );
                        }
                    }
                    _ => {
                        signatory.rotate_keyset(base_args).await?;
                    }
                }
            }
        }

        // Execute configured keyset rotations (e.g. for test keysets)
        for rotation in &self.keyset_rotations {
            signatory
                .rotate_keyset(RotateKeyArguments {
                    unit: rotation.unit.clone(),
                    amounts: rotation.amounts.clone(),
                    input_fee_ppk: rotation.input_fee_ppk,
                    keyset_id_type: rotation.keyset_id_type,
                    final_expiry: rotation.final_expiry,
                })
                .await?;
        }

        if self.blind_auth_configured
            && self.mint_info.nuts.nut22.is_some()
            && self.auth_localstore.is_none()
        {
            return Err(Error::Custom(
                "Blind auth requires an auth localstore; call MintBuilder::with_auth before MintBuilder::with_blind_auth".to_string(),
            ));
        }

        if let Some(auth_localstore) = self.auth_localstore {
            let mut protected_endpoints = HashMap::new();
            for endpoint in self.clear_auth_endpoints {
                protected_endpoints.insert(endpoint, AuthRequired::Clear);
            }
            for endpoint in self.blind_auth_endpoints {
                protected_endpoints.insert(endpoint, AuthRequired::Blind);
            }

            if !protected_endpoints.is_empty() {
                let mut tx = auth_localstore.begin_transaction().await?;
                tx.add_protected_endpoints(protected_endpoints).await?;
                tx.commit().await?;
            }

            return Mint::new_with_auth(
                self.mint_info,
                signatory,
                self.localstore,
                auth_localstore,
                self.payment_processors,
                self.max_inputs,
                self.max_outputs,
            )
            .await;
        }
        Mint::new(
            self.mint_info,
            signatory,
            self.localstore,
            self.payment_processors,
            self.max_inputs,
            self.max_outputs,
        )
        .await
    }

    /// Units configured so far, with their input fee and denominations
    #[cfg(test)]
    pub(crate) fn supported_units(&self) -> &HashMap<CurrencyUnit, (u64, Vec<u64>)> {
        &self.supported_units
    }

    /// Build the mint with the provided keystore and seed
    pub async fn build_with_seed(
        self,
        keystore: Arc<dyn MintKeysDatabase<Err = cdk_database::Error> + Send + Sync>,
        seed: &[u8],
    ) -> Result<Arc<Mint>, Error> {
        self.validate_keyset_rotation_settings()?;

        let keyset_refresh_interval = self.keyset_refresh_interval;
        let in_memory_signatory = Arc::new(
            cdk_signatory::db_signatory::DbSignatory::new(
                keystore,
                seed,
                self.supported_units.clone(),
                self.custom_paths.clone(),
            )
            .await?,
        );

        let keyset_refresh = keyset_refresh_interval
            .filter(|interval| interval.as_millis() > 0)
            .map(|interval| (Arc::clone(&in_memory_signatory), interval));

        let keyset_rotation =
            self.keyset_rotation_interval
                .map(|interval| super::EmbeddedKeysetRotation {
                    signatory: Arc::clone(&in_memory_signatory),
                    interval,
                    final_expiry_ttl: self.keyset_final_expiry_ttl,
                });

        let embedded_signatory = Arc::clone(&in_memory_signatory);
        let signatory = Arc::new(cdk_signatory::embedded::Service::new(in_memory_signatory));

        let mut mint = self
            .build_mint_with_signatory(signatory, Some(&embedded_signatory))
            .await?;
        mint.keyset_refresh = keyset_refresh;
        mint.keyset_rotation = keyset_rotation;
        Ok(Arc::new(mint))
    }
}

/// Mint and Melt Limits
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MintMeltLimits {
    /// Min mint amount
    pub mint_min: Amount,
    /// Max mint amount
    pub mint_max: Amount,
    /// Min melt amount
    pub melt_min: Amount,
    /// Max melt amount
    pub melt_max: Amount,
}

impl MintMeltLimits {
    /// Create new [`MintMeltLimits`]. The `min` and `max` limits apply to both minting and melting.
    pub fn new(min: u64, max: u64) -> Self {
        Self {
            mint_min: min.into(),
            mint_max: max.into(),
            melt_min: min.into(),
            melt_max: max.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::pin::Pin;
    use std::sync::Arc;

    use async_trait::async_trait;
    use bip39::Mnemonic;
    use cdk_common::nut21::{Method, RoutePath};
    use cdk_common::payment::{
        Bolt11Settings, Bolt12Settings, CreateIncomingPaymentResponse, Event,
        IncomingPaymentOptions, MakePaymentResponse, OnchainSettings, OutgoingPaymentOptions,
        PaymentIdentifier, PaymentQuoteResponse, SettingsResponse,
    };
    use cdk_sqlite::mint::{memory, MintSqliteAuthDatabase, MintSqliteDatabase};
    use futures::Stream;
    use KnownMethod;

    use super::*;
    use crate::mint::verification::MAX_CUSTOM_PAYMENT_METHOD_LEN;

    // Mock payment processor for testing
    struct MockPaymentProcessor {
        settings: SettingsResponse,
    }

    #[async_trait]
    impl cdk_common::payment::MintPayment for MockPaymentProcessor {
        type Err = cdk_common::payment::Error;

        async fn get_settings(&self) -> Result<SettingsResponse, Self::Err> {
            Ok(self.settings.clone())
        }

        async fn create_incoming_payment_request(
            &self,
            _options: IncomingPaymentOptions,
        ) -> Result<CreateIncomingPaymentResponse, Self::Err> {
            unimplemented!()
        }

        async fn get_payment_quote(
            &self,
            _unit: &CurrencyUnit,
            _options: OutgoingPaymentOptions,
        ) -> Result<PaymentQuoteResponse, Self::Err> {
            unimplemented!()
        }

        async fn make_payment(
            &self,
            _unit: &CurrencyUnit,
            _options: OutgoingPaymentOptions,
        ) -> Result<MakePaymentResponse, Self::Err> {
            unimplemented!()
        }

        async fn wait_payment_event(
            &self,
        ) -> Result<Pin<Box<dyn Stream<Item = Event> + Send>>, Self::Err> {
            unimplemented!()
        }

        fn is_payment_event_stream_active(&self) -> bool {
            false
        }

        fn cancel_payment_event_stream(&self) {}

        async fn check_incoming_payment_status(
            &self,
            _payment_identifier: &PaymentIdentifier,
        ) -> Result<Vec<cdk_common::payment::WaitPaymentResponse>, Self::Err> {
            unimplemented!()
        }

        async fn check_outgoing_payment(
            &self,
            _payment_identifier: &PaymentIdentifier,
        ) -> Result<MakePaymentResponse, Self::Err> {
            unimplemented!()
        }
    }

    async fn builder_with_bolt11_processor() -> (MintBuilder, Arc<MintSqliteDatabase>) {
        let localstore = Arc::new(memory::empty().await.expect("mint db"));
        let mut builder = MintBuilder::new(localstore.clone());

        let settings = SettingsResponse {
            unit: "sat".to_string(),
            bolt11: Some(Bolt11Settings {
                mpp: false,
                amountless: false,
                invoice_description: false,
            }),
            bolt12: None,
            onchain: None,
            custom: HashMap::new(),
        };

        builder
            .add_payment_processor(
                CurrencyUnit::Sat,
                PaymentMethod::Known(KnownMethod::Bolt11),
                MintMeltLimits::new(1, 10_000),
                Arc::new(MockPaymentProcessor { settings }),
            )
            .await
            .expect("payment processor");

        (builder, localstore)
    }

    fn seed() -> Vec<u8> {
        Mnemonic::generate(12)
            .expect("mnemonic")
            .to_seed_normalized("")
            .to_vec()
    }

    #[tokio::test]
    async fn test_keyset_version_defaults_to_v2_and_explicit_version_wins() {
        let localstore = Arc::new(memory::empty().await.unwrap());
        let builder = MintBuilder::new(localstore);
        assert_eq!(builder.explicit_keyset_version(), None);
        assert_eq!(builder.preferred_keyset_version(), KeySetVersion::Version01);

        let builder = builder.with_keyset_v2(Some(false));
        assert_eq!(builder.preferred_keyset_version(), KeySetVersion::Version00);

        // An explicit version takes precedence over the legacy selector.
        let builder = builder.with_keyset_version(Some(KeySetVersion::Version01));
        assert_eq!(
            builder.explicit_keyset_version(),
            Some(KeySetVersion::Version01)
        );
        assert_eq!(builder.preferred_keyset_version(), KeySetVersion::Version01);
    }

    #[tokio::test]
    async fn test_mint_builder_default_nuts_support() {
        let localstore = Arc::new(memory::empty().await.unwrap());
        let builder = MintBuilder::new(localstore);
        let mint_info = builder.current_mint_info();

        assert!(
            mint_info.nuts.nut07.supported,
            "NUT-07 should be supported by default"
        );
        assert!(
            mint_info.nuts.nut08.supported,
            "NUT-08 should be supported by default"
        );
        assert!(
            mint_info.nuts.nut09.supported,
            "NUT-09 should be supported by default"
        );
        assert!(
            mint_info.nuts.nut10.supported,
            "NUT-10 should be supported by default"
        );
        assert!(
            mint_info.nuts.nut11.supported,
            "NUT-11 should be supported by default"
        );
        assert!(
            mint_info.nuts.nut12.supported,
            "NUT-12 should be supported by default"
        );
        assert!(
            mint_info.nuts.nut14.supported,
            "NUT-14 (HTLC) should be supported by default"
        );
        assert!(
            mint_info.nuts.nut20.supported,
            "NUT-20 should be supported by default"
        );
        assert!(
            mint_info.nuts.nut29.is_empty(),
            "NUT-29 should have empty settings by default"
        );
    }

    #[tokio::test]
    async fn test_mint_builder_batch_minting_settings() {
        let localstore = Arc::new(memory::empty().await.unwrap());
        let builder = MintBuilder::new(localstore).with_batch_minting(
            Some(100),
            Some(vec!["bolt11".to_string(), "bolt12".to_string()]),
        );
        let mint_info = builder.current_mint_info();

        assert_eq!(
            mint_info.nuts.nut29.max_batch_size,
            Some(100),
            "NUT-29 max_batch_size should be set"
        );
        assert_eq!(
            mint_info.nuts.nut29.methods,
            Some(vec!["bolt11".to_string(), "bolt12".to_string()]),
            "NUT-29 methods should be set"
        );
    }

    #[tokio::test]
    async fn test_with_auth_protected_endpoints_are_enforced_and_advertised() {
        let (builder, localstore) = builder_with_bolt11_processor().await;
        let auth_db = Arc::new(
            MintSqliteAuthDatabase::new(":memory:")
                .await
                .expect("auth db"),
        );
        let swap_endpoint = ProtectedEndpoint::new(Method::Post, RoutePath::Swap);
        let seed = seed();

        let mint = builder
            .with_auth(
                auth_db,
                "https://example.com/.well-known/openid-configuration".to_string(),
                "test-client".to_string(),
                vec![swap_endpoint.clone()],
            )
            .build_with_seed(localstore, &seed)
            .await
            .expect("mint");

        assert_eq!(
            mint.is_protected(&swap_endpoint)
                .await
                .expect("is protected"),
            Some(AuthRequired::Clear)
        );
        assert_eq!(
            mint.mint_info()
                .await
                .expect("mint info")
                .protected_endpoints()
                .get(&swap_endpoint),
            Some(&AuthRequired::Clear)
        );
    }

    #[tokio::test]
    async fn test_with_blind_auth_protected_endpoints_are_enforced_and_advertised() {
        let (builder, localstore) = builder_with_bolt11_processor().await;
        let auth_db = Arc::new(
            MintSqliteAuthDatabase::new(":memory:")
                .await
                .expect("auth db"),
        );
        let swap_endpoint = ProtectedEndpoint::new(Method::Post, RoutePath::Swap);
        let seed = seed();

        let mint = builder
            .with_auth(
                auth_db,
                "https://example.com/.well-known/openid-configuration".to_string(),
                "test-client".to_string(),
                vec![],
            )
            .with_blind_auth(50, vec![swap_endpoint.clone()])
            .build_with_seed(localstore, &seed)
            .await
            .expect("mint");

        assert_eq!(
            mint.is_protected(&swap_endpoint)
                .await
                .expect("is protected"),
            Some(AuthRequired::Blind)
        );
        assert_eq!(
            mint.mint_info()
                .await
                .expect("mint info")
                .protected_endpoints()
                .get(&swap_endpoint),
            Some(&AuthRequired::Blind)
        );
    }

    #[tokio::test]
    async fn test_with_blind_auth_without_auth_localstore_errors() {
        let (builder, localstore) = builder_with_bolt11_processor().await;
        let swap_endpoint = ProtectedEndpoint::new(Method::Post, RoutePath::Swap);
        let seed = seed();

        let err = builder
            .with_blind_auth(50, vec![swap_endpoint])
            .build_with_seed(localstore, &seed)
            .await
            .expect_err("blind auth requires auth localstore");

        assert!(matches!(
            err,
            Error::Custom(message) if message.contains("Blind auth requires an auth localstore")
        ));
    }

    #[tokio::test]
    async fn test_add_payment_processor_bolt11() {
        let localstore = Arc::new(memory::empty().await.unwrap());
        let mut builder = MintBuilder::new(localstore);

        // Configure the unit first
        builder
            .configure_unit(
                CurrencyUnit::Sat,
                UnitConfig {
                    amounts: vec![1, 2, 4, 8, 16, 32],
                    input_fee_ppk: 0,
                },
            )
            .unwrap();

        let bolt11_settings = Bolt11Settings {
            mpp: true,
            amountless: true,
            invoice_description: true,
        };

        let settings = SettingsResponse {
            unit: "sat".to_string(),
            bolt11: Some(bolt11_settings),
            bolt12: None,
            onchain: None,
            custom: HashMap::new(),
        };

        let payment_processor = Arc::new(MockPaymentProcessor { settings });
        let unit = CurrencyUnit::Sat;
        let method = PaymentMethod::Known(KnownMethod::Bolt11);
        let limits = MintMeltLimits::new(100, 10000);

        builder
            .add_payment_processor(unit.clone(), method.clone(), limits, payment_processor)
            .await
            .unwrap();

        let mint_info = builder.current_mint_info();

        // Check NUT04 (mint) settings
        assert!(!mint_info.nuts.nut04.disabled);
        assert_eq!(mint_info.nuts.nut04.methods.len(), 1);
        let mint_method = &mint_info.nuts.nut04.methods[0];
        assert_eq!(mint_method.method, method);
        assert_eq!(mint_method.unit, unit);
        assert_eq!(mint_method.method_name, Some("Bolt11".to_string()));
        assert_eq!(mint_method.min_amount, Some(limits.mint_min));
        assert_eq!(mint_method.max_amount, Some(limits.mint_max));
        assert!(matches!(
            mint_method.options,
            Some(MintMethodOptions::Bolt11 { description: true })
        ));

        // Check NUT05 (melt) settings
        assert!(!mint_info.nuts.nut05.disabled);
        assert_eq!(mint_info.nuts.nut05.methods.len(), 1);
        let melt_method = &mint_info.nuts.nut05.methods[0];
        assert_eq!(melt_method.method, method);
        assert_eq!(melt_method.unit, unit);
        assert_eq!(melt_method.method_name, Some("Bolt11".to_string()));
        assert_eq!(melt_method.min_amount, Some(limits.melt_min));
        assert_eq!(melt_method.max_amount, Some(limits.melt_max));
        assert!(matches!(
            melt_method.options,
            Some(MeltMethodOptions::Bolt11 { amountless: true })
        ));

        // Check NUT15 (MPP) settings
        assert_eq!(mint_info.nuts.nut15.methods.len(), 1);
        let mpp_method = &mint_info.nuts.nut15.methods[0];
        assert_eq!(mpp_method.method, method);
        assert_eq!(mpp_method.unit, unit);
    }

    #[tokio::test]
    async fn test_add_payment_processor_rejects_duplicate_unit_method() {
        let localstore = Arc::new(memory::empty().await.unwrap());
        let mut builder = MintBuilder::new(localstore);

        let settings = SettingsResponse {
            unit: "sat".to_string(),
            bolt11: Some(Bolt11Settings {
                mpp: false,
                amountless: false,
                invoice_description: false,
            }),
            bolt12: None,
            onchain: None,
            custom: HashMap::new(),
        };
        let unit = CurrencyUnit::Sat;
        let method = PaymentMethod::Known(KnownMethod::Bolt11);
        let limits = MintMeltLimits::new(100, 10000);

        builder
            .add_payment_processor(
                unit.clone(),
                method.clone(),
                limits,
                Arc::new(MockPaymentProcessor {
                    settings: settings.clone(),
                }),
            )
            .await
            .unwrap();

        let err = builder
            .add_payment_processor(
                unit,
                method,
                limits,
                Arc::new(MockPaymentProcessor { settings }),
            )
            .await
            .expect_err("duplicate unit/method pair should be rejected");

        assert!(matches!(
            err,
            Error::Custom(message) if message.contains("Duplicate payment processor")
        ));
    }

    #[tokio::test]
    async fn test_add_payment_processor_bolt11_without_mpp() {
        let localstore = Arc::new(memory::empty().await.unwrap());
        let mut builder = MintBuilder::new(localstore);

        // Configure the unit first
        builder
            .configure_unit(
                CurrencyUnit::Sat,
                UnitConfig {
                    amounts: vec![1, 2, 4, 8, 16, 32],
                    input_fee_ppk: 0,
                },
            )
            .unwrap();

        let bolt11_settings = Bolt11Settings {
            mpp: false, // MPP disabled
            amountless: false,
            invoice_description: false,
        };

        let settings = SettingsResponse {
            unit: "sat".to_string(),
            bolt11: Some(bolt11_settings),
            bolt12: None,
            onchain: None,
            custom: HashMap::new(),
        };

        let payment_processor = Arc::new(MockPaymentProcessor { settings });
        let unit = CurrencyUnit::Sat;
        let method = PaymentMethod::Known(KnownMethod::Bolt11);
        let limits = MintMeltLimits::new(100, 10000);

        builder
            .add_payment_processor(unit, method, limits, payment_processor)
            .await
            .unwrap();

        let mint_info = builder.current_mint_info();

        // NUT15 should be empty when MPP is disabled
        assert_eq!(mint_info.nuts.nut15.methods.len(), 0);

        // But NUT04 and NUT05 should still be populated
        assert_eq!(mint_info.nuts.nut04.methods.len(), 1);
        assert_eq!(mint_info.nuts.nut05.methods.len(), 1);
    }

    #[tokio::test]
    async fn test_add_payment_processor_bolt12() {
        let localstore = Arc::new(memory::empty().await.unwrap());
        let mut builder = MintBuilder::new(localstore);

        // Configure the unit first
        builder
            .configure_unit(
                CurrencyUnit::Sat,
                UnitConfig {
                    amounts: vec![1, 2, 4, 8, 16, 32],
                    input_fee_ppk: 0,
                },
            )
            .unwrap();

        let bolt12_settings = Bolt12Settings {
            amountless: true,
            invoice_description: true,
        };

        let settings = SettingsResponse {
            unit: "sat".to_string(),
            bolt11: None,
            bolt12: Some(bolt12_settings),
            onchain: None,
            custom: HashMap::new(),
        };

        let payment_processor = Arc::new(MockPaymentProcessor { settings });
        let unit = CurrencyUnit::Sat;
        let method = PaymentMethod::Known(KnownMethod::Bolt12);
        let limits = MintMeltLimits::new(100, 10000);

        builder
            .add_payment_processor(unit.clone(), method.clone(), limits, payment_processor)
            .await
            .unwrap();

        let mint_info = builder.current_mint_info();

        // Check NUT04 (mint) settings
        assert!(!mint_info.nuts.nut04.disabled);
        assert_eq!(mint_info.nuts.nut04.methods.len(), 1);
        let mint_method = &mint_info.nuts.nut04.methods[0];
        assert_eq!(mint_method.method, method);
        assert_eq!(mint_method.unit, unit);
        assert_eq!(mint_method.method_name, Some("Bolt12".to_string()));
        assert_eq!(mint_method.min_amount, Some(limits.mint_min));
        assert_eq!(mint_method.max_amount, Some(limits.mint_max));
        assert_eq!(
            mint_method.options,
            Some(MintMethodOptions::Bolt12 { description: true })
        );

        // Check NUT05 (melt) settings
        assert!(!mint_info.nuts.nut05.disabled);
        assert_eq!(mint_info.nuts.nut05.methods.len(), 1);
        let melt_method = &mint_info.nuts.nut05.methods[0];
        assert_eq!(melt_method.method, method);
        assert_eq!(melt_method.unit, unit);
        assert_eq!(melt_method.method_name, Some("Bolt12".to_string()));
        assert_eq!(melt_method.min_amount, Some(limits.melt_min));
        assert_eq!(melt_method.max_amount, Some(limits.melt_max));
        assert!(melt_method.options.is_none());
    }

    #[tokio::test]
    async fn test_add_payment_processor_custom() {
        let localstore = Arc::new(memory::empty().await.unwrap());
        let mut builder = MintBuilder::new(localstore);

        // Configure the unit first
        builder
            .configure_unit(
                CurrencyUnit::Usd,
                UnitConfig {
                    amounts: vec![1, 2, 4, 8, 16, 32],
                    input_fee_ppk: 0,
                },
            )
            .unwrap();

        let mut custom_methods = HashMap::new();
        custom_methods.insert("paypal".to_string(), "{}".to_string());

        let settings = SettingsResponse {
            unit: "usd".to_string(),
            bolt11: None,
            bolt12: None,
            onchain: None,
            custom: custom_methods,
        };

        let payment_processor = Arc::new(MockPaymentProcessor { settings });
        let unit = CurrencyUnit::Usd;
        let method = PaymentMethod::Custom("paypal".to_string());
        let limits = MintMeltLimits::new(100, 10000);

        builder
            .add_payment_processor(unit.clone(), method.clone(), limits, payment_processor)
            .await
            .unwrap();

        let mint_info = builder.current_mint_info();

        // Check NUT04 (mint) settings
        assert!(!mint_info.nuts.nut04.disabled);
        assert_eq!(mint_info.nuts.nut04.methods.len(), 1);
        let mint_method = &mint_info.nuts.nut04.methods[0];
        assert_eq!(mint_method.method, method);
        assert_eq!(mint_method.unit, unit);
        assert_eq!(mint_method.min_amount, Some(limits.mint_min));
        assert_eq!(mint_method.max_amount, Some(limits.mint_max));
        assert!(matches!(
            mint_method.options,
            Some(MintMethodOptions::Custom {})
        ));

        // Check NUT05 (melt) settings
        assert!(!mint_info.nuts.nut05.disabled);
        assert_eq!(mint_info.nuts.nut05.methods.len(), 1);
        let melt_method = &mint_info.nuts.nut05.methods[0];
        assert_eq!(melt_method.method, method);
        assert_eq!(melt_method.unit, unit);
        assert_eq!(melt_method.min_amount, Some(limits.melt_min));
        assert_eq!(melt_method.max_amount, Some(limits.melt_max));
        assert!(melt_method.options.is_none());
    }

    #[tokio::test]
    async fn test_add_payment_processor_rejects_oversized_custom_method() {
        let localstore = Arc::new(memory::empty().await.unwrap());
        let mut builder = MintBuilder::new(localstore);
        let method_name = "a".repeat(MAX_CUSTOM_PAYMENT_METHOD_LEN + 1);
        let method = PaymentMethod::Custom(method_name.clone());
        let settings = SettingsResponse {
            unit: "usd".to_string(),
            bolt11: None,
            bolt12: None,
            onchain: None,
            custom: HashMap::from([(method_name, "{}".to_string())]),
        };

        let err = builder
            .add_payment_processor(
                CurrencyUnit::Usd,
                method,
                MintMeltLimits::new(100, 10_000),
                Arc::new(MockPaymentProcessor { settings }),
            )
            .await
            .expect_err("oversized custom method");

        assert!(matches!(
            err,
            Error::RequestFieldTooLarge {
                field,
                actual,
                max,
            } if field == "method"
                && actual == MAX_CUSTOM_PAYMENT_METHOD_LEN + 1
                && max == MAX_CUSTOM_PAYMENT_METHOD_LEN
        ));
    }

    #[tokio::test]
    async fn test_add_payment_processor_custom_not_supported() {
        let localstore = Arc::new(memory::empty().await.unwrap());
        let mut builder = MintBuilder::new(localstore);

        // Configure the unit first
        builder
            .configure_unit(
                CurrencyUnit::Usd,
                UnitConfig {
                    amounts: vec![1, 2, 4, 8, 16, 32],
                    input_fee_ppk: 0,
                },
            )
            .unwrap();

        // Settings with no custom methods
        let settings = SettingsResponse {
            unit: "usd".to_string(),
            bolt11: None,
            bolt12: None,
            onchain: None,
            custom: HashMap::new(), // Empty - no custom methods supported
        };

        let payment_processor = Arc::new(MockPaymentProcessor { settings });
        let unit = CurrencyUnit::Usd;
        let method = PaymentMethod::Custom("paypal".to_string());
        let limits = MintMeltLimits::new(1, 1000);

        builder
            .add_payment_processor(unit, method, limits, payment_processor)
            .await
            .unwrap();

        let mint_info = builder.current_mint_info();

        // NUT04 and NUT05 should remain empty since the custom method is not in settings
        assert_eq!(mint_info.nuts.nut04.methods.len(), 0);
        assert_eq!(mint_info.nuts.nut05.methods.len(), 0);
    }

    #[tokio::test]
    async fn test_add_payment_processor_onchain_uses_backend_min_receive_amount() {
        let localstore = Arc::new(memory::empty().await.unwrap());
        let mut builder = MintBuilder::new(localstore);

        builder
            .configure_unit(
                CurrencyUnit::Sat,
                UnitConfig {
                    amounts: vec![1, 2, 4, 8, 16, 32],
                    input_fee_ppk: 0,
                },
            )
            .unwrap();

        let settings = SettingsResponse {
            unit: "sat".to_string(),
            bolt11: None,
            bolt12: None,
            onchain: Some(OnchainSettings {
                confirmations: 6,
                min_receive_amount_sat: 1000,
                min_send_amount_sat: 546,
            }),
            custom: HashMap::new(),
        };

        let payment_processor = Arc::new(MockPaymentProcessor { settings });
        let unit = CurrencyUnit::Sat;
        let method = PaymentMethod::Known(KnownMethod::Onchain);
        let limits = MintMeltLimits::new(100, 10000);

        builder
            .add_payment_processor(unit.clone(), method.clone(), limits, payment_processor)
            .await
            .unwrap();

        let mint_info = builder.current_mint_info();

        assert_eq!(mint_info.nuts.nut04.methods.len(), 1);
        let mint_method = &mint_info.nuts.nut04.methods[0];
        assert_eq!(mint_method.method, method);
        assert_eq!(mint_method.unit, unit);
        assert_eq!(mint_method.method_name, Some("Onchain".to_string()));
        assert_eq!(mint_method.min_amount, Some(Amount::from(1000)));
        assert_eq!(mint_method.max_amount, Some(limits.mint_max));
        assert!(matches!(
            mint_method.options,
            Some(MintMethodOptions::Onchain { confirmations: 6 })
        ));

        assert_eq!(mint_info.nuts.nut05.methods.len(), 1);
        let melt_method = &mint_info.nuts.nut05.methods[0];
        assert_eq!(melt_method.method_name, Some("Onchain".to_string()));
        assert_eq!(melt_method.min_amount, Some(Amount::from(546)));
    }

    #[tokio::test]
    async fn test_add_payment_processor_onchain_keeps_higher_configured_mint_min() {
        let localstore = Arc::new(memory::empty().await.unwrap());
        let mut builder = MintBuilder::new(localstore);

        let settings = SettingsResponse {
            unit: "sat".to_string(),
            bolt11: None,
            bolt12: None,
            onchain: Some(OnchainSettings {
                confirmations: 1,
                min_receive_amount_sat: 1000,
                min_send_amount_sat: 546,
            }),
            custom: HashMap::new(),
        };

        let payment_processor = Arc::new(MockPaymentProcessor { settings });
        let limits = MintMeltLimits::new(2000, 10000);

        builder
            .add_payment_processor(
                CurrencyUnit::Sat,
                PaymentMethod::Known(KnownMethod::Onchain),
                limits,
                payment_processor,
            )
            .await
            .unwrap();

        let mint_info = builder.current_mint_info();
        let mint_method = &mint_info.nuts.nut04.methods[0];

        assert_eq!(mint_method.min_amount, Some(Amount::from(2000)));
    }

    #[tokio::test]
    async fn test_add_payment_processor_onchain_keeps_higher_configured_melt_min() {
        let localstore = Arc::new(memory::empty().await.unwrap());
        let mut builder = MintBuilder::new(localstore);

        let settings = SettingsResponse {
            unit: "sat".to_string(),
            bolt11: None,
            bolt12: None,
            onchain: Some(OnchainSettings {
                confirmations: 1,
                min_receive_amount_sat: 1000,
                min_send_amount_sat: 546,
            }),
            custom: HashMap::new(),
        };

        let payment_processor = Arc::new(MockPaymentProcessor { settings });
        let limits = MintMeltLimits {
            mint_min: Amount::from(1),
            mint_max: Amount::from(10_000),
            melt_min: Amount::from(2_000),
            melt_max: Amount::from(10_000),
        };

        builder
            .add_payment_processor(
                CurrencyUnit::Sat,
                PaymentMethod::Known(KnownMethod::Onchain),
                limits,
                payment_processor,
            )
            .await
            .unwrap();

        let mint_info = builder.current_mint_info();
        let melt_method = &mint_info.nuts.nut05.methods[0];

        assert_eq!(melt_method.min_amount, Some(Amount::from(2_000)));
    }

    #[tokio::test]
    async fn test_add_multiple_payment_processors() {
        let localstore = Arc::new(memory::empty().await.unwrap());
        let mut builder = MintBuilder::new(localstore);

        // Configure the unit first
        builder
            .configure_unit(
                CurrencyUnit::Sat,
                UnitConfig {
                    amounts: vec![1, 2, 4, 8, 16, 32],
                    input_fee_ppk: 0,
                },
            )
            .unwrap();

        // Add Bolt11
        let bolt11_settings = Bolt11Settings {
            mpp: false,
            amountless: true,
            invoice_description: false,
        };
        let settings1 = SettingsResponse {
            unit: "sat".to_string(),
            bolt11: Some(bolt11_settings),
            bolt12: None,
            onchain: None,
            custom: HashMap::new(),
        };
        let processor1 = Arc::new(MockPaymentProcessor {
            settings: settings1,
        });
        builder
            .add_payment_processor(
                CurrencyUnit::Sat,
                PaymentMethod::Known(KnownMethod::Bolt11),
                MintMeltLimits::new(100, 10000),
                processor1,
            )
            .await
            .unwrap();

        // Add Bolt12
        let bolt12_settings = Bolt12Settings {
            amountless: false,
            invoice_description: true,
        };
        let settings2 = SettingsResponse {
            unit: "sat".to_string(),
            bolt11: None,
            bolt12: Some(bolt12_settings),
            onchain: None,
            custom: HashMap::new(),
        };
        let processor2 = Arc::new(MockPaymentProcessor {
            settings: settings2,
        });
        builder
            .add_payment_processor(
                CurrencyUnit::Sat,
                PaymentMethod::Known(KnownMethod::Bolt12),
                MintMeltLimits::new(200, 20000),
                processor2,
            )
            .await
            .unwrap();

        let mint_info = builder.current_mint_info();

        // Should have both methods in NUT04 and NUT05
        assert_eq!(mint_info.nuts.nut04.methods.len(), 2);
        assert_eq!(mint_info.nuts.nut05.methods.len(), 2);
    }

    /// The rotation compares whole seconds of age, so a sub-second interval
    /// would make every active keyset due on every tick. The builder keeps it
    /// off.
    #[tokio::test]
    async fn sub_second_rotation_interval_is_off() {
        let localstore = Arc::new(memory::empty().await.unwrap());

        let builder = MintBuilder::new(localstore)
            .with_keyset_rotation_interval(Some(std::time::Duration::from_millis(500)))
            .with_keyset_final_expiry_ttl(Some(std::time::Duration::from_millis(500)));

        assert!(builder.keyset_rotation_interval.is_none());
        assert!(builder.keyset_final_expiry_ttl.is_none());
    }
    fn active_sat(mint: &Mint) -> cdk_common::KeySetInfo {
        mint.keysets()
            .keysets
            .into_iter()
            .find(|k| k.active && k.unit == CurrencyUnit::Sat)
            .expect("active sat keyset")
    }

    async fn build_sat_mint(
        store: &Arc<MintSqliteDatabase>,
        seed: &[u8],
        fee: u64,
        version: Option<KeySetVersion>,
        custom_path: Option<&str>,
        ttl_secs: Option<u64>,
    ) -> Result<Arc<Mint>, Error> {
        let mut builder = MintBuilder::new(store.clone())
            .with_keyset_version(version)
            .with_keyset_final_expiry_ttl(ttl_secs.map(std::time::Duration::from_secs));
        if let Some(path) = custom_path {
            builder = builder.with_custom_derivation_paths(HashMap::from([(
                CurrencyUnit::Sat,
                path.parse::<DerivationPath>().unwrap(),
            )]));
        }
        builder
            .configure_unit(
                CurrencyUnit::Sat,
                UnitConfig {
                    amounts: vec![1, 2, 4, 8],
                    input_fee_ppk: fee,
                },
            )
            .unwrap();
        builder.build_with_seed(store.clone(), seed).await
    }

    #[tokio::test]
    async fn initial_and_startup_mismatch_keysets_apply_final_expiry_ttl() {
        let store = Arc::new(memory::empty().await.unwrap());
        let seed = seed();

        let before = cdk_common::util::unix_time();
        let mint = build_sat_mint(&store, &seed, 0, None, None, Some(7200))
            .await
            .expect("initial mint");
        let after = cdk_common::util::unix_time();
        let initial = active_sat(&mint);
        let initial_expiry = initial.final_expiry.expect("initial final_expiry");
        assert!((before + 7200..=after + 7200).contains(&initial_expiry));

        // Fee mismatch on restart rotates with the new rolling TTL.
        let before = cdk_common::util::unix_time();
        let restarted = build_sat_mint(&store, &seed, 100, None, None, Some(14400))
            .await
            .expect("restarted mint");
        let after = cdk_common::util::unix_time();
        let rotated = active_sat(&restarted);
        assert_ne!(rotated.id, initial.id);
        let rotated_expiry = rotated.final_expiry.expect("rotated final_expiry");
        assert!((before + 14400..=after + 14400).contains(&rotated_expiry));
    }

    #[tokio::test]
    async fn build_rejects_invalid_final_expiry_ttl() {
        let seed = seed();
        let store = Arc::new(memory::empty().await.unwrap());
        let invalid = |b: MintBuilder| {
            b.with_keyset_rotation_interval(Some(std::time::Duration::from_secs(60)))
                .with_keyset_final_expiry_ttl(Some(std::time::Duration::from_secs(60)))
        };

        assert!(invalid(MintBuilder::new(store.clone()))
            .build_with_seed(store.clone(), &seed)
            .await
            .is_err());

        let db_sig = Arc::new(
            cdk_signatory::db_signatory::DbSignatory::new(
                store.clone(),
                &seed,
                Default::default(),
                Default::default(),
            )
            .await
            .unwrap(),
        );
        assert!(invalid(MintBuilder::new(store))
            .build_with_signatory(Arc::new(cdk_signatory::embedded::Service::new(db_sig)))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn pinned_path_preserves_expiry_and_rejects_expired_switchback() {
        let store = Arc::new(memory::empty().await.unwrap());
        let seed = seed();
        let pin = "m/0'/0'/0'";

        // Pinned V1 with no expiry keeps None across fee mismatch with rolling TTL.
        let initial = active_sat(
            &build_sat_mint(
                &store,
                &seed,
                0,
                Some(KeySetVersion::Version00),
                Some(pin),
                None,
            )
            .await
            .unwrap(),
        );
        let fee_bump = active_sat(
            &build_sat_mint(
                &store,
                &seed,
                100,
                Some(KeySetVersion::Version00),
                Some(pin),
                Some(7200),
            )
            .await
            .unwrap(),
        );
        assert_eq!((fee_bump.id, fee_bump.final_expiry), (initial.id, None));

        // Switching back to an expired historical keyset on a pinned path is rejected.
        let store2 = Arc::new(memory::empty().await.unwrap());
        let expired_v1 = Some(cdk_common::util::unix_time().saturating_sub(10));
        let mut setup = MintBuilder::new(store2.clone())
            .with_keyset_version(Some(KeySetVersion::Version01))
            .with_custom_derivation_paths(HashMap::from([(
                CurrencyUnit::Sat,
                pin.parse::<DerivationPath>().unwrap(),
            )]))
            .with_keyset_rotation(KeysetRotation {
                unit: CurrencyUnit::Sat,
                amounts: vec![1, 2, 4, 8],
                input_fee_ppk: 0,
                keyset_id_type: KeySetVersion::Version00,
                final_expiry: expired_v1,
            })
            .with_keyset_rotation(KeysetRotation {
                unit: CurrencyUnit::Sat,
                amounts: vec![1, 2, 4, 8],
                input_fee_ppk: 0,
                keyset_id_type: KeySetVersion::Version01,
                final_expiry: Some(cdk_common::util::unix_time() + 3600),
            });
        setup
            .configure_unit(
                CurrencyUnit::Sat,
                UnitConfig {
                    amounts: vec![1, 2, 4, 8],
                    input_fee_ppk: 0,
                },
            )
            .unwrap();
        let live_v2 = active_sat(&setup.build_with_seed(store2.clone(), &seed).await.unwrap());

        let err = build_sat_mint(
            &store2,
            &seed,
            0,
            Some(KeySetVersion::Version00),
            Some(pin),
            Some(7200),
        )
        .await
        .expect_err("expired historical V1 must be rejected");
        assert!(matches!(err, Error::ExpiredKeyset));

        let mut tx = store2.begin_transaction().await.unwrap();
        let active = tx.get_active_keysets().await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(active.get(&CurrencyUnit::Sat), Some(&live_v2.id));
    }
}
