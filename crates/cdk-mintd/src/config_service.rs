//! Validation and lifecycle rules for database-backed mintd configuration.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use bip39::Mnemonic;
use bitcoin::bip32::Xpriv;
use bitcoin::hashes::{sha256, Hash};
use bitcoin::secp256k1::Secp256k1;
use bitcoin::Network;
use cdk_signatory::signatory::Signatory;
use thiserror::Error;

use crate::config::{Database, DatabaseEngine, Settings};
use crate::config_store::{ConfigEnvelope, ConfigRepository, ConfigStoreError, DocumentState};
use crate::secret::{SecretRef, SecretRefError, SecretResolveError};
use crate::{BdkWalletPolicy, MintInitializationMode};

const SIGNING_IDENTITY_DOMAIN: &[u8] = b"cdk-mintd/signing-identity/v1\0";
const MIN_NEW_MINT_SEED_BYTES: usize = 32;

/// Cryptographic identity of the configured signer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SigningIdentity {
    pub(crate) pubkey: cdk::nuts::PublicKey,
    pub(crate) fingerprint: String,
}

/// A validated document and its resolved runtime settings.
#[derive(Clone)]
pub struct ResolvedConfiguration {
    /// Original import document containing secret references.
    pub document: String,
    /// Runtime settings with secret references resolved.
    pub settings: Settings,
}

impl fmt::Debug for ResolvedConfiguration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedConfiguration")
            .field("document", &self.document)
            .field("settings", &"[resolved configuration redacted]")
            .finish_non_exhaustive()
    }
}

/// Configuration selected for daemon startup.
#[derive(Clone)]
pub(crate) struct StartupConfiguration {
    pub(crate) resolved: ResolvedConfiguration,
    pub(crate) state: DocumentState,
    pub(crate) revision: u64,
    pub(crate) signing_identity: SigningIdentity,
    pub(crate) remote_signatory: Option<Arc<cdk_signatory::SignatoryRpcClient>>,
    pub(crate) bdk_wallet_policy: BdkWalletPolicy,
}

impl fmt::Debug for StartupConfiguration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StartupConfiguration")
            .field("resolved", &self.resolved)
            .field("state", &self.state)
            .field("revision", &self.revision)
            .field("signing_identity", &self.signing_identity)
            .field("remote_signatory", &self.remote_signatory.is_some())
            .field("bdk_wallet_policy", &self.bdk_wallet_policy)
            .finish()
    }
}

struct SigningIdentityResolution {
    identity: SigningIdentity,
    remote_signatory: Option<Arc<cdk_signatory::SignatoryRpcClient>>,
    remote_keysets: Option<cdk_signatory::signatory::SignatoryKeysets>,
}

/// Historical signing evidence read from the selected mint database.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MintKeysetHistory<'a> {
    pub(crate) keysets: &'a [cdk::mint::MintKeySetInfo],
    pub(crate) used_keysets: &'a HashSet<cdk::nuts::Id>,
}

/// Result of a configuration apply operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// Applying a new document requires a daemon restart.
    pub restart_required: bool,
}

/// Result of a configuration rollback operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RollbackOutcome {
    /// The restored document requires a daemon restart before it is active.
    pub restart_required: bool,
}

/// Database-backed configuration failures.
#[derive(Debug, Error)]
pub enum ConfigurationServiceError {
    /// The TOML document could not be parsed.
    #[error("invalid mintd configuration document: {0}")]
    Parse(#[from] config::ConfigError),

    /// A secret was embedded directly instead of referenced.
    #[error("{field} must use an `env:VARIABLE` or `file:/absolute/path` secret reference")]
    LiteralSecret {
        /// Configuration field containing the literal.
        field: &'static str,
    },

    /// An environment secret could not be resolved.
    #[error("could not resolve {field} from environment variable {name}")]
    EnvironmentSecret {
        /// Configuration field being resolved.
        field: &'static str,
        /// Referenced variable.
        name: String,
    },

    /// A file secret could not be resolved.
    #[error("could not resolve {field} from secret file {}: {source}", path.display())]
    FileSecret {
        /// Configuration field being resolved.
        field: &'static str,
        /// Referenced file.
        path: std::path::PathBuf,
        /// File access failure.
        #[source]
        source: std::io::Error,
    },

    /// A secret reference was empty or resolved to an empty value.
    #[error("secret reference for {field} resolved to an empty value")]
    EmptySecret {
        /// Configuration field being resolved.
        field: &'static str,
    },

    /// Runtime validation rejected the resolved settings.
    #[error("invalid mintd configuration: {0}")]
    Validation(String),

    /// The document points at a different primary database.
    #[error("primary database settings do not match the bootstrap database settings")]
    PrimaryDatabaseChange,

    /// The configured signer could not be identified.
    #[error("could not determine configured mint signing identity: {0}")]
    SigningIdentity(String),

    /// The configured signer differs from the database identity.
    #[error(
        "configured signing identity does not match this mint database; signer migration is not supported"
    )]
    SigningIdentityChange,

    /// Historical keys do not match the configured signing source.
    #[error("configured signer cannot reproduce historical keyset {keyset_id}; preserve the original signing source")]
    HistoricalKeysetMismatch {
        /// Historical keyset that could not be verified.
        keyset_id: cdk::nuts::Id,
    },

    /// Issuance or redemption history references a keyset without metadata.
    #[error("mint database is missing metadata for issued or redeemed keyset {keyset_id}; verify the historical keyset records")]
    UsedKeysetMissingInfo {
        /// Used keyset whose historical metadata is missing.
        keyset_id: cdk::nuts::Id,
    },

    /// A remote mint has no independent keyset history for a metadata repair.
    #[error("cannot verify remote signer: no historical keysets are recorded and the stored public key differs; verify the original signatory and database")]
    RemoteSignerHistoryMissing,

    /// New-mint initialization targeted a database containing mint state.
    #[error(
        "refusing new-mint initialization because the selected database contains existing mint identity or keyset state"
    )]
    NewMintHasExistingState,

    /// A new mint's raw seed was shorter than the required minimum.
    #[error(
        "new mint seed is too short ({actual} bytes); use a randomly generated seed of at least {minimum} bytes or a mnemonic; for an existing mint, preserve its original seed and use config init --existing-mint with its existing database"
    )]
    NewMintSeedTooShort {
        /// Resolved seed length in bytes.
        actual: usize,
        /// Minimum seed length for a new mint.
        minimum: usize,
    },

    /// Existing-mint initialization targeted a database without a mint identity.
    #[error(
        "refusing existing-mint initialization because the selected database does not contain a mint identity; verify the database URL and work directory"
    )]
    ExistingMintMissingIdentity,

    /// An embedded-signatory mint database had no historical keysets.
    #[error(
        "refusing existing-mint initialization because the selected embedded-signatory database does not contain keyset history; verify the database URL and work directory"
    )]
    ExistingMintMissingKeysets,

    /// BDK wallet state did not satisfy an existing-wallet preflight.
    #[cfg(feature = "bdk")]
    #[error("BDK wallet preflight failed: {0}")]
    BdkWalletPreflight(#[source] cdk_bdk::Error),

    /// Persistent configuration storage failed.
    #[error(transparent)]
    Store(#[from] ConfigStoreError),
}

/// Service for the single authoritative configuration record.
#[derive(Debug, Clone)]
pub(crate) struct ConfigurationService {
    repository: ConfigRepository,
    primary_database: Database,
}

impl ConfigurationService {
    pub(crate) fn new(repository: ConfigRepository, primary_database: Database) -> Self {
        Self {
            repository,
            primary_database,
        }
    }

    /// Parses, resolves, and validates an import document.
    pub fn validate_document(
        document: &str,
    ) -> Result<ResolvedConfiguration, ConfigurationServiceError> {
        let mut settings = Settings::try_from_toml(document)?;
        validate_secret_references(&settings)?;
        prune_inactive_configuration(&mut settings);
        resolve_secrets(&mut settings)?;
        crate::validate_settings(&settings)
            .map_err(|error| ConfigurationServiceError::Validation(error.to_string()))?;
        Ok(ResolvedConfiguration {
            document: document.to_owned(),
            settings,
        })
    }

    /// Validates an import document and verifies its configured signer.
    pub(crate) async fn validate_import(
        document: &str,
    ) -> Result<ResolvedConfiguration, ConfigurationServiceError> {
        Ok(Self::validated_import(document).await?.0)
    }

    /// Initializes an empty configuration repository.
    pub(crate) async fn initialize(
        &self,
        document: &str,
        mode: MintInitializationMode,
        database_pubkey: Option<cdk::nuts::PublicKey>,
        history: MintKeysetHistory<'_>,
        work_dir: &Path,
        bdk_wallet_policy: BdkWalletPolicy,
    ) -> Result<(), ConfigurationServiceError> {
        let MintKeysetHistory {
            keysets,
            used_keysets,
        } = history;
        let resolved = Self::validate_document(document)?;
        let signing = resolve_signing_identity_async(&resolved.settings).await?;
        let signing_identity = &signing.identity;
        self.require_primary_database(&resolved.settings.database)?;
        require_initialization_state(
            mode,
            database_pubkey,
            !keysets.is_empty(),
            resolved.settings.enabled_signatory().is_some(),
        )?;
        if mode == MintInitializationMode::Existing {
            verify_existing_signer(
                &resolved.settings,
                &signing,
                keysets,
                used_keysets,
                database_pubkey,
            )?;
        }
        if let Some(seed) = resolved.settings.info.seed.as_ref().filter(|seed| {
            resolved.settings.enabled_signatory().is_none() && seed.len() < MIN_NEW_MINT_SEED_BYTES
        }) {
            match mode {
                MintInitializationMode::New => {
                    return Err(ConfigurationServiceError::NewMintSeedTooShort {
                        actual: seed.len(),
                        minimum: MIN_NEW_MINT_SEED_BYTES,
                    });
                }
                MintInitializationMode::Existing => {
                    tracing::warn!(
                        "Importing an existing mint with a seed shorter than 32 bytes. Preserve \
                         the original seed during migration; changing it changes the mint keys. \
                         Use at least 32 randomly generated bytes for new mints."
                    );
                }
            }
        }
        let effective_bdk_wallet_policy = match mode {
            MintInitializationMode::New if has_bdk_wallet(&resolved.settings) => {
                BdkWalletPolicy::AllowNew
            }
            MintInitializationMode::New => BdkWalletPolicy::RequireExisting,
            MintInitializationMode::Existing => {
                require_existing_bdk_wallet(&resolved.settings, work_dir, bdk_wallet_policy)?
            }
        };
        self.repository
            .initialize(
                ConfigEnvelope::new(resolved.document, signing_identity.fingerprint.clone())
                    .with_new_bdk_wallet_allowed(
                        effective_bdk_wallet_policy == BdkWalletPolicy::AllowNew,
                    ),
            )
            .await?;
        Ok(())
    }

    /// Validates and optionally replaces the authoritative document.
    pub(crate) async fn apply(
        &self,
        document: &str,
        validate_only: bool,
        work_dir: &Path,
        bdk_wallet_policy: BdkWalletPolicy,
    ) -> Result<ApplyOutcome, ConfigurationServiceError> {
        let (resolved, signing_identity) = Self::validated_import(document).await?;
        self.require_primary_database(&resolved.settings.database)?;
        let current = self.repository.active().await?;
        if current.signing_identity != signing_identity.fingerprint {
            return Err(ConfigurationServiceError::SigningIdentityChange);
        }
        let effective_bdk_wallet_policy =
            require_existing_bdk_wallet(&resolved.settings, work_dir, bdk_wallet_policy)?;
        if !validate_only {
            self.repository
                .replace_with_bdk_policy(
                    resolved.document,
                    &signing_identity.fingerprint,
                    effective_bdk_wallet_policy == BdkWalletPolicy::AllowNew,
                )
                .await?;
        }
        Ok(ApplyOutcome {
            restart_required: !validate_only,
        })
    }

    /// Loads and validates the document selected for startup.
    pub(crate) async fn startup(&self) -> Result<StartupConfiguration, ConfigurationServiceError> {
        let envelope = self.repository.active().await?;
        let resolved = Self::validate_document(&envelope.toml)?;
        self.require_primary_database(&resolved.settings.database)?;
        let signing_resolution = resolve_signing_identity_async(&resolved.settings).await?;
        if envelope.signing_identity != signing_resolution.identity.fingerprint {
            return Err(ConfigurationServiceError::SigningIdentityChange);
        }
        Ok(StartupConfiguration {
            resolved,
            state: envelope.state(),
            revision: envelope.revision,
            signing_identity: signing_resolution.identity,
            remote_signatory: signing_resolution.remote_signatory,
            bdk_wallet_policy: match envelope.allow_new_bdk_wallet {
                true => BdkWalletPolicy::AllowNew,
                false => BdkWalletPolicy::RequireExisting,
            },
        })
    }

    /// Returns the stored import document without resolved secrets.
    pub(crate) async fn document(&self) -> Result<String, ConfigurationServiceError> {
        Ok(self.repository.active().await?.toml)
    }

    /// Reports whether the stored configuration still requires a restart.
    #[cfg(any(feature = "management-rpc", test))]
    pub(crate) async fn has_pending_configuration(
        &self,
    ) -> Result<bool, ConfigurationServiceError> {
        Ok(matches!(
            self.repository.active().await?.state(),
            DocumentState::Pending
        ))
    }

    /// Marks the current startup document applied if it has not been replaced.
    pub(crate) async fn mark_applied(
        &self,
        expected_revision: u64,
    ) -> Result<bool, ConfigurationServiceError> {
        Ok(self.repository.mark_applied(expected_revision).await?)
    }

    /// Stages the last configuration known to have reached applied state.
    pub(crate) async fn rollback(&self) -> Result<RollbackOutcome, ConfigurationServiceError> {
        Ok(RollbackOutcome {
            restart_required: self.repository.rollback().await?,
        })
    }

    fn require_primary_database(
        &self,
        configured: &Database,
    ) -> Result<(), ConfigurationServiceError> {
        if !same_primary_database(configured, &self.primary_database) {
            return Err(ConfigurationServiceError::PrimaryDatabaseChange);
        }
        Ok(())
    }

    async fn validated_import(
        document: &str,
    ) -> Result<(ResolvedConfiguration, SigningIdentity), ConfigurationServiceError> {
        let resolved = Self::validate_document(document)?;
        let signing_identity = discover_signing_identity_async(&resolved.settings).await?;
        Ok((resolved, signing_identity))
    }
}

#[cfg(feature = "bdk")]
fn has_bdk_wallet(settings: &Settings) -> bool {
    settings.bdk.is_some()
}

#[cfg(not(feature = "bdk"))]
fn has_bdk_wallet(_settings: &Settings) -> bool {
    false
}

#[cfg(feature = "bdk")]
pub(crate) fn require_existing_bdk_wallet(
    settings: &Settings,
    work_dir: &Path,
    bdk_wallet_policy: BdkWalletPolicy,
) -> Result<BdkWalletPolicy, ConfigurationServiceError> {
    let Some(bdk) = settings.bdk.as_ref() else {
        return Ok(BdkWalletPolicy::RequireExisting);
    };
    let wallet_path = work_dir.join("bdk_wallet/bdk_wallet.sqlite");
    if bdk_wallet_policy == BdkWalletPolicy::AllowNew {
        match std::fs::metadata(&wallet_path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                bdk.validate_wallet_identity()
                    .map_err(ConfigurationServiceError::BdkWalletPreflight)?;
                return Ok(BdkWalletPolicy::AllowNew);
            }
            Err(error) => {
                return Err(ConfigurationServiceError::BdkWalletPreflight(
                    cdk_bdk::Error::Io(error),
                ));
            }
            Ok(_) => {}
        }
    }
    match bdk.validate_existing_wallet(work_dir) {
        Ok(()) => Ok(BdkWalletPolicy::RequireExisting),
        // Loading a fresh BDK wallet creates the SQLite schema before the
        // initial chain-tip request. Retain the explicit creation permission
        // when that request failed and left an uninitialized database.
        Err(cdk_bdk::Error::ExistingWalletNotInitialized { .. })
            if bdk_wallet_policy == BdkWalletPolicy::AllowNew && wallet_path.is_file() =>
        {
            Ok(BdkWalletPolicy::AllowNew)
        }
        Err(error) => Err(ConfigurationServiceError::BdkWalletPreflight(error)),
    }
}

