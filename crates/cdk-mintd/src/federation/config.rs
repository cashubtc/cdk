//! Federation configuration types for `cdk-mintd`.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[cfg(feature = "federation-bark")]
use crate::config::default_true;
use crate::config::{default_bdk_esplora_max_retries, default_bdk_request_timeout_secs};

/// Federation startup configuration.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Federation {
    /// Enable federation member mode for this mint.
    #[serde(default)]
    pub enabled: bool,
    /// Permit development-only federation safety policies for local smoke/regtest setups.
    ///
    /// This includes `development_single_observation` payment finality and
    /// threshold profiles below the production BFT safety bounds.
    #[serde(default)]
    pub allow_development_payment_observation_policy: bool,
    /// Protected local multi-operator setup config used for certified DKG handoff.
    pub setup_config_path: Option<PathBuf>,
    /// Path to the shared public federation config JSON file.
    pub public_config_path: Option<PathBuf>,
    /// Path to this member's private federation config JSON file.
    pub private_config_path: Option<PathBuf>,
    /// Checkpoint-bound backup manifest required when starting a restored database.
    ///
    /// Leave unset for ordinary startup and empty-database genesis bootstrap.
    pub restore_manifest_path: Option<PathBuf>,
    /// Private REST peer synchronization and retry policy.
    #[serde(default)]
    pub peer_sync: FederationPeerSync,
    /// Optional dealer-free DKG ceremony to start or resume in setup mode.
    #[serde(default)]
    pub dkg: FederationDkg,
    /// Member-local watch-only BDK storage and chain source.
    #[serde(default)]
    pub onchain_wallet: FederationOnchainWallet,
    /// Member-local Bark runtime configuration.
    #[cfg(feature = "federation-bark")]
    #[serde(default)]
    pub bark: FederationBarkWallet,
}

/// Member-local Bark networking, storage, and secret configuration.
///
/// The Bitcoin network and the Ark server come from the accepted Bark
/// application in the federation config.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg(feature = "federation-bark")]
#[serde(deny_unknown_fields)]
pub struct FederationBarkWallet {
    /// Explicitly enable the federated Bark runtime.
    #[serde(default)]
    pub enabled: bool,
    /// Ark gRPC endpoint.
    pub server_address: Option<String>,
    /// Optional Ark access token.
    pub server_access_token: Option<String>,
    /// Optional Esplora endpoint; exclusive with bitcoind.
    pub esplora_url: Option<String>,
    /// Optional Bitcoin Core RPC endpoint; exclusive with Esplora.
    pub bitcoind_address: Option<String>,
    /// Optional Bitcoin Core cookie file.
    pub bitcoind_cookiefile: Option<PathBuf>,
    /// Optional Bitcoin Core RPC username.
    pub bitcoind_user: Option<String>,
    /// Optional Bitcoin Core RPC password.
    pub bitcoind_password: Option<String>,
    /// Optional Bark data directory; defaults below the mint work directory.
    pub data_directory: Option<PathBuf>,
    /// Optional protected-secret database; defaults below the Bark data directory.
    pub receive_secret_database_path: Option<PathBuf>,
    /// Durable FROST protocol storage root required by custody workers.
    ///
    /// Startup only checks that this directory exists. The FROST nonce stores
    /// are not kept here: they live in `<work-dir>/federation-wallet/frost-nonces/`
    /// when the on-chain wallet is configured, otherwise in
    /// `<data_directory>/frost-signing/frost-nonces/`. Those must never be
    /// restored from a backup; see `docs/federation/operations.md`.
    pub frost_protocol_storage_root: Option<PathBuf>,
    /// Hex-encoded 64-byte operational seed, never used for VTXO custody.
    pub operational_seed_hex: Option<String>,
    /// Hex-encoded 32-byte protected receive-secret encryption key.
    pub receive_secret_key_hex: Option<String>,
    /// Permit initialization of a fresh Bark projection database.
    #[serde(default)]
    pub create_if_missing: bool,
    /// Automatically propose and execute refresh rounds at the accepted margin.
    #[serde(default = "default_true")]
    pub automatic_refresh: bool,
    /// Automatically escalate overdue refreshes into the federated BDK wallet.
    #[serde(default)]
    pub automatic_emergency_exit: bool,
}

