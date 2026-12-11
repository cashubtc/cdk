//! Wallet-side federation validation, registry, and threshold aggregation helpers.

mod connector;
mod keysets;
mod quorum;
mod quotes;
mod registry;
mod shares;
mod validation;

pub use self::connector::{
    FederatedMintConnector, FederatedMintConnectorBuilder, FederatedMintConnectorConfig,
};
pub use self::registry::{
    FederationConnectorPolicy, FederationImportOptions, FederationRegistry,
    FederationRegistryError, FederationSource, RegisteredFederation, FEDERATION_KV_NAMESPACE,
    FEDERATION_REGISTRY_ENTRY_VERSION, FEDERATION_REGISTRY_KV_NAMESPACE,
};

#[cfg(all(test, feature = "federation"))]
use self::connector::FEDERATION_MAX_RETAINED_MELT_CHANGE_QUOTES;
#[cfg(all(test, feature = "federation"))]
use self::keysets::member_websocket_url;
#[cfg(all(test, feature = "federation"))]
use self::quorum::FEDERATION_CATCH_UP_MAX_RETRIES;
#[cfg(all(test, feature = "federation"))]
use self::quotes::select_threshold_mint_quote_status;
#[cfg(all(test, feature = "federation"))]
use self::shares::{RequestShareVerification, ShareAmountValidation};

#[cfg(all(test, feature = "federation"))]
mod tests;