#[cfg(not(feature = "bdk"))]
pub(crate) fn require_existing_bdk_wallet(
    _settings: &Settings,
    _work_dir: &Path,
    _bdk_wallet_policy: BdkWalletPolicy,
) -> Result<BdkWalletPolicy, ConfigurationServiceError> {
    Ok(BdkWalletPolicy::RequireExisting)
}

fn require_initialization_state(
    mode: MintInitializationMode,
    database_pubkey: Option<cdk::nuts::PublicKey>,
    has_keysets: bool,
    uses_remote_signatory: bool,
) -> Result<(), ConfigurationServiceError> {
    match mode {
        MintInitializationMode::New if database_pubkey.is_some() || has_keysets => {
            Err(ConfigurationServiceError::NewMintHasExistingState)
        }
        MintInitializationMode::Existing if database_pubkey.is_none() => {
            Err(ConfigurationServiceError::ExistingMintMissingIdentity)
        }
        MintInitializationMode::Existing if !uses_remote_signatory && !has_keysets => {
            Err(ConfigurationServiceError::ExistingMintMissingKeysets)
        }
        MintInitializationMode::New | MintInitializationMode::Existing => Ok(()),
    }
}

pub(crate) fn discover_signing_identity(
    settings: &Settings,
) -> Result<SigningIdentity, ConfigurationServiceError> {
    let pubkey = if settings.enabled_signatory().is_some() {
        return Err(ConfigurationServiceError::SigningIdentity(
            "remote signatory identity requires asynchronous validation".to_owned(),
        ));
    } else if let Some(seed) = settings
        .info
        .seed
        .as_deref()
        .filter(|seed| !seed.is_empty())
    {
        root_pubkey(seed.as_bytes())?
    } else if let Some(mnemonic) = settings.info.mnemonic.as_deref() {
        let mnemonic = Mnemonic::from_str(mnemonic)
            .map_err(|error| ConfigurationServiceError::SigningIdentity(error.to_string()))?;
        root_pubkey(&mnemonic.to_seed_normalized(""))?
    } else {
        return Err(ConfigurationServiceError::SigningIdentity(
            "no local signing source is configured".to_owned(),
        ));
    };
    Ok(signing_identity_from_pubkey(pubkey))
}

/// Resolves the signer, including a configured remote signatory.
pub(crate) async fn discover_signing_identity_async(
    settings: &Settings,
) -> Result<SigningIdentity, ConfigurationServiceError> {
    Ok(resolve_signing_identity_async(settings).await?.identity)
}

async fn resolve_signing_identity_async(
    settings: &Settings,
) -> Result<SigningIdentityResolution, ConfigurationServiceError> {
    if let Some(signatory) = settings.enabled_signatory() {
        let client = Arc::new(
            cdk_signatory::SignatoryRpcClient::new(
                &signatory.address,
                signatory.port,
                signatory.tls_dir.clone(),
            )
            .await
            .map_err(|error| ConfigurationServiceError::SigningIdentity(error.to_string()))?,
        );
        let keysets = client
            .keysets()
            .await
            .map_err(|error| ConfigurationServiceError::SigningIdentity(error.to_string()))?;
        Ok(SigningIdentityResolution {
            identity: signing_identity_from_pubkey(keysets.pubkey),
            remote_signatory: Some(client),
            remote_keysets: Some(keysets),
        })
    } else {
        Ok(SigningIdentityResolution {
            identity: discover_signing_identity(settings)?,
            remote_signatory: None,
            remote_keysets: None,
        })
    }
}

/// Verifies historical signing keys without creating or reactivating keysets.
fn verify_existing_signer(
    settings: &Settings,
    signing: &SigningIdentityResolution,
    keysets: &[cdk::mint::MintKeySetInfo],
    used_keysets: &HashSet<cdk::nuts::Id>,
    database_pubkey: Option<cdk::nuts::PublicKey>,
) -> Result<(), ConfigurationServiceError> {
    match &signing.remote_keysets {
        Some(remote_keysets) => {
            verify_remote_keysets(remote_keysets, keysets, used_keysets, database_pubkey)?;
        }
        None => {
            if keysets.is_empty() {
                return Err(ConfigurationServiceError::ExistingMintMissingKeysets);
            }
            let seed = local_seed(settings)?;
            verify_local_keysets(&seed, keysets, used_keysets)?;
        }
    }
    Ok(())
}

fn local_seed(settings: &Settings) -> Result<Vec<u8>, ConfigurationServiceError> {
    match settings.info.seed.as_deref() {
        Some(seed) if !seed.is_empty() => Ok(seed.as_bytes().to_vec()),
        _ => Ok(
            Mnemonic::from_str(settings.info.mnemonic.as_deref().ok_or_else(|| {
                ConfigurationServiceError::SigningIdentity(
                    "no local signing source is configured".to_owned(),
                )
            })?)
            .map_err(|error| ConfigurationServiceError::SigningIdentity(error.to_string()))?
            .to_seed_normalized("")
            .to_vec(),
        ),
    }
}

fn verify_local_keysets(
    seed: &[u8],
    keysets: &[cdk::mint::MintKeySetInfo],
    used_keysets: &HashSet<cdk::nuts::Id>,
) -> Result<(), ConfigurationServiceError> {
    let secp = Secp256k1::new();
    let xpriv = Xpriv::new_master(Network::Bitcoin, seed)
        .map_err(|error| ConfigurationServiceError::SigningIdentity(error.to_string()))?;
    for info in keysets {
        let derived = cdk::nuts::MintKeySet::generate_from_xpriv(
            &secp,
            xpriv,
            &info.amounts,
            info.unit.clone(),
            info.derivation_path.clone(),
            info.input_fee_ppk,
            info.final_expiry,
            info.id.get_version(),
        );
        cdk::nuts::KeySet {
            id: info.id,
            unit: info.unit.clone(),
            active: Some(info.active),
            keys: derived.keys.into(),
            input_fee_ppk: info.input_fee_ppk,
            final_expiry: info.final_expiry,
        }
        .verify_id_for_legacy_nutshell_migration()
        .map_err(|_| ConfigurationServiceError::HistoricalKeysetMismatch { keyset_id: info.id })?;
    }
    let mut used_keysets: Vec<_> = used_keysets.iter().collect();
    used_keysets.sort_unstable();
    for id in used_keysets {
        if !keysets.iter().any(|info| info.id == *id) {
            return Err(ConfigurationServiceError::UsedKeysetMissingInfo { keyset_id: *id });
        }
    }
    Ok(())
}