#[cfg(feature = "federation-bark")]
impl Default for FederationBarkWallet {
    fn default() -> Self {
        Self {
            enabled: false,
            server_address: None,
            server_access_token: None,
            esplora_url: None,
            bitcoind_address: None,
            bitcoind_cookiefile: None,
            bitcoind_user: None,
            bitcoind_password: None,
            data_directory: None,
            receive_secret_database_path: None,
            frost_protocol_storage_root: None,
            operational_seed_hex: None,
            receive_secret_key_hex: None,
            create_if_missing: false,
            automatic_refresh: true,
            automatic_emergency_exit: false,
        }
    }
}

#[cfg(feature = "federation-bark")]
impl fmt::Debug for FederationBarkWallet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FederationBarkWallet")
            .field("enabled", &self.enabled)
            .field("server_address", &"<redacted>")
            .field("server_access_token", &"<redacted>")
            .field("esplora_url", &"<redacted>")
            .field("bitcoind_address", &"<redacted>")
            .field("bitcoind_cookiefile", &"<redacted>")
            .field("bitcoind_user", &"<redacted>")
            .field("bitcoind_password", &"<redacted>")
            .field("data_directory", &"<redacted>")
            .field("receive_secret_database_path", &"<redacted>")
            .field("frost_protocol_storage_root", &"<redacted>")
            .field("operational_seed_hex", &"<redacted>")
            .field("receive_secret_key_hex", &"<redacted>")
            .field("create_if_missing", &self.create_if_missing)
            .field("automatic_refresh", &self.automatic_refresh)
            .field("automatic_emergency_exit", &self.automatic_emergency_exit)
            .finish()
    }
}

/// Local chain access for the federated watch-only BDK wallet.
///
/// The Bitcoin network, confirmation depth and transaction policy come from
/// the active CDK on-chain application in the federation config.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FederationOnchainWallet {
    /// Enable the local watch-only wallet when public config activates it.
    #[serde(default)]
    pub enabled: bool,
    /// `bitcoinrpc` or `esplora`.
    #[serde(default = "default_federation_onchain_source_type")]
    pub chain_source_type: String,
    /// `independent` for a member-operated source or `shared` for common infrastructure.
    #[serde(default = "default_federation_onchain_source_scope")]
    pub chain_source_scope: String,
    /// Optional stable opaque source label; endpoints and credentials are forbidden.
    pub chain_source_id: Option<String>,
    /// Esplora endpoint, required for the Esplora source.
    pub esplora_url: Option<String>,
    /// Maximum parallel Esplora requests.
    #[serde(default = "default_federation_onchain_esplora_parallel_requests")]
    pub esplora_parallel_requests: usize,
    /// Per-request chain backend timeout in seconds.
    #[serde(default = "default_bdk_request_timeout_secs")]
    pub request_timeout_secs: u64,
    /// Maximum Esplora retries for retryable HTTP responses.
    #[serde(default = "default_bdk_esplora_max_retries")]
    pub esplora_max_retries: usize,
    /// Bitcoin Core RPC host.
    pub bitcoind_rpc_host: Option<String>,
    /// Bitcoin Core RPC port.
    pub bitcoind_rpc_port: Option<u16>,
    /// Bitcoin Core RPC username.
    pub bitcoind_rpc_user: Option<String>,
    /// Bitcoin Core RPC password.
    pub bitcoind_rpc_password: Option<String>,
    /// Seconds between local watch-only synchronization attempts.
    #[serde(default = "default_federation_onchain_sync_interval_secs")]
    pub sync_interval_secs: u64,
}

impl fmt::Debug for FederationOnchainWallet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FederationOnchainWallet")
            .field("enabled", &self.enabled)
            .field("chain_source_type", &self.chain_source_type)
            .field("chain_source_scope", &self.chain_source_scope)
            .field("chain_source_id", &self.chain_source_id)
            .field("endpoint", &"<redacted>")
            .field("credentials", &"<redacted>")
            .field("esplora_parallel_requests", &self.esplora_parallel_requests)
            .field("request_timeout_secs", &self.request_timeout_secs)
            .field("esplora_max_retries", &self.esplora_max_retries)
            .field("sync_interval_secs", &self.sync_interval_secs)
            .finish()
    }
}

