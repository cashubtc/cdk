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

#[cfg(test)]
use self::connector::FEDERATION_MAX_RETAINED_MELT_CHANGE_QUOTES;
#[cfg(test)]
use self::keysets::member_websocket_url;
#[cfg(test)]
use self::quorum::FEDERATION_CATCH_UP_MAX_RETRIES;
#[cfg(test)]
use self::quotes::select_threshold_mint_quote_status;
#[cfg(test)]
use self::shares::{RequestShareVerification, ShareAmountValidation};

#[cfg(test)]
mod tests;