fn verify_remote_keysets(
    remote: &cdk_signatory::signatory::SignatoryKeysets,
    keysets: &[cdk::mint::MintKeySetInfo],
    used_keysets: &HashSet<cdk::nuts::Id>,
    database_pubkey: Option<cdk::nuts::PublicKey>,
) -> Result<(), ConfigurationServiceError> {
    if keysets.is_empty() && used_keysets.is_empty() && database_pubkey != Some(remote.pubkey) {
        return Err(ConfigurationServiceError::RemoteSignerHistoryMissing);
    }
    let mut used_keysets: Vec<_> = used_keysets.iter().collect();
    used_keysets.sort_unstable();
    for id in keysets.iter().map(|info| &info.id).chain(used_keysets) {
        let keyset = remote
            .keysets
            .iter()
            .find(|keyset| keyset.id == *id)
            .ok_or(ConfigurationServiceError::HistoricalKeysetMismatch { keyset_id: *id })?;
        cdk::nuts::KeySet::from(keyset)
            .verify_id_for_legacy_nutshell_migration()
            .map_err(|_| ConfigurationServiceError::HistoricalKeysetMismatch { keyset_id: *id })?;
    }
    Ok(())
}

fn root_pubkey(seed: &[u8]) -> Result<cdk::nuts::PublicKey, ConfigurationServiceError> {
    let secp = Secp256k1::new();
    let xpriv = Xpriv::new_master(Network::Bitcoin, seed)
        .map_err(|error| ConfigurationServiceError::SigningIdentity(error.to_string()))?;
    Ok(xpriv.to_keypair(&secp).public_key().into())
}

fn signing_identity_from_pubkey(pubkey: cdk::nuts::PublicKey) -> SigningIdentity {
    let mut input = SIGNING_IDENTITY_DOMAIN.to_vec();
    input.extend_from_slice(&pubkey.to_bytes());
    SigningIdentity {
        pubkey,
        fingerprint: sha256::Hash::hash(&input).to_string(),
    }
}

fn same_primary_database(configured: &Database, bootstrap: &Database) -> bool {
    if configured.engine != bootstrap.engine {
        return false;
    }
    if configured.engine != DatabaseEngine::Postgres {
        return true;
    }
    match (&configured.postgres, &bootstrap.postgres) {
        (Some(configured), Some(bootstrap)) => {
            #[cfg(feature = "postgres")]
            let same_tls_policy = {
                let connection = |config: &crate::config::PostgresConfig| {
                    cdk_postgres::PgConfig::new(&config.url, config.tls_mode.as_deref(), None, None)
                };
                connection(configured)
                    .has_same_tls_policy(&connection(bootstrap))
                    .unwrap_or(false)
            };
            #[cfg(not(feature = "postgres"))]
            let same_tls_policy = configured.tls_mode == bootstrap.tls_mode;

            configured.url == bootstrap.url
                && same_tls_policy
                && configured.max_connections == bootstrap.max_connections
                && configured.connection_timeout_seconds == bootstrap.connection_timeout_seconds
        }
        _ => false,
    }
}

pub(crate) fn prune_inactive_configuration(settings: &mut Settings) {
    if settings.database.engine != DatabaseEngine::Postgres {
        settings.database.postgres = None;
    }
    if settings
        .auth
        .as_ref()
        .is_some_and(|auth| !auth.auth_enabled)
    {
        settings.auth = None;
    }
    if settings.auth.is_none() || settings.database.engine != DatabaseEngine::Postgres {
        settings.auth_database = None;
    }
    if settings
        .signatory
        .as_ref()
        .is_some_and(|signatory| !signatory.enabled)
    {
        settings.signatory = None;
    }

    #[cfg(feature = "ldk-node")]
    if !settings
        .payment_backend
        .iter()
        .any(|backend| backend.backend == crate::config::PaymentBackendType::LdkNode)
    {
        settings.ldk_node = None;
    }
    #[cfg(feature = "bdk")]
    if !settings
        .onchain
        .as_ref()
        .is_some_and(|onchain| onchain.onchain_backend == crate::config::OnchainBackend::Bdk)
    {
        settings.bdk = None;
    }
}

fn validate_secret_references(settings: &Settings) -> Result<(), ConfigurationServiceError> {
    #[cfg(feature = "federation")]
    if let Some(federation) = &settings.federation {
        #[cfg(feature = "federation-bark")]
        validate_optional_secret_reference(
            federation.bark.operational_seed_hex.as_deref(),
            "federation.bark.operational_seed_hex",
        )?;
        #[cfg(feature = "federation-bark")]
        validate_optional_secret_reference(
            federation.bark.receive_secret_key_hex.as_deref(),
            "federation.bark.receive_secret_key_hex",
        )?;
        #[cfg(feature = "federation-bark")]
        {
            validate_optional_secret_reference(
                federation.bark.server_access_token.as_deref(),
                "federation.bark.server_access_token",
            )?;
            validate_optional_secret_reference(
                federation.bark.bitcoind_password.as_deref(),
                "federation.bark.bitcoind_password",
            )?;
        }
        validate_optional_secret_reference(
            federation.onchain_wallet.bitcoind_rpc_password.as_deref(),
            "federation.onchain_wallet.bitcoind_rpc_password",
        )?;
    }
    validate_optional_secret_reference(settings.info.seed.as_deref(), "info.seed")?;
    validate_optional_secret_reference(settings.info.mnemonic.as_deref(), "info.mnemonic")?;

    if let Some(postgres) = settings.database.postgres.as_ref() {
        validate_secret_reference(&postgres.url, "database.postgres.url")?;
    }
    if let Some(postgres) = settings
        .auth_database
        .as_ref()
        .and_then(|database| database.postgres.as_ref())
    {
        validate_secret_reference(&postgres.url, "auth_database.postgres.url")?;
    }
    #[cfg(feature = "bdk")]
    if let Some(bdk) = settings.bdk.as_ref() {
        validate_optional_secret_reference(
            bdk.bitcoind_rpc_password.as_deref(),
            "bdk.bitcoind_rpc_password",
        )?;
        validate_optional_secret_reference(bdk.mnemonic.as_deref(), "bdk.mnemonic")?;
    }
    #[cfg(feature = "ldk-node")]
    if let Some(ldk_node) = settings.ldk_node.as_ref() {
        validate_optional_secret_reference(
            ldk_node.bitcoind_rpc_password.as_deref(),
            "ldk_node.bitcoind_rpc_password",
        )?;
        validate_optional_secret_reference(
            ldk_node.ldk_node_mnemonic.as_deref(),
            "ldk_node.ldk_node_mnemonic",
        )?;
    }
    #[cfg(feature = "redis")]
    if let cdk_axum::cache::Backend::Redis(redis) = &settings.info.http_cache.backend {
        validate_secret_reference(
            &redis.connection_string,
            "info.http_cache.connection_string",
        )?;
        if let Some(cluster_nodes) = redis.cluster_nodes.as_ref() {
            for node in cluster_nodes {
                validate_secret_reference(node, "info.http_cache.cluster_nodes")?;
            }
        }
    }
    Ok(())
}

fn validate_optional_secret_reference(
    value: Option<&str>,
    field: &'static str,
) -> Result<(), ConfigurationServiceError> {
    if let Some(value) = value {
        validate_secret_reference(value, field)?;
    }
    Ok(())
}

fn validate_secret_reference(
    value: &str,
    field: &'static str,
) -> Result<(), ConfigurationServiceError> {
    if value.is_empty() {
        return Ok(());
    }
    SecretRef::parse(value).map_err(|error| match error {
        SecretRefError::EmptyEnvironmentName => ConfigurationServiceError::EmptySecret { field },
        SecretRefError::Literal
        | SecretRefError::EmptyFilePath
        | SecretRefError::RelativeFilePath { .. } => {
            ConfigurationServiceError::LiteralSecret { field }
        }
    })?;
    Ok(())
}

fn resolve_secrets(settings: &mut Settings) -> Result<(), ConfigurationServiceError> {
    #[cfg(feature = "federation")]
    if let Some(federation) = &mut settings.federation {
        #[cfg(feature = "federation-bark")]
        resolve_optional_trimmed_secret(
            &mut federation.bark.operational_seed_hex,
            "federation.bark.operational_seed_hex",
        )?;
        #[cfg(feature = "federation-bark")]
        resolve_optional_trimmed_secret(
            &mut federation.bark.receive_secret_key_hex,
            "federation.bark.receive_secret_key_hex",
        )?;
        #[cfg(feature = "federation-bark")]
        {
            resolve_optional_secret(
                &mut federation.bark.server_access_token,
                "federation.bark.server_access_token",
            )?;
            resolve_optional_secret(
                &mut federation.bark.bitcoind_password,
                "federation.bark.bitcoind_password",
            )?;
        }
        resolve_optional_secret(
            &mut federation.onchain_wallet.bitcoind_rpc_password,
            "federation.onchain_wallet.bitcoind_rpc_password",
        )?;
    }
    if settings.enabled_signatory().is_none() {
        resolve_optional_secret(&mut settings.info.seed, "info.seed")?;
        resolve_optional_trimmed_secret(&mut settings.info.mnemonic, "info.mnemonic")?;
    }

    if let Some(postgres) = settings.database.postgres.as_mut() {
        resolve_secret(&mut postgres.url, "database.postgres.url")?;
    }
    if let Some(postgres) = settings
        .auth_database
        .as_mut()
        .and_then(|database| database.postgres.as_mut())
    {
        resolve_secret(&mut postgres.url, "auth_database.postgres.url")?;
    }
    #[cfg(feature = "bdk")]
    if let Some(bdk) = settings.bdk.as_mut() {
        resolve_optional_secret(&mut bdk.bitcoind_rpc_password, "bdk.bitcoind_rpc_password")?;
        resolve_optional_trimmed_secret(&mut bdk.mnemonic, "bdk.mnemonic")?;
    }
    #[cfg(feature = "ldk-node")]
    if let Some(ldk_node) = settings.ldk_node.as_mut() {
        resolve_optional_secret(
            &mut ldk_node.bitcoind_rpc_password,
            "ldk_node.bitcoind_rpc_password",
        )?;
        resolve_optional_trimmed_secret(
            &mut ldk_node.ldk_node_mnemonic,
            "ldk_node.ldk_node_mnemonic",
        )?;
    }
    #[cfg(feature = "redis")]
    if let cdk_axum::cache::Backend::Redis(redis) = &mut settings.info.http_cache.backend {
        resolve_secret(
            &mut redis.connection_string,
            "info.http_cache.connection_string",
        )?;
        if let Some(cluster_nodes) = redis.cluster_nodes.as_mut() {
            for node in cluster_nodes {
                resolve_secret(node, "info.http_cache.cluster_nodes")?;
            }
        }
    }
    Ok(())
}

fn resolve_optional_secret(
    value: &mut Option<String>,
    field: &'static str,
) -> Result<(), ConfigurationServiceError> {
    if let Some(value) = value.as_mut() {
        resolve_secret(value, field)?;
    }
    Ok(())
}

fn resolve_optional_trimmed_secret(
    value: &mut Option<String>,
    field: &'static str,
) -> Result<(), ConfigurationServiceError> {
    if let Some(value) = value.as_mut() {
        resolve_trimmed_secret(value, field)?;
    }
    Ok(())
}

fn resolve_secret(
    value: &mut String,
    field: &'static str,
) -> Result<(), ConfigurationServiceError> {
    resolve_secret_with(value, field, |resolved| resolved)
}

fn resolve_trimmed_secret(
    value: &mut String,
    field: &'static str,
) -> Result<(), ConfigurationServiceError> {
    resolve_secret_with(value, field, |resolved| resolved.trim().to_owned())
}