impl Default for FederationOnchainWallet {
    fn default() -> Self {
        Self {
            enabled: false,
            chain_source_type: default_federation_onchain_source_type(),
            chain_source_scope: default_federation_onchain_source_scope(),
            chain_source_id: None,
            esplora_url: None,
            esplora_parallel_requests: default_federation_onchain_esplora_parallel_requests(),
            request_timeout_secs: default_bdk_request_timeout_secs(),
            esplora_max_retries: default_bdk_esplora_max_retries(),
            bitcoind_rpc_host: None,
            bitcoind_rpc_port: None,
            bitcoind_rpc_user: None,
            bitcoind_rpc_password: None,
            sync_interval_secs: default_federation_onchain_sync_interval_secs(),
        }
    }
}

fn default_federation_onchain_sync_interval_secs() -> u64 {
    5
}

fn default_federation_onchain_esplora_parallel_requests() -> usize {
    4
}

fn default_federation_onchain_source_type() -> String {
    "bitcoinrpc".to_string()
}

fn default_federation_onchain_source_scope() -> String {
    "independent".to_string()
}

/// Dealer-free DKG auto-start settings for one federation member.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FederationDkg {
    /// Start or resume the ceremony authorized by `federation.setup_config_path`.
    #[serde(default)]
    pub enabled: bool,
    /// Maximum durable plan-and-deliver ticks per process invocation.
    #[serde(default = "default_federation_dkg_max_ticks")]
    pub max_ticks: usize,
    /// Delay between incomplete ticks in milliseconds.
    #[serde(default = "default_federation_dkg_retry_delay_ms")]
    pub retry_delay_ms: u64,
    /// Overall time budget for one DKG ceremony driver run in seconds.
    #[serde(default = "default_federation_dkg_ceremony_timeout_secs")]
    pub ceremony_timeout_secs: u64,
    /// Number of authenticated DKG requests one member may burst per receiver.
    #[serde(default = "default_federation_dkg_member_request_burst")]
    pub member_request_burst: usize,
    /// Milliseconds required to restore one authenticated member request token.
    #[serde(default = "default_federation_dkg_member_request_refill_ms")]
    pub member_request_refill_ms: u64,
}

impl Default for FederationDkg {
    fn default() -> Self {
        Self {
            enabled: false,
            max_ticks: default_federation_dkg_max_ticks(),
            retry_delay_ms: default_federation_dkg_retry_delay_ms(),
            ceremony_timeout_secs: default_federation_dkg_ceremony_timeout_secs(),
            member_request_burst: default_federation_dkg_member_request_burst(),
            member_request_refill_ms: default_federation_dkg_member_request_refill_ms(),
        }
    }
}

fn default_federation_dkg_max_ticks() -> usize {
    300
}

fn default_federation_dkg_retry_delay_ms() -> u64 {
    1_000
}

fn default_federation_dkg_ceremony_timeout_secs() -> u64 {
    600
}

fn default_federation_dkg_member_request_burst() -> usize {
    16
}

fn default_federation_dkg_member_request_refill_ms() -> u64 {
    250
}

/// Private federation peer synchronization settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FederationPeerSync {
    /// Interval between background private REST peer sync rounds.
    #[serde(default = "default_federation_peer_sync_interval_secs")]
    pub peer_sync_interval_secs: u64,
    /// Timeout for private peer status, catch-up, DKG, and evidence requests.
    #[serde(default = "default_federation_peer_request_timeout_secs")]
    pub peer_request_timeout_secs: u64,
    /// Timeout for forwarding a locally received operation to the primary member.
    #[serde(default = "default_federation_operation_submission_timeout_secs")]
    pub operation_submission_timeout_secs: u64,
    /// Maximum number of accepted journal entries requested per catch-up page.
    #[serde(default = "default_federation_catch_up_limit")]
    pub catch_up_limit: u16,
    /// Initial reconnect backoff after a peer sync failure.
    #[serde(default = "default_federation_reconnect_initial_backoff_secs")]
    pub reconnect_initial_backoff_secs: u64,
    /// Maximum reconnect backoff after repeated peer sync failures.
    #[serde(default = "default_federation_reconnect_max_backoff_secs")]
    pub reconnect_max_backoff_secs: u64,
    /// Maximum concurrent private REST requests accepted by this member.
    #[serde(default = "default_federation_private_rest_inbound_concurrency_limit")]
    pub private_rest_inbound_concurrency_limit: usize,
    /// Maximum concurrent private REST requests sent by one peer client.
    #[serde(default = "default_federation_private_rest_outbound_concurrency_limit")]
    pub private_rest_outbound_concurrency_limit: usize,
    /// Maximum number of locally queued consensus items awaiting finalization.
    #[serde(default = "default_federation_pending_mempool_item_limit")]
    pub pending_mempool_item_limit: usize,
    /// Maximum number of local requests waiting for accepted operation responses.
    #[serde(default = "default_federation_response_waiter_limit")]
    pub response_waiter_limit: usize,
    /// Maximum number of accepted operation responses retained locally.
    #[serde(default = "default_federation_response_cache_limit")]
    pub response_cache_limit: usize,
    /// Unit-creation interval while AlephBFT has pending application work.
    #[serde(default = "default_federation_aleph_bft_active_unit_interval_ms")]
    pub aleph_bft_active_unit_interval_ms: u64,
    /// Maximum fresh outbound AlephBFT messages drained by one network-pump invocation.
    #[serde(default = "default_federation_aleph_bft_network_pump_max_messages_per_tick")]
    pub aleph_bft_network_pump_max_messages_per_tick: usize,
    /// Optional AlephBFT live-session round cap used to force natural rollover.
    #[serde(default)]
    pub aleph_bft_live_session_max_round: Option<u16>,
    /// Optional number of capped AlephBFT live-session rollovers before restoring the normal cap.
    #[serde(default)]
    pub aleph_bft_live_session_rotation_limit: Option<usize>,
}

impl Default for FederationPeerSync {
    fn default() -> Self {
        let operation_submission_timeout_secs =
            default_federation_operation_submission_timeout_secs();
        Self {
            peer_sync_interval_secs: default_federation_peer_sync_interval_secs(),
            peer_request_timeout_secs: default_federation_peer_request_timeout_secs(),
            operation_submission_timeout_secs,
            catch_up_limit: default_federation_catch_up_limit(),
            reconnect_initial_backoff_secs: default_federation_reconnect_initial_backoff_secs(),
            reconnect_max_backoff_secs: default_federation_reconnect_max_backoff_secs(),
            private_rest_inbound_concurrency_limit:
                default_federation_private_rest_inbound_concurrency_limit(),
            private_rest_outbound_concurrency_limit:
                default_federation_private_rest_outbound_concurrency_limit(),
            pending_mempool_item_limit: default_federation_pending_mempool_item_limit(),
            response_waiter_limit: default_federation_response_waiter_limit(),
            response_cache_limit: default_federation_response_cache_limit(),
            aleph_bft_active_unit_interval_ms: default_federation_aleph_bft_active_unit_interval_ms(
            ),
            aleph_bft_network_pump_max_messages_per_tick:
                default_federation_aleph_bft_network_pump_max_messages_per_tick(),
            aleph_bft_live_session_max_round: None,
            aleph_bft_live_session_rotation_limit: None,
        }
    }
}

fn default_federation_peer_sync_interval_secs() -> u64 {
    5
}

fn default_federation_aleph_bft_active_unit_interval_ms() -> u64 {
    200
}

fn default_federation_aleph_bft_network_pump_max_messages_per_tick() -> usize {
    1
}

fn default_federation_peer_request_timeout_secs() -> u64 {
    10
}

fn default_federation_operation_submission_timeout_secs() -> u64 {
    10
}

fn default_federation_catch_up_limit() -> u16 {
    100
}

fn default_federation_reconnect_initial_backoff_secs() -> u64 {
    1
}

fn default_federation_reconnect_max_backoff_secs() -> u64 {
    60
}

fn default_federation_private_rest_inbound_concurrency_limit() -> usize {
    128
}

fn default_federation_private_rest_outbound_concurrency_limit() -> usize {
    64
}

fn default_federation_pending_mempool_item_limit() -> usize {
    1024
}

fn default_federation_response_waiter_limit() -> usize {
    1024
}

fn default_federation_response_cache_limit() -> usize {
    4096
}