fn resolve_secret_with(
    value: &mut String,
    field: &'static str,
    normalize: impl FnOnce(String) -> String,
) -> Result<(), ConfigurationServiceError> {
    validate_secret_reference(value, field)?;
    if value.is_empty() {
        return Ok(());
    }
    let reference = SecretRef::parse(value).map_err(|error| match error {
        SecretRefError::EmptyEnvironmentName => ConfigurationServiceError::EmptySecret { field },
        SecretRefError::Literal
        | SecretRefError::EmptyFilePath
        | SecretRefError::RelativeFilePath { .. } => {
            ConfigurationServiceError::LiteralSecret { field }
        }
    })?;
    let resolved = reference.resolve().map_err(|error| match error {
        SecretResolveError::Environment { name } => {
            ConfigurationServiceError::EnvironmentSecret { field, name }
        }
        SecretResolveError::File { path, source } => ConfigurationServiceError::FileSecret {
            field,
            path,
            source,
        },
    })?;
    let resolved = normalize(resolved);
    if resolved.is_empty() {
        return Err(ConfigurationServiceError::EmptySecret { field });
    }
    *value = resolved;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "sqlite")]
    use std::sync::Arc;

    #[cfg(feature = "sqlite")]
    use cdk_sqlite::mint::memory;

    use super::*;

    #[cfg(all(feature = "federation-bark", feature = "fakewallet"))]
    #[test]
    fn federation_secrets_resolve_without_entering_the_stored_document() {
        let directory = crate::test_utils::unique_temp_path("federation_configuration_secrets");
        std::fs::create_dir_all(&directory).expect("secret directory");
        let seed = directory.join("seed");
        std::fs::write(&seed, "ab".repeat(64)).expect("secret seed");
        let key = directory.join("key");
        std::fs::write(&key, "cd".repeat(32)).expect("secret key");
        let reference = format!("file:{}", seed.display());
        let source = format!(
            "{}\n[federation]\nenabled = true\n[federation.bark]\noperational_seed_hex = \"{}\"\nreceive_secret_key_hex = \"file:{}\"\n",
            document(&reference, "federation" ).replace("mnemonic =", "seed ="), reference, key.display()
        );
        let resolved =
            ConfigurationService::validate_document(&source).expect("resolve configuration");
        assert_eq!(resolved.document, source);
        let federation = resolved.settings.federation.expect("federation settings");
        assert_eq!(
            federation.bark.operational_seed_hex.as_deref(),
            Some("ab".repeat(64).as_str())
        );
        assert_eq!(
            federation.bark.receive_secret_key_hex.as_deref(),
            Some("cd".repeat(32).as_str())
        );
        let literal = source.replace(
            &format!("operational_seed_hex = \"{reference}\""),
            &format!("operational_seed_hex = \"{}\"", "ab".repeat(64)),
        );
        assert!(ConfigurationService::validate_document(&literal).is_err());
        std::fs::remove_dir_all(directory).expect("remove secrets");
    }

    const TEST_MNEMONIC_ONE: &str =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    const TEST_MNEMONIC_TWO: &str =
        "legal winner thank year wave sausage worth useful legal winner thank yellow";

    #[cfg(all(feature = "sqlite", feature = "bdk"))]
    #[tokio::test]
    async fn bdk_preflight_retries_uninitialized_wallet_only_with_creation_permission() {
        let work_dir = crate::test_utils::unique_temp_path("bdk_failed_initialization");
        let wallet_path = work_dir.join("bdk_wallet/bdk_wallet.sqlite");
        let mut settings = Settings {
            bdk: Some(crate::config::Bdk {
                mnemonic: Some(TEST_MNEMONIC_ONE.to_string()),
                network: Some("regtest".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let kv = Arc::new(memory::empty().await.expect("in-memory database"));
        let create_backend = |chain_source| {
            cdk_bdk::CdkBdk::new(
                bip39::Mnemonic::parse(TEST_MNEMONIC_ONE).expect("mnemonic"),
                bitcoin::Network::Regtest,
                chain_source,
                work_dir.to_string_lossy().into_owned(),
                cdk::types::FeeReserve {
                    min_fee_reserve: cdk::Amount::new(1, cdk_common::CurrencyUnit::Sat).into(),
                    percent_fee_reserve: 0.02,
                },
                kv.clone(),
                None,
                1,
                0,
                546,
                60,
                None,
                None,
            )
        };
        // Reserve a local port without listening so RPC reliably fails.
        let socket = tokio::net::TcpSocket::new_v4().expect("RPC socket");
        socket
            .bind("127.0.0.1:0".parse().expect("RPC address"))
            .expect("reserve RPC port");
        let port = socket.local_addr().expect("RPC address").port();
        let rpc = cdk_bdk::ChainSource::BitcoinRpc(cdk_bdk::BitcoinRpcConfig {
            host: "127.0.0.1".to_string(),
            port,
            user: "user".to_string(),
            password: "password".to_string(),
            wallet_rescan_from_height: None,
            request_timeout_secs: cdk_bdk::DEFAULT_CHAIN_REQUEST_TIMEOUT_SECS,
        });
        for _ in 0..2 {
            assert_eq!(
                require_existing_bdk_wallet(&settings, &work_dir, BdkWalletPolicy::AllowNew)
                    .expect("creation permission survives failed startup"),
                BdkWalletPolicy::AllowNew
            );
            assert!(matches!(
                create_backend(rpc.clone()),
                Err(cdk_bdk::Error::WalletEngine(
                    cdk_bdk::WalletError::ChainTipFetchFailed { .. }
                ))
            ));
            assert!(wallet_path.is_file());
            assert!(matches!(
                require_existing_bdk_wallet(&settings, &work_dir, BdkWalletPolicy::RequireExisting),
                Err(ConfigurationServiceError::BdkWalletPreflight(
                    cdk_bdk::Error::ExistingWalletNotInitialized { .. }
                ))
            ));
        }

        // Esplora initialization needs no live node, allowing us to verify that
        // the leftover database can become a valid persisted wallet.
        drop(
            create_backend(cdk_bdk::ChainSource::Esplora(cdk_bdk::EsploraConfig {
                url: "http://127.0.0.1:1".to_string(),
                parallel_requests: 1,
                request_timeout_secs: cdk_bdk::DEFAULT_CHAIN_REQUEST_TIMEOUT_SECS,
                max_retries: cdk_bdk::DEFAULT_ESPLORA_MAX_RETRIES,
            }))
            .expect("initialize leftover database"),
        );
        for policy in [BdkWalletPolicy::AllowNew, BdkWalletPolicy::RequireExisting] {
            assert_eq!(
                require_existing_bdk_wallet(&settings, &work_dir, policy)
                    .expect("initialized wallet passes preflight"),
                BdkWalletPolicy::RequireExisting
            );
        }
        settings.bdk.as_mut().expect("BDK settings").mnemonic = Some(TEST_MNEMONIC_TWO.to_string());
        assert!(matches!(
            require_existing_bdk_wallet(&settings, &work_dir, BdkWalletPolicy::AllowNew),
            Err(ConfigurationServiceError::BdkWalletPreflight(
                cdk_bdk::Error::Wallet(_)
            ))
        ));
        let bdk = settings.bdk.as_mut().expect("BDK settings");
        bdk.mnemonic = Some(TEST_MNEMONIC_ONE.to_string());
        bdk.network = Some("signet".to_string());
        assert!(matches!(
            require_existing_bdk_wallet(&settings, &work_dir, BdkWalletPolicy::AllowNew),
            Err(ConfigurationServiceError::BdkWalletPreflight(
                cdk_bdk::Error::Wallet(_)
            ))
        ));
        std::fs::remove_dir_all(&work_dir).expect("remove test wallet");
    }

    #[cfg(feature = "bdk")]
    #[test]
    fn bdk_creation_permission_rejects_invalid_wallet_paths_and_databases() {
        let work_dir = crate::test_utils::unique_temp_path("bdk_invalid_wallet");
        let wallet_path = work_dir.join("bdk_wallet/bdk_wallet.sqlite");
        let settings = Settings {
            bdk: Some(crate::config::Bdk {
                mnemonic: Some(TEST_MNEMONIC_ONE.to_string()),
                network: Some("regtest".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        std::fs::create_dir_all(&wallet_path).expect("create invalid wallet directory");
        assert!(
            require_existing_bdk_wallet(&settings, &work_dir, BdkWalletPolicy::AllowNew).is_err()
        );
        std::fs::remove_dir(&wallet_path).expect("remove invalid wallet directory");
        std::fs::write(&wallet_path, b"not a SQLite database").expect("write invalid database");
        assert!(
            require_existing_bdk_wallet(&settings, &work_dir, BdkWalletPolicy::AllowNew).is_err()
        );
        std::fs::write(&wallet_path, []).expect("write empty database");
        assert_eq!(
            require_existing_bdk_wallet(&settings, &work_dir, BdkWalletPolicy::AllowNew)
                .expect("empty database permits initialization"),
            BdkWalletPolicy::AllowNew
        );
        assert_eq!(std::fs::metadata(&wallet_path).expect("metadata").len(), 0);
        std::fs::remove_dir_all(&work_dir).expect("remove test wallet");
    }

    #[cfg(feature = "fakewallet")]
    fn document(secret_reference: &str, name: &str) -> String {
        format!(
            r#"
[info]
mnemonic = "{secret_reference}"

[mint_info]
name = "{name}"

[payment_backend]
backend = "fakewallet"

[fake_wallet]

[database]
engine = "sqlite"
"#
        )
    }

    #[cfg(all(feature = "postgres", feature = "fakewallet"))]
    #[tokio::test]
    async fn config_validate_checks_postgres_tls_without_connecting() {
        let mnemonic_path = crate::test_utils::unique_temp_path("validate_tls_mnemonic");
        let primary_path = crate::test_utils::unique_temp_path("validate_tls_primary_url");
        let auth_path = crate::test_utils::unique_temp_path("validate_tls_auth_url");
        std::fs::write(&mnemonic_path, TEST_MNEMONIC_ONE).expect("write mnemonic");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listen");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let port = listener.local_addr().expect("listener address").port();
        let url = format!("postgres://mint:secret-password@127.0.0.1:{port}/cdk");
        let base = document(&format!("file:{}", mnemonic_path.display()), "validate TLS")
            .replace("engine = \"sqlite\"", "engine = \"postgres\"");

        for section in ["database.postgres", "auth_database.postgres"] {
            for (explicit, suffix, valid) in [
                ("tls_mode = \"verify-full\"", "", true),
                ("tls_mode = \"requre\"", "", false), // typos: ignore
                ("", "?sslmode=requre", false),       // typos: ignore
            ] {
                let (primary_mode, auth_mode) = match section {
                    "database.postgres" => {
                        std::fs::write(&primary_path, format!("{url}{suffix}"))
                            .expect("primary URL");
                        std::fs::write(&auth_path, &url).expect("auth URL");
                        (explicit, "")
                    }
                    _ => {
                        std::fs::write(&primary_path, &url).expect("primary URL");
                        std::fs::write(&auth_path, format!("{url}{suffix}")).expect("auth URL");
                        ("", explicit)
                    }
                };
                let document = format!(
                    r#"{base}
[database.postgres]
url = "file:{}"
{primary_mode}

[auth]
auth_enabled = true
openid_discovery = "https://issuer.example.com/.well-known/openid-configuration"
openid_client_id = "mint"

[auth_database.postgres]
url = "file:{}"
{auth_mode}
"#,
                    primary_path.display(),
                    auth_path.display(),
                );
                let result = crate::validate_configuration_document(&document).await;
                match valid {
                    true => result.expect("valid PostgreSQL settings require no connection"),
                    false => {
                        let message = result.expect_err("invalid PostgreSQL settings").to_string();
                        assert!(message.contains(&format!("[{section}]")), "{message}");
                        assert!(!message.contains("secret-password"), "{message}");
                    }
                }
                let error = listener
                    .accept()
                    .expect_err("validation must not connect to PostgreSQL");
                assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
            }
        }
        for path in [mnemonic_path, primary_path, auth_path] {
            std::fs::remove_file(path).expect("remove test secret");
        }
    }

    #[cfg(feature = "fakewallet")]
    fn remote_signatory_document(info_fields: &str, extra_sections: &str) -> String {
        format!(
            r#"
[info]
{info_fields}

[signatory]
enabled = true
allow_insecure = true

[payment_backend]
backend = "fakewallet"

[fake_wallet]

[database]
engine = "sqlite"

{extra_sections}
"#
        )
    }

    #[cfg(feature = "sqlite")]
    async fn service() -> ConfigurationService {
        let database = Arc::new(memory::empty().await.expect("in-memory database"));
        ConfigurationService::new(ConfigRepository::new(database), Database::default())
    }

    #[test]
    fn literal_signing_secret_is_rejected() {
        let error = ConfigurationService::validate_document(
            r#"
[info]
mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about"
"#,
        )
        .expect_err("literal mnemonic should fail");
        assert!(matches!(
            error,
            ConfigurationServiceError::LiteralSecret {
                field: "info.mnemonic"
            }
        ));
    }

    #[cfg(feature = "fakewallet")]
    #[test]
    fn remote_signatory_rejects_local_signing_material_without_resolving_it() {
        let missing_secret =
            crate::test_utils::unique_temp_path("remote_signatory_unused_local_secret");
        let document = format!(
            r#"
[info]
mnemonic = "file:{}"

[signatory]
enabled = true
allow_insecure = true

[payment_backend]
backend = "fakewallet"

[fake_wallet]

[database]
engine = "sqlite"
"#,
            missing_secret.display()
        );
        let error = ConfigurationService::validate_document(&document)
            .expect_err("remote and local signing sources should conflict");
        assert!(
            matches!(
                &error,
                ConfigurationServiceError::Validation(message)
                    if message.contains("Remote signatory configuration cannot include")
            ),
            "unexpected error: {error}"
        );
    }

    #[cfg(feature = "fakewallet")]
    #[test]
    fn remote_signatory_configuration_does_not_require_local_signing_material() {
        let resolved = ConfigurationService::validate_document(
            r#"
[signatory]
enabled = true
allow_insecure = true

[payment_backend]
backend = "fakewallet"

[fake_wallet]

[database]
engine = "sqlite"
"#,
        )
        .expect("remote signatory should be a complete signing source");
        assert!(resolved.settings.info.seed.is_none());
        assert!(resolved.settings.info.mnemonic.is_none());
    }

    #[cfg(feature = "fakewallet")]
    #[test]
    fn literal_secrets_in_inactive_or_skipped_sections_are_rejected() {
        let assert_rejected = |document: String, expected_field| {
            let error = ConfigurationService::validate_document(&document)
                .expect_err("literal secret should be rejected before pruning");
            assert!(
                matches!(
                    error,
                    ConfigurationServiceError::LiteralSecret { field }
                        if field == expected_field
                ),
                "unexpected error for {expected_field}: {error}"
            );
        };

        assert_rejected(
            remote_signatory_document(r#"seed = "plaintext-secret""#, ""),
            "info.seed",
        );
        assert_rejected(
            remote_signatory_document(
                "",
                r#"
[database.postgres]
url = "postgresql://operator:plaintext-secret@localhost/cdk"
"#,
            ),
            "database.postgres.url",
        );
        assert_rejected(
            remote_signatory_document(
                "",
                r#"
[auth_database.postgres]
url = "postgresql://operator:plaintext-secret@localhost/cdk"
"#,
            ),
            "auth_database.postgres.url",
        );

        #[cfg(feature = "bdk")]
        assert_rejected(
            remote_signatory_document(
                "",
                r#"
[bdk]
mnemonic = "plaintext-secret"
"#,
            ),
            "bdk.mnemonic",
        );
        #[cfg(feature = "ldk-node")]
        assert_rejected(
            remote_signatory_document(
                "",
                r#"
[ldk_node]
ldk_node_mnemonic = "plaintext-secret"
"#,
            ),
            "ldk_node.ldk_node_mnemonic",
        );
        #[cfg(feature = "redis")]
        assert_rejected(
            remote_signatory_document(
                "",
                r#"
[info.http_cache]
backend = "redis"
connection_string = "redis://operator:plaintext-secret@localhost"
"#,
            ),
            "info.http_cache.connection_string",
        );
        #[cfg(feature = "redis")]
        assert_rejected(
            remote_signatory_document(
                "",
                r#"
[info.http_cache]
backend = "redis"
connection_string = ""
cluster_nodes = ["redis://operator:plaintext-secret@localhost"]
"#,
            ),
            "info.http_cache.cluster_nodes",
        );
    }

    #[cfg(feature = "fakewallet")]
    #[test]
    fn inactive_secret_references_are_validated_but_not_resolved() {
        let _env_lock = crate::test_utils::env_lock();
        const MISSING: &str = "CDK_MINTD_TEST_MISSING_INACTIVE_POSTGRES_SECRET";
        std::env::remove_var(MISSING);
        let document = remote_signatory_document(
            "",
            &format!(
                r#"
[database.postgres]
url = "env:{MISSING}"
"#
            ),
        );

        ConfigurationService::validate_document(&document)
            .expect("inactive valid reference should not be resolved");
    }

    #[cfg(all(feature = "sqlite", feature = "fakewallet"))]
    #[tokio::test]
    async fn rejected_inactive_literal_secret_is_not_persisted() {
        let service = service().await;
        let document = remote_signatory_document(
            "",
            r#"
[database.postgres]
url = "postgresql://operator:plaintext-secret@localhost/cdk"
"#,
        );

        assert!(matches!(
            service
                .initialize(
                    &document,
                    MintInitializationMode::New,
                    None,
                    MintKeysetHistory {
                        keysets: &[],
                        used_keysets: &HashSet::new()
                    },
                    Path::new("."),
                    BdkWalletPolicy::RequireExisting,
                )
                .await,
            Err(ConfigurationServiceError::LiteralSecret {
                field: "database.postgres.url"
            })
        ));
        assert!(matches!(
            service.document().await,
            Err(ConfigurationServiceError::Store(
                ConfigStoreError::NotInitialized
            ))
        ));
    }

    #[cfg(feature = "fakewallet")]
    #[test]
    fn missing_empty_and_relative_secret_references_are_rejected() {
        let _env_lock = crate::test_utils::env_lock();
        const MISSING: &str = "CDK_MINTD_TEST_MISSING_CONFIG_SECRET";
        const EMPTY: &str = "CDK_MINTD_TEST_EMPTY_CONFIG_SECRET";
        std::env::remove_var(MISSING);
        std::env::set_var(EMPTY, "  ");

        assert!(matches!(
            ConfigurationService::validate_document(&document(
                &format!("env:{MISSING}"),
                "missing"
            )),
            Err(ConfigurationServiceError::EnvironmentSecret { .. })
        ));
        assert!(matches!(
            ConfigurationService::validate_document(&document(&format!("env:{EMPTY}"), "empty")),
            Err(ConfigurationServiceError::EmptySecret { .. })
        ));
        assert!(matches!(
            ConfigurationService::validate_document(&document("file:relative/secret", "relative")),
            Err(ConfigurationServiceError::LiteralSecret { .. })
        ));

        std::env::remove_var(EMPTY);
    }

    #[cfg(all(feature = "sqlite", feature = "fakewallet"))]
    #[tokio::test]
    async fn new_mint_initialization_checks_resolved_seed_byte_length() {
        let secret_path = crate::test_utils::unique_temp_path("new_mint_seed_length");
        let document = document(&format!("file:{}", secret_path.display()), "new-mint")
            .replace("mnemonic =", "seed =");

        for seed in [
            "a".to_string(),
            "a".repeat(31),
            "a".repeat(32),
            "é".repeat(16),
        ] {
            std::fs::write(&secret_path, &seed).expect("write seed");
            let service = service().await;
            let result = service
                .initialize(
                    &document,
                    MintInitializationMode::New,
                    None,
                    MintKeysetHistory {
                        keysets: &[],
                        used_keysets: &HashSet::new(),
                    },
                    Path::new("."),
                    BdkWalletPolicy::RequireExisting,
                )
                .await;

            match seed.len() {
                0..=31 => {
                    assert!(matches!(
                        result,
                        Err(ConfigurationServiceError::NewMintSeedTooShort {
                            actual,
                            minimum: 32,
                        }) if actual == seed.len()
                    ));
                    assert!(matches!(
                        service.document().await,
                        Err(ConfigurationServiceError::Store(
                            ConfigStoreError::NotInitialized
                        ))
                    ));
                }
                _ => {
                    result.expect("32-byte seed should initialize a new mint");
                    assert_eq!(service.document().await.expect("stored document"), document);
                }
            }
        }

        std::fs::remove_file(secret_path).expect("remove seed");
    }

    #[cfg(all(feature = "sqlite", feature = "fakewallet"))]
    fn historical_keysets_for_document(document: &str) -> Vec<cdk::mint::MintKeySetInfo> {
        let settings = ConfigurationService::validate_document(document)
            .expect("settings")
            .settings;
        let seed = local_seed(&settings).expect("seed");
        let path = bitcoin::bip32::DerivationPath::from_str("m/0'/0'/1'").expect("path");
        let keyset = cdk::nuts::MintKeySet::generate_from_xpriv(
            &Secp256k1::new(),
            Xpriv::new_master(Network::Bitcoin, &seed).expect("master key"),
            &[1, 2, 4],
            cdk::nuts::CurrencyUnit::Sat,
            path.clone(),
            0,
            None,
            cdk_common::nut02::KeySetVersion::Version00,
        );
        vec![cdk::mint::MintKeySetInfo {
            id: keyset.id,
            unit: cdk::nuts::CurrencyUnit::Sat,
            active: true,
            valid_from: 0,
            derivation_path: path,
            derivation_path_index: Some(1),
            amounts: vec![1, 2, 4],
            input_fee_ppk: 0,
            final_expiry: None,
            issuer_version: None,
        }]
    }

    #[cfg(all(feature = "sqlite", feature = "fakewallet"))]
    #[tokio::test]
    async fn existing_short_seed_survives_initialization_apply_and_restart() {
        let secret_path = crate::test_utils::unique_temp_path("existing_short_seed");
        let seed = "legacy";
        std::fs::write(&secret_path, seed).expect("write original seed");
        let first = document(&format!("file:{}", secret_path.display()), "existing")
            .replace("mnemonic =", "seed =");
        let resolved = ConfigurationService::validate_import(&first)
            .await
            .expect("short seed should validate for import");
        let identity = discover_signing_identity(&resolved.settings).expect("original identity");
        let service = service().await;

        service
            .initialize(
                &first,
                MintInitializationMode::Existing,
                Some(identity.pubkey),
                MintKeysetHistory {
                    keysets: &historical_keysets_for_document(&first),
                    used_keysets: &HashSet::new(),
                },
                Path::new("."),
                BdkWalletPolicy::RequireExisting,
            )
            .await
            .expect("import existing mint with a short seed");
        let startup = service.startup().await.expect("first startup");
        assert_eq!(startup.resolved.settings.info.seed.as_deref(), Some(seed));
        assert_eq!(startup.signing_identity, identity);
        service
            .mark_applied(startup.revision)
            .await
            .expect("mark applied");

        let second = first.replace("name = \"existing\"", "name = \"updated\"");
        service
            .apply(
                &second,
                false,
                Path::new("."),
                BdkWalletPolicy::RequireExisting,
            )
            .await
            .expect("update configuration with the original short seed");
        let restarted = service.startup().await.expect("restart");
        assert_eq!(restarted.resolved.settings.info.seed.as_deref(), Some(seed));
        assert_eq!(restarted.signing_identity, identity);
        assert_eq!(restarted.resolved.document, second);

        std::fs::remove_file(secret_path).expect("remove seed");
    }

    #[cfg(all(feature = "sqlite", feature = "fakewallet"))]
    #[tokio::test]
    async fn initialize_apply_and_validate_only_use_one_record() {
        let secret_path = crate::test_utils::unique_temp_path("atomic_config_secret");
        std::fs::write(&secret_path, TEST_MNEMONIC_ONE).expect("write signing secret");
        let secret_reference = format!("file:{}", secret_path.display());
        let service = service().await;
        let first = document(&secret_reference, "first");
        let second = document(&secret_reference, "second");

        service
            .initialize(
                &first,
                MintInitializationMode::New,
                None,
                MintKeysetHistory {
                    keysets: &[],
                    used_keysets: &HashSet::new(),
                },
                Path::new("."),
                BdkWalletPolicy::RequireExisting,
            )
            .await
            .expect("initialize configuration");
        assert!(matches!(
            service
                .initialize(
                    &first,
                    MintInitializationMode::New,
                    None,
                    MintKeysetHistory {
                        keysets: &[],
                        used_keysets: &HashSet::new()
                    },
                    Path::new("."),
                    BdkWalletPolicy::RequireExisting,
                )
                .await,
            Err(ConfigurationServiceError::Store(
                ConfigStoreError::AlreadyInitialized
            ))
        ));

        let outcome = service
            .apply(
                &second,
                true,
                Path::new("."),
                BdkWalletPolicy::RequireExisting,
            )
            .await
            .expect("validate replacement");
        assert!(!outcome.restart_required);
        assert_eq!(service.document().await.expect("stored document"), first);

        let running_snapshot = service.startup().await.expect("running snapshot");
        assert!(service
            .mark_applied(running_snapshot.revision)
            .await
            .expect("mark first document applied"));
        let outcome = service
            .apply(
                &second,
                false,
                Path::new("."),
                BdkWalletPolicy::RequireExisting,
            )
            .await
            .expect("replace configuration");
        assert!(outcome.restart_required);
        assert_eq!(service.document().await.expect("stored document"), second);
        assert_eq!(running_snapshot.resolved.settings.mint_info.name, "first");
        let next_startup = service.startup().await.expect("startup document");
        assert_eq!(next_startup.resolved.settings.mint_info.name, "second");
        assert_eq!(next_startup.state, DocumentState::Pending);

        let rollback = service.rollback().await.expect("rollback pending document");
        assert!(rollback.restart_required);
        assert_eq!(service.document().await.expect("restored document"), first);
        assert!(service
            .has_pending_configuration()
            .await
            .expect("restored document requires activation"));

        let _ = std::fs::remove_file(secret_path);
    }

    #[cfg(feature = "fakewallet")]
    #[test]
    fn startup_document_ignores_general_operational_environment_overrides() {
        let _env_lock = crate::test_utils::env_lock();
        let secret_path = crate::test_utils::unique_temp_path("startup_config_secret");
        std::fs::write(&secret_path, TEST_MNEMONIC_ONE).expect("write signing secret");
        std::env::set_var(crate::env_vars::ENV_LISTEN_PORT, "6553");
        let document = format!(
            r#"
[info]
listen_port = 8091
mnemonic = "file:{}"

[payment_backend]
backend = "fakewallet"

[fake_wallet]

[database]
engine = "sqlite"
"#,
            secret_path.display()
        );
        let resolved =
            ConfigurationService::validate_document(&document).expect("validate startup document");
        assert_eq!(resolved.settings.info.listen_port, 8091);

        std::env::remove_var(crate::env_vars::ENV_LISTEN_PORT);
        let _ = std::fs::remove_file(secret_path);
    }

    #[test]
    fn configuration_without_payment_backend_is_rejected() {
        let secret_path = crate::test_utils::unique_temp_path("no_payment_backend_secret");
        std::fs::write(&secret_path, TEST_MNEMONIC_ONE).expect("write signing secret");
        let document = format!(
            r#"
[info]
mnemonic = "file:{}"

[payment_backend]
backend = "none"

[database]
engine = "sqlite"
"#,
            secret_path.display()
        );
        let error = ConfigurationService::validate_document(&document)
            .expect_err("configuration without a payment backend should fail");
        assert!(
            matches!(
                &error,
                ConfigurationServiceError::Validation(message)
                    if message.contains("At least one payment backend")
            ),
            "unexpected error: {error}"
        );

        let _ = std::fs::remove_file(secret_path);
    }

    #[cfg(feature = "fakewallet")]
    #[test]
    fn selected_backend_without_its_configuration_section_is_rejected() {
        let secret_path = crate::test_utils::unique_temp_path("missing_backend_section_secret");
        std::fs::write(&secret_path, TEST_MNEMONIC_ONE).expect("write signing secret");
        let document = format!(
            r#"
[info]
mnemonic = "file:{}"

[payment_backend]
backend = "fakewallet"

[database]
engine = "sqlite"
"#,
            secret_path.display()
        );
        let error = ConfigurationService::validate_document(&document)
            .expect_err("selected backend without its config section should fail");
        assert!(
            matches!(
                &error,
                ConfigurationServiceError::Validation(message)
                    if message.contains(
                        "Fake wallet backend selected but [fake_wallet] config section is missing"
                    )
            ),
            "unexpected error: {error}"
        );

        let _ = std::fs::remove_file(secret_path);
    }

    #[cfg(feature = "bdk")]
    #[test]
    fn opaque_environment_and_file_secrets_preserve_whitespace() {
        let _env_lock = crate::test_utils::env_lock();
        const PASSWORD_ENV: &str = "CDK_MINTD_TEST_WHITESPACE_BDK_PASSWORD";
        let mnemonic_path = crate::test_utils::unique_temp_path("whitespace_secret_mnemonic");
        let url_path = crate::test_utils::unique_temp_path("whitespace_secret_postgres_url");
        std::fs::write(&mnemonic_path, TEST_MNEMONIC_ONE).expect("write signing secret");
        std::fs::write(&url_path, "\tpostgresql://user:pass@localhost/cdk\n")
            .expect("write postgres url secret");
        std::env::set_var(PASSWORD_ENV, " password-secret ");
        let document = format!(
            r#"
[info]
mnemonic = "file:{}"

[payment_backend]
backend = "none"

[onchain]
onchain_backend = "bdk"

[bdk]
network = "regtest"
bitcoind_rpc_password = "env:{PASSWORD_ENV}"

[database]
engine = "postgres"

[database.postgres]
url = "file:{}"
"#,
            mnemonic_path.display(),
            url_path.display()
        );

        let resolved = ConfigurationService::validate_document(&document)
            .expect("opaque secrets containing whitespace should validate");
        let bdk = resolved
            .settings
            .bdk
            .expect("bdk configuration should be present");
        assert_eq!(
            bdk.bitcoind_rpc_password.as_deref(),
            Some(" password-secret ")
        );
        let postgres = resolved
            .settings
            .database
            .postgres
            .expect("postgres configuration should be present");
        assert_eq!(postgres.url, "\tpostgresql://user:pass@localhost/cdk\n");

        std::env::remove_var(PASSWORD_ENV);
        let _ = std::fs::remove_file(mnemonic_path);
        let _ = std::fs::remove_file(url_path);
    }

    #[cfg(feature = "fakewallet")]
    #[test]
    fn mnemonic_secret_trims_surrounding_whitespace() {
        let mnemonic_path = crate::test_utils::unique_temp_path("trimmed_config_mnemonic");
        std::fs::write(&mnemonic_path, format!("  {TEST_MNEMONIC_ONE}\n"))
            .expect("write signing secret");

        let resolved = ConfigurationService::validate_document(&document(
            &format!("file:{}", mnemonic_path.display()),
            "trimmed",
        ))
        .expect("mnemonic surrounding whitespace should be normalized");
        assert_eq!(
            resolved.settings.info.mnemonic.as_deref(),
            Some(TEST_MNEMONIC_ONE)
        );

        let _ = std::fs::remove_file(mnemonic_path);
    }

    #[cfg(all(feature = "sqlite", feature = "fakewallet"))]
    #[tokio::test]
    async fn apply_rejects_signer_and_primary_database_changes() {
        let signer_path = crate::test_utils::unique_temp_path("signer_config_secret");
        let postgres_path = crate::test_utils::unique_temp_path("postgres_config_secret");
        std::fs::write(&signer_path, TEST_MNEMONIC_ONE).expect("write signing secret");
        std::fs::write(&postgres_path, "postgresql://localhost/cdk-test")
            .expect("write postgres secret");
        let service = service().await;
        let first = document(&format!("file:{}", signer_path.display()), "first");
        service
            .initialize(
                &first,
                MintInitializationMode::New,
                None,
                MintKeysetHistory {
                    keysets: &[],
                    used_keysets: &HashSet::new(),
                },
                Path::new("."),
                BdkWalletPolicy::RequireExisting,
            )
            .await
            .expect("initialize configuration");

        std::fs::write(&signer_path, TEST_MNEMONIC_TWO).expect("replace signing secret");
        assert!(matches!(
            service
                .apply(
                    &first,
                    false,
                    Path::new("."),
                    BdkWalletPolicy::RequireExisting,
                )
                .await,
            Err(ConfigurationServiceError::SigningIdentityChange)
        ));

        std::fs::write(&signer_path, TEST_MNEMONIC_ONE).expect("restore signing secret");
        let postgres = format!(
            r#"
[info]
mnemonic = "file:{}"

[payment_backend]
backend = "fakewallet"

[fake_wallet]

[database]
engine = "postgres"

[database.postgres]
url = "file:{}"
"#,
            signer_path.display(),
            postgres_path.display()
        );
        assert!(matches!(
            service
                .apply(
                    &postgres,
                    false,
                    Path::new("."),
                    BdkWalletPolicy::RequireExisting,
                )
                .await,
            Err(ConfigurationServiceError::PrimaryDatabaseChange)
        ));

        let _ = std::fs::remove_file(signer_path);
        let _ = std::fs::remove_file(postgres_path);
    }

    #[cfg(feature = "fakewallet")]
    #[test]
    fn seed_secret_and_inactive_sections_are_resolved_and_pruned() {
        let _env_lock = crate::test_utils::env_lock();
        const SEED_ENV: &str = "CDK_MINTD_TEST_CONFIG_SEED_SECRET";
        let seed = "a".repeat(32);
        std::env::set_var(SEED_ENV, &seed);

        let document = format!(
            r#"
[info]
seed = "env:{SEED_ENV}"

[mint_info]
name = "pruned"

[payment_backend]
backend = "fakewallet"

[fake_wallet]

[database]
engine = "sqlite"

[database.postgres]
url = "env:SHOULD_BE_PRUNED"

[auth]
auth_enabled = false
openid_discovery = "https://example.com/.well-known/openid-configuration"
openid_client_id = "client"

[auth_database]
[auth_database.postgres]
url = "env:SHOULD_BE_PRUNED"

[signatory]
enabled = false
address = "127.0.0.1"
port = 15060
allow_insecure = true
"#
        );

        let resolved = ConfigurationService::validate_document(&document)
            .expect("validate seed-backed document");
        assert_eq!(resolved.settings.info.seed.as_deref(), Some(seed.as_str()));
        assert!(resolved.settings.database.postgres.is_none());
        assert!(resolved.settings.auth.is_none());
        assert!(resolved.settings.auth_database.is_none());
        assert!(resolved.settings.signatory.is_none());
        assert!(format!("{resolved:?}").contains("redacted"));

        let identity = discover_signing_identity(&resolved.settings).expect("seed identity");
        assert!(!identity.fingerprint.is_empty());

        std::env::remove_var(SEED_ENV);
    }

    #[cfg(feature = "fakewallet")]
    #[test]
    fn file_secret_errors_empty_env_name_and_missing_file_are_reported() {
        let missing = crate::test_utils::unique_temp_path("missing_config_secret");
        assert!(matches!(
            ConfigurationService::validate_document(&document("env:", "empty-name")),
            Err(ConfigurationServiceError::EmptySecret {
                field: "info.mnemonic"
            })
        ));
        assert!(matches!(
            ConfigurationService::validate_document(&document(
                &format!("file:{}", missing.display()),
                "missing-file"
            )),
            Err(ConfigurationServiceError::FileSecret {
                field: "info.mnemonic",
                ..
            })
        ));
    }

    #[cfg(feature = "fakewallet")]
    #[tokio::test]
    async fn authored_mint_pubkey_is_independent_of_signer() {
        let secret_one = crate::test_utils::unique_temp_path("pubkey_config_secret_one");
        let secret_two = crate::test_utils::unique_temp_path("pubkey_config_secret_two");
        std::fs::write(&secret_one, TEST_MNEMONIC_ONE).expect("write signing secret");
        std::fs::write(&secret_two, TEST_MNEMONIC_TWO).expect("write other signing secret");

        let identity = discover_signing_identity(
            &ConfigurationService::validate_document(&document(
                &format!("file:{}", secret_one.display()),
                "identity",
            ))
            .expect("resolve identity document")
            .settings,
        )
        .expect("discover identity");
        let other = discover_signing_identity(
            &ConfigurationService::validate_document(&document(
                &format!("file:{}", secret_two.display()),
                "other",
            ))
            .expect("resolve other document")
            .settings,
        )
        .expect("discover other");

        let mismatch = format!(
            r#"
[info]
mnemonic = "file:{}"

[mint_info]
name = "mismatch"
pubkey = "{}"

[payment_backend]
backend = "fakewallet"

[fake_wallet]

[database]
engine = "sqlite"
"#,
            secret_one.display(),
            other.pubkey
        );
        let resolved = ConfigurationService::validate_import(&mismatch)
            .await
            .expect("metadata pubkey need not match the signer");
        assert_eq!(resolved.settings.mint_info.pubkey, Some(other.pubkey));

        let matching = format!(
            r#"
[info]
mnemonic = "file:{}"

[mint_info]
name = "match"
pubkey = "{}"

[payment_backend]
backend = "fakewallet"

[fake_wallet]

[database]
engine = "sqlite"
"#,
            secret_one.display(),
            identity.pubkey
        );
        ConfigurationService::validate_import(&matching)
            .await
            .expect("matching pubkey");
        let _ = std::fs::remove_file(secret_one);
        let _ = std::fs::remove_file(secret_two);
    }

    #[cfg(feature = "fakewallet")]
    #[tokio::test]
    async fn nutshell_bip32_keyset_verifies_with_raw_seed() {
        use bitcoin::bip32::DerivationPath;
        use cdk::nuts::{CurrencyUnit, Id};

        // Independent BIP32 vector following Nutshell's derive_keys: UTF-8 seed,
        // the stored path, then a hardened child for each denomination index.
        // SHA256 of the concatenated compressed public keys gives this ID.
        // https://github.com/cashubtc/nutshell/blob/main/cashu/core/crypto/keys.py
        let seed = "TEST_PRIVATE_KEY";
        let id = Id::from_str("0084c4112b198282").expect("Nutshell keyset ID");
        let info = cdk::mint::MintKeySetInfo {
            id,
            unit: CurrencyUnit::Sat,
            active: false,
            valid_from: 0,
            derivation_path: DerivationPath::from_str("m/0'/0'/0'").expect("Nutshell path"),
            derivation_path_index: None,
            amounts: vec![1, 2, 4],
            input_fee_ppk: 0,
            final_expiry: None,
            issuer_version: None,
        };
        let secret = crate::test_utils::unique_temp_path("nutshell_seed");
        std::fs::write(&secret, seed).expect("raw Nutshell seed");
        let document = document(&format!("file:{}", secret.display()), "nutshell")
            .replace("mnemonic =", "seed =");
        let resolved = ConfigurationService::validate_import(&document)
            .await
            .expect("validate short raw seed");
        let resolved_seed = local_seed(&resolved.settings).expect("resolve raw seed");
        assert_eq!(resolved_seed, seed.as_bytes());
        verify_local_keysets(
            &resolved_seed,
            std::slice::from_ref(&info),
            &HashSet::from([id]),
        )
        .expect("Nutshell BIP32 keys match");
        assert!(matches!(
            verify_local_keysets(b"WRONG_PRIVATE_KEY", &[info], &HashSet::from([id])),
            Err(ConfigurationServiceError::HistoricalKeysetMismatch { .. })
        ));
        std::fs::remove_file(secret).expect("remove seed fixture");
    }

    #[test]
    fn historical_nutshell_zero_expiry_keyset_verifies_original_seed() {
        use bitcoin::bip32::DerivationPath;
        use cdk::nuts::{CurrencyUnit, Id};

        // Captured from a real Nutshell 0.20.3 mint after keyset rotation and
        // migration through PR #2016, which normalizes zero expiry to None.
        let seed = b"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
        let id = Id::from_str("01c03c972f7daff964f08fe4efc7bf511013e6251f4bafb09f13b7b4eb0f507e77")
            .expect("historical Nutshell ID");
        let mut info = cdk::mint::MintKeySetInfo {
            id,
            unit: CurrencyUnit::Sat,
            active: false,
            valid_from: 0,
            derivation_path: DerivationPath::from_str("m/0'/0'/1'").expect("Nutshell path"),
            derivation_path_index: None,
            amounts: (0..64).map(|i| 1_u64 << i).collect(),
            input_fee_ppk: 0,
            final_expiry: None,
            issuer_version: Some(
                cdk_common::common::IssuerVersion::from_str("nutshell/0.20.3")
                    .expect("Nutshell version"),
            ),
        };
        let used = HashSet::from([id]);
        let derived = cdk::nuts::MintKeySet::generate_from_xpriv(
            &Secp256k1::new(),
            Xpriv::new_master(Network::Bitcoin, seed).expect("master key"),
            &info.amounts,
            info.unit.clone(),
            info.derivation_path.clone(),
            info.input_fee_ppk,
            info.final_expiry,
            info.id.get_version(),
        );
        for expiry in [None, Some(0)] {
            info.final_expiry = expiry;
            verify_local_keysets(seed, std::slice::from_ref(&info), &used)
                .expect("original Nutshell seed matches legacy ID");
            let remote = cdk_signatory::signatory::SignatoryKeysets {
                pubkey: root_pubkey(seed).expect("public key"),
                keysets: vec![cdk_signatory::signatory::SignatoryKeySet::from(&(
                    info.clone(),
                    derived.clone(),
                ))],
            };
            verify_remote_keysets(&remote, std::slice::from_ref(&info), &HashSet::new(), None)
                .expect("remote Nutshell keys match legacy ID from metadata");
            verify_remote_keysets(&remote, &[], &used, None)
                .expect("remote Nutshell keys match legacy ID from transaction history");
            let mut invalid = remote.clone();
            invalid.keysets[0].final_expiry = Some(1);
            assert!(matches!(
                verify_remote_keysets(&invalid, &[], &used, Some(remote.pubkey)),
                Err(ConfigurationServiceError::HistoricalKeysetMismatch { keyset_id })
                    if keyset_id == id
            ));
            assert!(matches!(
                verify_local_keysets(&[14; 32], std::slice::from_ref(&info), &used),
                Err(ConfigurationServiceError::HistoricalKeysetMismatch { keyset_id })
                    if keyset_id == id
            ));
        }
        info.final_expiry = Some(1);
        assert!(matches!(
            verify_local_keysets(seed, &[info], &used),
            Err(ConfigurationServiceError::HistoricalKeysetMismatch { keyset_id })
                if keyset_id == id
        ));
    }

    #[test]
    fn historical_keysets_verify_original_seed_and_inactive_custom_paths() {
        use bitcoin::bip32::DerivationPath;
        use cdk::nuts::{CurrencyUnit, MintKeySet};
        use cdk_common::nut02::KeySetVersion;

        let seed = [13; 32];
        let xpriv = Xpriv::new_master(Network::Bitcoin, &seed).expect("master key");
        let mut infos = Vec::new();
        let mut remote_keys = Vec::new();
        for (version, path, fee, expiry) in [
            (KeySetVersion::Version00, "m/0'/0'/1'", 0, None),
            (KeySetVersion::Version01, "m/7'/3'/9'", 100, Some(1)),
        ] {
            let derivation_path = DerivationPath::from_str(path).expect("custom path");
            let keyset = MintKeySet::generate_from_xpriv(
                &Secp256k1::new(),
                xpriv,
                &[1, 2, 4],
                CurrencyUnit::Sat,
                derivation_path.clone(),
                fee,
                expiry,
                version,
            );
            infos.push(cdk::mint::MintKeySetInfo {
                id: keyset.id,
                unit: CurrencyUnit::Sat,
                active: false,
                valid_from: 0,
                derivation_path,
                derivation_path_index: None,
                amounts: vec![1, 2, 4],
                input_fee_ppk: fee,
                final_expiry: expiry,
                issuer_version: None,
            });
            remote_keys.push(cdk_signatory::signatory::SignatoryKeySet::from(&(
                infos.last().expect("keyset info").clone(),
                keyset,
            )));
        }
        let used = infos.iter().map(|info| info.id).collect();
        verify_local_keysets(&seed, &infos, &used).expect("all original keys match");
        assert!(matches!(
            verify_local_keysets(&[14; 32], &infos, &used),
            Err(ConfigurationServiceError::HistoricalKeysetMismatch { .. })
        ));
        let error = verify_local_keysets(&seed, &infos[..1], &used)
            .expect_err("used keyset metadata is missing");
        assert!(matches!(
            error,
            ConfigurationServiceError::UsedKeysetMissingInfo { keyset_id }
                if keyset_id == infos[1].id
        ));
        let message = error.to_string();
        assert!(message.contains("missing metadata"));
        assert!(message.contains(&infos[1].id.to_string()));
        assert!(!message.contains("preserve the original signing source"));
        let mut changed = infos.clone();
        changed[1].derivation_path = DerivationPath::default();
        assert!(matches!(verify_local_keysets(&seed, &changed, &used),
            Err(ConfigurationServiceError::HistoricalKeysetMismatch { keyset_id }) if keyset_id == infos[1].id));

        let verified_remote = cdk_signatory::signatory::SignatoryKeysets {
            pubkey: root_pubkey(&seed).expect("public key"),
            keysets: remote_keys,
        };
        verify_remote_keysets(&verified_remote, &infos, &used, None)
            .expect("historical keys prove remote identity despite legacy metadata");
        verify_remote_keysets(&verified_remote, &[], &used, None)
            .expect("issued and redeemed IDs prove remote identity");
        for (index, info) in infos.iter().enumerate() {
            let mut wrong_keys = verified_remote.clone();
            wrong_keys.keysets[index].keys = verified_remote.keysets[1 - index].keys.clone();
            let mut missing = verified_remote.clone();
            missing.keysets.remove(index);
            let mut invalid_snapshots = vec![wrong_keys, missing];
            if info.id.get_version() == KeySetVersion::Version01 {
                let mut wrong_unit = verified_remote.clone();
                wrong_unit.keysets[index].unit = CurrencyUnit::Msat;
                let mut wrong_fee = verified_remote.clone();
                wrong_fee.keysets[index].input_fee_ppk += 1;
                let mut wrong_expiry = verified_remote.clone();
                wrong_expiry.keysets[index].final_expiry = None;
                invalid_snapshots.extend([wrong_unit, wrong_fee, wrong_expiry]);
            }
            for remote in invalid_snapshots {
                let pubkey = remote.pubkey;
                let signing = SigningIdentityResolution {
                    identity: signing_identity_from_pubkey(pubkey),
                    remote_signatory: None,
                    remote_keysets: Some(remote),
                };
                // Check each source of historical IDs independently, including
                // when the database already has the remote signer's pubkey.
                for (history, used) in [
                    (std::slice::from_ref(info), HashSet::new()),
                    (&[][..], HashSet::from([info.id])),
                ] {
                    assert!(matches!(
                        verify_existing_signer(
                            &Settings::default(),
                            &signing,
                            history,
                            &used,
                            Some(pubkey),
                        ),
                        Err(ConfigurationServiceError::HistoricalKeysetMismatch { keyset_id })
                            if keyset_id == info.id
                    ));
                }
            }
        }
        let remote = cdk_signatory::signatory::SignatoryKeysets {
            pubkey: root_pubkey(&seed).expect("public key"),
            keysets: vec![],
        };
        assert!(matches!(
            verify_remote_keysets(&remote, &[], &used, Some(remote.pubkey)),
            Err(ConfigurationServiceError::HistoricalKeysetMismatch { .. })
        ));
        assert!(matches!(
            verify_remote_keysets(&remote, &[], &HashSet::new(), None),
            Err(ConfigurationServiceError::RemoteSignerHistoryMissing)
        ));
        verify_remote_keysets(&remote, &[], &HashSet::new(), Some(remote.pubkey))
            .expect("unchanged remote identity without transaction history");
    }

    #[test]
    fn missing_used_keysets_are_reported_in_id_order() {
        let ids = [
            "0000000000000001",
            "0000000000000002",
            "0000000000000003",
            "0000000000000004",
        ]
        .map(|id| cdk::nuts::Id::from_str(id).expect("keyset ID"));
        let seed = [13; 32];
        let remote = cdk_signatory::signatory::SignatoryKeysets {
            pubkey: root_pubkey(&seed).expect("public key"),
            keysets: vec![],
        };
        let mut reversed = ids;
        reversed.reverse();
        for capacity in [0, 16, 64] {
            for insertion_order in [ids, reversed] {
                let mut used = HashSet::with_capacity(capacity);
                used.extend(insertion_order);
                assert!(matches!(
                    verify_local_keysets(&seed, &[], &used),
                    Err(ConfigurationServiceError::UsedKeysetMissingInfo { keyset_id })
                        if keyset_id == ids[0]
                ));
                assert!(matches!(
                    verify_remote_keysets(&remote, &[], &used, Some(remote.pubkey)),
                    Err(ConfigurationServiceError::HistoricalKeysetMismatch { keyset_id })
                        if keyset_id == ids[0]
                ));
            }
        }
    }

    #[test]
    fn existing_remote_signer_uses_resolved_keyset_snapshot() {
        let pubkey = root_pubkey(&[13; 32]).expect("remote identity");
        let settings = Settings {
            signatory: Some(crate::config::Signatory {
                enabled: true,
                allow_insecure: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        // No local signing source or connected RPC client is needed to verify
        // the snapshot already fetched when resolving the remote identity.
        let signing = SigningIdentityResolution {
            identity: signing_identity_from_pubkey(pubkey),
            remote_signatory: None,
            remote_keysets: Some(cdk_signatory::signatory::SignatoryKeysets {
                pubkey,
                keysets: vec![],
            }),
        };
        verify_existing_signer(&settings, &signing, &[], &HashSet::new(), Some(pubkey))
            .expect("resolved remote snapshot proves unchanged identity without history");
        let missing_id = cdk::nuts::Id::from_str("009a1f293253e41e").expect("historical ID");
        assert!(matches!(
            verify_existing_signer(
                &settings,
                &signing,
                &[],
                &HashSet::from([missing_id]),
                Some(pubkey),
            ),
            Err(ConfigurationServiceError::HistoricalKeysetMismatch { keyset_id })
                if keyset_id == missing_id
        ));
    }

    #[test]
    fn remote_signatory_requires_async_discovery() {
        let settings = Settings {
            signatory: Some(crate::config::Signatory {
                enabled: true,
                address: "127.0.0.1".to_owned(),
                port: 15060,
                tls_dir: None,
                allow_insecure: true,
            }),
            ..Default::default()
        };
        assert!(matches!(
            discover_signing_identity(&settings),
            Err(ConfigurationServiceError::SigningIdentity(message))
                if message.contains("asynchronous")
        ));
    }

    #[test]
    fn same_primary_database_compares_engine_and_postgres_fields() {
        let sqlite = Database::default();
        let other_sqlite = Database {
            engine: DatabaseEngine::Sqlite,
            postgres: Some(crate::config::PostgresConfig {
                url: "postgresql://ignored".to_owned(),
                ..Default::default()
            }),
        };
        assert!(same_primary_database(&sqlite, &other_sqlite));

        let left = Database {
            engine: DatabaseEngine::Postgres,
            postgres: Some(crate::config::PostgresConfig {
                url: "postgresql://a".to_owned(),
                tls_mode: Some("disable".to_owned()),
                max_connections: Some(5),
                connection_timeout_seconds: Some(3),
            }),
        };
        let right = Database {
            engine: DatabaseEngine::Postgres,
            postgres: Some(crate::config::PostgresConfig {
                url: "postgresql://a".to_owned(),
                tls_mode: Some("disable".to_owned()),
                max_connections: Some(5),
                connection_timeout_seconds: Some(3),
            }),
        };
        assert!(same_primary_database(&left, &right));
        let mut different = right.clone();
        different.postgres.as_mut().expect("postgres").url = "postgresql://b".to_owned();
        assert!(!same_primary_database(&left, &different));
        assert!(!same_primary_database(
            &left,
            &Database {
                engine: DatabaseEngine::Postgres,
                postgres: None,
            }
        ));
        assert!(!same_primary_database(&sqlite, &left));
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn same_primary_database_compares_effective_tls_policies() {
        for (url_mode, stored_mode, bootstrap_mode, expected) in [
            ("", Some("disable"), None, true),
            ("?sslmode=require", Some("require"), None, true),
            ("?sslmode=require", Some("disable"), None, false),
            ("", Some("REQUIRE"), Some("require"), true),
            ("", Some("require"), Some("verify-ca"), false),
            ("", Some("verify-ca"), Some("verify-full"), false),
            ("", Some("invalid"), Some("invalid"), false),
            ("?sslmode=invalid", Some("disable"), Some("disable"), false),
        ] {
            let database = |mode: Option<&str>| Database {
                engine: DatabaseEngine::Postgres,
                postgres: Some(crate::config::PostgresConfig {
                    url: format!("postgresql://localhost/cdk{url_mode}"),
                    tls_mode: mode.map(str::to_owned),
                    ..Default::default()
                }),
            };
            assert_eq!(
                same_primary_database(&database(stored_mode), &database(bootstrap_mode)),
                expected,
                "URL {url_mode}, stored {stored_mode:?}, bootstrap {bootstrap_mode:?}"
            );
        }
    }

    #[cfg(all(feature = "postgres", feature = "sqlite", feature = "fakewallet"))]
    #[tokio::test]
    async fn startup_accepts_stored_explicit_disable_with_unset_bootstrap_tls() {
        let mnemonic_path = crate::test_utils::unique_temp_path("tls_upgrade_mnemonic");
        let url_path = crate::test_utils::unique_temp_path("tls_upgrade_url");
        std::fs::write(&mnemonic_path, TEST_MNEMONIC_ONE).expect("write mnemonic");
        std::fs::write(&url_path, "postgresql://localhost/cdk").expect("write URL");
        let document = format!(
            r#"
[info]
mnemonic = "file:{}"
[payment_backend]
backend = "fakewallet"
[fake_wallet]
[database]
engine = "postgres"
[database.postgres]
url = "file:{}"
tls_mode = "disable"
"#,
            mnemonic_path.display(),
            url_path.display()
        );
        let resolved = ConfigurationService::validate_document(&document).expect("legacy document");
        let identity = discover_signing_identity(&resolved.settings).expect("identity");
        let mut bootstrap = resolved.settings.database;
        bootstrap.postgres.as_mut().expect("postgres").tls_mode = None;
        let database = Arc::new(memory::empty().await.expect("in-memory config store"));
        let repository = ConfigRepository::new(database);
        repository
            .initialize(ConfigEnvelope::new(document, identity.fingerprint))
            .await
            .expect("store legacy configuration");
        let service = ConfigurationService::new(repository, bootstrap);
        service.startup().await.expect("compatible startup");
        std::fs::remove_file(mnemonic_path).expect("remove mnemonic");
        std::fs::remove_file(url_path).expect("remove URL");
    }

    #[test]
    fn initialization_state_allows_remote_keysets_to_remain_external() {
        let pubkey = cdk::nuts::PublicKey::from_hex(
            "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619",
        )
        .expect("static pubkey");

        require_initialization_state(MintInitializationMode::Existing, Some(pubkey), false, true)
            .expect("remote signatory keysets remain in the signatory database");
        assert!(matches!(
            require_initialization_state(
                MintInitializationMode::Existing,
                Some(pubkey),
                false,
                false,
            ),
            Err(ConfigurationServiceError::ExistingMintMissingKeysets)
        ));
        assert!(matches!(
            require_initialization_state(MintInitializationMode::Existing, None, false, true),
            Err(ConfigurationServiceError::ExistingMintMissingIdentity)
        ));
        assert!(matches!(
            require_initialization_state(MintInitializationMode::New, Some(pubkey), false, false,),
            Err(ConfigurationServiceError::NewMintHasExistingState)
        ));
    }

    #[cfg(all(feature = "sqlite", feature = "fakewallet"))]
    #[tokio::test]
    async fn initialize_accepts_legacy_metadata_and_mark_applied_tracks_document() {
        let secret_path = crate::test_utils::unique_temp_path("init_pubkey_config_secret");
        std::fs::write(&secret_path, TEST_MNEMONIC_ONE).expect("write signing secret");
        let service = service().await;
        let first = document(&format!("file:{}", secret_path.display()), "first");
        let identity = discover_signing_identity(
            &ConfigurationService::validate_document(&first)
                .expect("resolve")
                .settings,
        )
        .expect("identity");

        std::fs::write(&secret_path, TEST_MNEMONIC_TWO).expect("swap mnemonic");
        let other = discover_signing_identity(
            &ConfigurationService::validate_document(&document(
                &format!("file:{}", secret_path.display()),
                "other",
            ))
            .expect("resolve other")
            .settings,
        )
        .expect("other identity");
        std::fs::write(&secret_path, TEST_MNEMONIC_ONE).expect("restore mnemonic");

        service
            .initialize(
                &first,
                MintInitializationMode::Existing,
                Some(other.pubkey),
                MintKeysetHistory {
                    keysets: &historical_keysets_for_document(&first),
                    used_keysets: &HashSet::new(),
                },
                Path::new("."),
                BdkWalletPolicy::RequireExisting,
            )
            .await
            .expect("initialize with verified keys despite legacy mint pubkey");
        assert!(service
            .has_pending_configuration()
            .await
            .expect("initialized document is pending"));
        let initial_revision = service.startup().await.expect("initial startup").revision;
        assert!(service
            .mark_applied(initial_revision)
            .await
            .expect("mark applied"));
        assert!(!service
            .has_pending_configuration()
            .await
            .expect("applied document is active"));
        let startup = service.startup().await.expect("startup");
        assert_eq!(startup.state, DocumentState::Applied);
        assert_eq!(startup.signing_identity.pubkey, identity.pubkey);
        assert!(startup.remote_signatory.is_none());

        let second = document(&format!("file:{}", secret_path.display()), "second");
        service
            .apply(
                &second,
                false,
                Path::new("."),
                BdkWalletPolicy::RequireExisting,
            )
            .await
            .expect("replace document");
        assert!(service
            .has_pending_configuration()
            .await
            .expect("replacement requires restart"));
        assert!(!service
            .mark_applied(initial_revision)
            .await
            .expect("stale document remains unapplied"));

        let _ = std::fs::remove_file(secret_path);
    }
}
