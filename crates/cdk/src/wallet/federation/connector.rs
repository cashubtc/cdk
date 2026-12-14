//! Wallet-side federated `MintConnector` implementation, configuration, and builder.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cdk_common::federation::{
    BoundedFifoMap, FederationConfig, FederationConfigDigest, FederationError, FederationInvite,
    MemberId,
};
use cdk_common::{
    MeltQuoteCreateResponse, MeltQuoteRequest, MeltQuoteResponse, MintQuoteRequest,
    MintQuoteResponse,
};
use futures::future::join_all;

use super::keysets::select_threshold_mint_info;
use super::quorum::ThresholdCollectSpec;
use super::shares::{
    map_federation_validation_error, RequestShareVerification, ShareAmountValidation,
};
use super::validation::{
    validate_member_advertised_keyset, validate_member_mint_info_with_config_digest,
};
use crate::nuts::{
    BatchCheckMintQuoteRequest, BatchMintRequest, BlindedMessage, CheckStateRequest,
    CheckStateResponse, Id, KeySet, KeysetResponse, MeltQuoteState, MeltRequest, MintInfo,
    MintRequest, MintResponse, PaymentMethod, RestoreRequest, RestoreResponse, SwapRequest,
    SwapResponse,
};
use crate::wallet::mint_connector::DefaultTransport;
use crate::wallet::{AuthWallet, BaseHttpClient, HttpTransport, MintConnector};
use crate::Error;

pub(super) type MemberConnectors = BTreeMap<MemberId, Arc<dyn MintConnector + Send + Sync>>;

/// Maximum number of melt quotes whose change outputs the connector retains
/// for verified status recovery. Entries are dropped on successful verified
/// aggregation; the cap only bounds retention for never-recovered melts.
pub(super) const FEDERATION_MAX_RETAINED_MELT_CHANGE_QUOTES: usize = 1_024;

/// Runtime policy for wallet-side federation member calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FederatedMintConnectorConfig {
    /// Preferred member for the first quote-creation attempt.
    pub quote_coordinator_member_id: Option<MemberId>,
    /// Timeout for sequential first-healthy-member calls such as quote creation.
    pub member_fallback_timeout: Duration,
    /// Per-attempt timeout for fanout calls to individual federation members.
    pub member_request_timeout: Duration,
    /// Additional retry attempts for retryable member fanout failures.
    pub member_request_max_retries: u16,
    /// Per-member timeout for quote-status polling calls.
    pub quote_status_member_timeout: Duration,
    /// Maximum number of concurrent member calls started by fanout collectors.
    pub fanout_concurrency: usize,
    /// Number of attempts to wait for a newly-created quote to become threshold-visible.
    pub quote_visibility_attempts: u16,
    /// Delay between quote threshold-visibility attempts.
    pub quote_visibility_retry_delay: Duration,
}

impl Default for FederatedMintConnectorConfig {
    fn default() -> Self {
        Self {
            quote_coordinator_member_id: None,
            member_fallback_timeout: Duration::from_secs(10),
            member_request_timeout: Duration::from_secs(10),
            member_request_max_retries: 0,
            quote_status_member_timeout: Duration::from_secs(10),
            fanout_concurrency: cdk_common::federation::FEDERATION_MAX_DKG_MEMBERS,
            quote_visibility_attempts: 100,
            quote_visibility_retry_delay: Duration::from_millis(50),
        }
    }
}

impl FederatedMintConnectorConfig {
    /// Validate connector policy values.
    pub fn validate(&self) -> Result<(), Error> {
        let checks = [
            (
                self.member_fallback_timeout.is_zero(),
                "federation member fallback timeout must be greater than zero",
            ),
            (
                self.member_request_timeout.is_zero(),
                "federation member request timeout must be greater than zero",
            ),
            (
                self.quote_status_member_timeout.is_zero(),
                "federation quote-status member timeout must be greater than zero",
            ),
            (
                self.fanout_concurrency == 0,
                "federation fanout concurrency must be greater than zero",
            ),
            (
                self.quote_visibility_attempts == 0,
                "federation quote visibility attempts must be greater than zero",
            ),
            (
                self.quote_visibility_retry_delay.is_zero(),
                "federation quote visibility retry delay must be greater than zero",
            ),
        ];
        for (invalid, message) in checks {
            if invalid {
                return Err(Error::InvalidMintResponse(message.to_string()));
            }
        }
        Ok(())
    }
}

/// Builder for [`FederatedMintConnector`].
pub struct FederatedMintConnectorBuilder {
    public_config: FederationConfig,
    config: FederatedMintConnectorConfig,
    member_connectors: Option<MemberConnectors>,
    pre_validated: bool,
    derive_member_cache_from_config_urls: bool,
}

impl fmt::Debug for FederatedMintConnectorBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FederatedMintConnectorBuilder")
            .field("federation_id", &self.public_config.federation_id)
            .field("config", &self.config)
            .field("has_member_connectors", &self.member_connectors.is_some())
            .field("pre_validated", &self.pre_validated)
            .finish_non_exhaustive()
    }
}

impl FederatedMintConnectorBuilder {
    /// Create a builder starting from a public federation config.
    pub fn new(public_config: FederationConfig) -> Self {
        Self {
            public_config,
            config: FederatedMintConnectorConfig::default(),
            member_connectors: None,
            pre_validated: false,
            derive_member_cache_from_config_urls: false,
        }
    }

    /// Set the member-call policy.
    #[must_use]
    pub fn with_config(mut self, config: FederatedMintConnectorConfig) -> Self {
        self.config = config;
        self
    }

    /// Provide explicit per-member connectors instead of deriving HTTP clients from roster URLs.
    #[must_use]
    pub fn with_member_connectors(mut self, member_connectors: MemberConnectors) -> Self {
        self.member_connectors = Some(member_connectors);
        self.derive_member_cache_from_config_urls = false;
        self
    }

    /// Build HTTP member connectors sharing `transport` from the roster's public mint URLs.
    #[must_use]
    pub fn with_transport<T>(mut self, transport: T) -> Self
    where
        T: HttpTransport + 'static,
    {
        self.member_connectors = Some(member_connectors_for_transport(
            &self.public_config,
            transport,
        ));
        self.derive_member_cache_from_config_urls = true;
        self
    }

    /// Skip full aggregate-key and setup-proof validation when the config was already verified
    /// (for example, loaded from a trusted local registry).
    #[must_use]
    pub fn pre_validated(mut self) -> Self {
        self.pre_validated = true;
        self
    }

    /// Build the [`FederatedMintConnector`].
    pub fn build(self) -> Result<FederatedMintConnector, Error> {
        if !self.pre_validated {
            self.public_config.validate()?;
        }
        self.public_config.threshold_params.validate_bft_safety()?;
        let member_connectors = match self.member_connectors {
            Some(connectors) => connectors,
            None => {
                member_connectors_for_transport(&self.public_config, DefaultTransport::default())
            }
        };
        FederatedMintConnector::new_with_validated_config_and_member_cache(
            self.public_config,
            member_connectors,
            self.config,
            false,
        )
    }
}

fn member_connectors_for_transport<T>(
    public_config: &FederationConfig,
    transport: T,
) -> MemberConnectors
where
    T: HttpTransport + 'static,
{
    public_config
        .members
        .iter()
        .map(|(member_id, member)| {
            (
                *member_id,
                Arc::new(
                    BaseHttpClient::with_transport(
                        member.public_mint_url.clone(),
                        transport.clone(),
                        None,
                    )
                    .with_preserved_error_responses()
                    .with_federation_share_mode(),
                ) as Arc<dyn MintConnector + Send + Sync>,
            )
        })
        .collect()
}

/// Wallet mint connector that fans out signing requests to federation members.
///
/// The connector preserves the existing wallet-to-mint protocol surface: member
/// mints return ordinary Cashu responses whose `C_` values are threshold BLS
/// signature shares, and the connector verifies and aggregates those shares
/// before returning a normal aggregate Cashu response to the wallet.
#[derive(Clone)]
pub struct FederatedMintConnector {
    pub(super) public_config: FederationConfig,
    pub(super) config_digest: FederationConfigDigest,
    pub(super) member_connectors: MemberConnectors,
    pub(super) quote_coordinator_member_id: MemberId,
    pub(super) config: FederatedMintConnectorConfig,
    pub(super) valid_member_connectors_cache: Arc<tokio::sync::RwLock<Option<MemberConnectors>>>,
    /// Original blinded change outputs retained per melt quote so status
    /// recovery can verify every member's change share and ignore invalid
    /// members instead of letting one bad share poison an honest threshold.
    pub(super) melt_change_outputs:
        Arc<tokio::sync::RwLock<BoundedFifoMap<String, Vec<cdk_common::BlindedMessage>>>>,
}

impl fmt::Debug for FederatedMintConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FederatedMintConnector")
            .field("federation_id", &self.public_config.federation_id)
            .field("member_ids", &self.member_connectors.keys())
            .field(
                "quote_coordinator_member_id",
                &self.quote_coordinator_member_id,
            )
            .finish_non_exhaustive()
    }
}

impl FederatedMintConnector {
    /// Start building a [`FederatedMintConnector`] from a public federation config.
    pub fn builder(public_config: FederationConfig) -> FederatedMintConnectorBuilder {
        FederatedMintConnectorBuilder::new(public_config)
    }

    /// Create a wallet connector for a static federation roster.
    pub fn new(
        public_config: FederationConfig,
        member_connectors: MemberConnectors,
    ) -> Result<Self, Error> {
        Self::builder(public_config)
            .with_member_connectors(member_connectors)
            .build()
    }

    /// Create a wallet connector from a federation invite code.
    ///
    /// The invite carries the public federation config. This constructor creates
    /// a normal HTTP connector for every member's public Cashu mint URL.
    pub fn from_invite_code(invite_code: &str) -> Result<Self, Error> {
        Self::from_invite_code_with_config(invite_code, FederatedMintConnectorConfig::default())
    }

    /// Create a wallet connector from a federation invite code and call policy.
    pub fn from_invite_code_with_config(
        invite_code: &str,
        config: FederatedMintConnectorConfig,
    ) -> Result<Self, Error> {
        let invite = FederationInvite::from_str(invite_code)?;
        Self::builder(invite.config).with_config(config).build()
    }

    /// Create a wallet connector from public member URLs in a federation config.
    pub fn from_public_config_urls(public_config: FederationConfig) -> Result<Self, Error> {
        Self::builder(public_config).build()
    }

    /// Create a wallet connector from public member URLs and an explicit policy.
    pub fn from_public_config_urls_with_config(
        public_config: FederationConfig,
        config: FederatedMintConnectorConfig,
    ) -> Result<Self, Error> {
        Self::builder(public_config).with_config(config).build()
    }

    /// Create a wallet connector from member URLs in an already-validated config.
    ///
    /// This is intended for trusted local registries that fully validated the
    /// federation config when it was imported. New external configs should use
    /// [`Self::from_public_config_urls_with_config`] so threshold aggregate keys
    /// and setup proofs are checked before the connector is constructed. Since
    /// every member connector is derived directly from that validated config,
    /// this path also reuses its member/keyset validation across process starts.
    pub fn from_validated_public_config_urls_with_config(
        public_config: FederationConfig,
        config: FederatedMintConnectorConfig,
    ) -> Result<Self, Error> {
        Self::builder(public_config)
            .pre_validated()
            .with_config(config)
            .build()
    }

    /// Create a wallet connector from validated member URLs and one shared transport.
    ///
    /// Applications that configure a runtime-owned transport should use this
    /// constructor so discovery, member requests, authentication, and WebSocket
    /// connections reuse the same transport resources.
    pub fn from_validated_public_config_urls_with_transport_and_config<T>(
        public_config: FederationConfig,
        transport: T,
        config: FederatedMintConnectorConfig,
    ) -> Result<Self, Error>
    where
        T: HttpTransport + 'static,
    {
        Self::builder(public_config)
            .pre_validated()
            .with_transport(transport)
            .with_config(config)
            .build()
    }

    /// Create a wallet connector with an explicit member-call policy.
    pub fn new_with_config(
        public_config: FederationConfig,
        member_connectors: MemberConnectors,
        config: FederatedMintConnectorConfig,
    ) -> Result<Self, Error> {
        Self::builder(public_config)
            .with_member_connectors(member_connectors)
            .with_config(config)
            .build()
    }

    /// Create a wallet connector with an already-validated federation config.
    ///
    /// This path avoids repeating expensive threshold aggregate-key validation
    /// after a config has been fully checked at import time. New external
    /// configs should use [`Self::new_with_config`].
    pub fn new_with_validated_config(
        public_config: FederationConfig,
        member_connectors: MemberConnectors,
        config: FederatedMintConnectorConfig,
    ) -> Result<Self, Error> {
        Self::builder(public_config)
            .pre_validated()
            .with_member_connectors(member_connectors)
            .with_config(config)
            .build()
    }

    pub(super) fn new_with_validated_config_and_member_cache(
        public_config: FederationConfig,
        member_connectors: MemberConnectors,
        config: FederatedMintConnectorConfig,
        derive_member_cache_from_config_urls: bool,
    ) -> Result<Self, Error> {
        public_config.validate_wallet_runtime_metadata()?;
        let config_digest = public_config.config_digest_for_validated_config()?;
        config.validate()?;

        for member_id in public_config.members.keys() {
            if !member_connectors.contains_key(member_id) {
                return Err(FederationError::MissingMember {
                    member_id: *member_id,
                }
                .into());
            }
        }

        for member_id in member_connectors.keys() {
            if !public_config.members.contains_key(member_id) {
                return Err(FederationError::UnknownMember {
                    member_id: *member_id,
                }
                .into());
            }
        }

        let default_quote_coordinator_member_id = public_config
            .members
            .keys()
            .next()
            .copied()
            .ok_or_else(|| Error::InvalidMintResponse("empty federation roster".to_string()))?;
        let quote_coordinator_member_id = match config.quote_coordinator_member_id {
            Some(quote_coordinator_member_id) => {
                if !public_config
                    .members
                    .contains_key(&quote_coordinator_member_id)
                {
                    return Err(FederationError::UnknownMember {
                        member_id: quote_coordinator_member_id,
                    }
                    .into());
                }
                quote_coordinator_member_id
            }
            None => default_quote_coordinator_member_id,
        };
        let valid_member_connectors_cache =
            derive_member_cache_from_config_urls.then(|| member_connectors.clone());

        Ok(Self {
            public_config,
            config_digest,
            member_connectors,
            quote_coordinator_member_id,
            config,
            valid_member_connectors_cache: Arc::new(tokio::sync::RwLock::new(
                valid_member_connectors_cache,
            )),
            melt_change_outputs: Arc::new(tokio::sync::RwLock::new(BoundedFifoMap::new(
                FEDERATION_MAX_RETAINED_MELT_CHANGE_QUOTES,
            ))),
        })
    }

    /// Return the public federation config used by this connector.
    #[must_use]
    pub fn public_config(&self) -> &FederationConfig {
        &self.public_config
    }

    /// Return the member-call policy used by this connector.
    #[must_use]
    pub fn connector_config(&self) -> FederatedMintConnectorConfig {
        self.config
    }

    #[cfg(feature = "prometheus")]
    fn record_aggregation_failure(&self, operation: &str) {
        cdk_prometheus::METRICS.record_federation_aggregation_failure("wallet", operation);
    }

    async fn collect_mint_shares<F, Fut>(
        &self,
        outputs: &[BlindedMessage],
        metric_operation: &str,
        call_member: F,
    ) -> Result<MintResponse, Error>
    where
        F: FnMut(Arc<dyn MintConnector + Send + Sync>) -> Fut,
        Fut: Future<Output = Result<MintResponse, Error>>,
    {
        self.public_config
            .validate_blinded_outputs(outputs)
            .map_err(map_federation_validation_error)?;
        self.validate_member_active_keysets().await?;

        let mut verifier = RequestShareVerification::new(self, ShareAmountValidation::Exact);
        let result = self
            .collect_threshold_response(
                ThresholdCollectSpec {
                    timeout_operation: "mint request",
                    insufficient_label: "signature shares",
                    timeout: self.config.member_request_timeout,
                    stop_on_rejection: true,
                    propagate_catch_up: true,
                    propagate_aggregation_error: false,
                    include_aggregation_in_insufficient: false,
                },
                call_member,
                |responses| verifier.aggregate(outputs, responses),
            )
            .await;
        #[cfg(feature = "prometheus")]
        if result.is_err() {
            self.record_aggregation_failure(metric_operation);
        }
        #[cfg(not(feature = "prometheus"))]
        let _ = metric_operation;
        result
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl MintConnector for FederatedMintConnector {
    fn confirm_paid_melt_notification(&self) -> bool {
        true
    }

    fn supports_federation(&self) -> bool {
        true
    }

    async fn connect_websocket(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<
        (
            cdk_common::ws_client::WsSender,
            cdk_common::ws_client::WsReceiver,
        ),
        cdk_common::ws_client::WsError,
    > {
        let member_id = self.websocket_member_id(url).ok_or_else(|| {
            cdk_common::ws_client::WsError::Terminal(
                "WebSocket URL is not an exact federation member route".to_string(),
            )
        })?;
        let connector = self.member_connectors.get(&member_id).ok_or_else(|| {
            cdk_common::ws_client::WsError::Terminal(
                "Federation member connector is unavailable".to_string(),
            )
        })?;
        connector.connect_websocket(url, headers).await
    }

    #[cfg(all(feature = "bip353", not(target_arch = "wasm32")))]
    async fn resolve_dns_txt(&self, domain: &str) -> Result<Vec<String>, Error> {
        let domain = domain.to_string();
        self.call_first_healthy_member("DNS TXT resolution", |connector| {
            let domain = domain.clone();
            async move { connector.resolve_dns_txt(&domain).await }
        })
        .await
    }

    async fn fetch_lnurl_pay_request(
        &self,
        url: &str,
    ) -> Result<crate::lightning_address::LnurlPayResponse, Error> {
        let url = url.to_string();
        self.call_first_healthy_member("LNURL pay request", |connector| {
            let url = url.clone();
            async move { connector.fetch_lnurl_pay_request(&url).await }
        })
        .await
    }

    async fn fetch_lnurl_invoice(
        &self,
        url: &str,
    ) -> Result<crate::lightning_address::LnurlPayInvoiceResponse, Error> {
        let url = url.to_string();
        self.call_first_healthy_member("LNURL invoice request", |connector| {
            let url = url.clone();
            async move { connector.fetch_lnurl_invoice(&url).await }
        })
        .await
    }

    async fn get_mint_keys(&self) -> Result<Vec<KeySet>, Error> {
        self.validate_member_active_keysets().await?;
        Ok(self.active_aggregate_keysets())
    }

    async fn get_mint_keyset(&self, keyset_id: Id) -> Result<KeySet, Error> {
        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        if self
            .valid_member_connectors_cache
            .read()
            .await
            .as_ref()
            .is_some_and(|cached| cached.len() >= threshold)
        {
            return self.aggregate_keyset(keyset_id);
        }

        let public_config = self.public_config.clone();
        let config_digest = self.config_digest;
        let results = self
            .collect_member_results(
                move |member_id, connector| {
                    let public_config = public_config.clone();
                    async move {
                        let mint_info = connector.get_mint_info().await?;
                        let advertised = connector.get_mint_keyset(keyset_id).await?;
                        validate_member_mint_info_with_config_digest(
                            &public_config,
                            member_id,
                            &mint_info,
                            config_digest,
                        )?;
                        validate_member_advertised_keyset(&public_config, member_id, &advertised)?;
                        Ok(advertised)
                    }
                },
                Some(self.config.member_request_timeout),
                self.config.member_request_max_retries,
                "keyset request",
                |responses, _failures| responses.len() >= threshold,
            )
            .await;

        if results.responses.len() < threshold {
            return Err(Error::InvalidMintResponse(format!(
                "insufficient federation keyset advertisements: required {}, received {}, failures: {}",
                threshold,
                results.responses.len(),
                results.failure_summary()
            )));
        }

        self.aggregate_keyset(keyset_id)
    }

    async fn get_mint_keysets(&self) -> Result<KeysetResponse, Error> {
        self.validate_member_active_keysets().await?;
        Ok(KeysetResponse {
            keysets: self.aggregate_keyset_infos(),
        })
    }

    async fn post_mint_quote(
        &self,
        request: MintQuoteRequest,
    ) -> Result<MintQuoteResponse<String>, Error> {
        self.create_mint_quote(request).await
    }

    async fn post_mint(
        &self,
        method: &PaymentMethod,
        request: MintRequest<String>,
    ) -> Result<MintResponse, Error> {
        self.collect_mint_shares(&request.outputs, "mint", |connector| {
            let method = method.clone();
            let request = request.clone();
            async move { connector.post_mint(&method, request).await }
        })
        .await
    }

    async fn post_batch_check_mint_quote_status(
        &self,
        method: &PaymentMethod,
        request: BatchCheckMintQuoteRequest<String>,
    ) -> Result<Vec<MintQuoteResponse<String>>, Error> {
        let expected_count = request.quotes.len();
        self.collect_threshold_response(
            ThresholdCollectSpec {
                timeout_operation: "batch mint quote status",
                insufficient_label: "batch mint quote status responses",
                timeout: self.config.quote_status_member_timeout,
                stop_on_rejection: false,
                propagate_catch_up: false,
                propagate_aggregation_error: true,
                include_aggregation_in_insufficient: false,
            },
            |connector| {
                let method = method.clone();
                let request = request.clone();
                async move {
                    connector
                        .post_batch_check_mint_quote_status(&method, request)
                        .await
                }
            },
            |responses| self.aggregate_batch_mint_quote_status_response(expected_count, responses),
        )
        .await
    }

    async fn post_batch_mint(
        &self,
        method: &PaymentMethod,
        request: BatchMintRequest<String>,
    ) -> Result<MintResponse, Error> {
        self.collect_mint_shares(&request.outputs, "mint", |connector| {
            let method = method.clone();
            let request = request.clone();
            async move { connector.post_batch_mint(&method, request).await }
        })
        .await
    }

    async fn post_melt_quote(
        &self,
        request: MeltQuoteRequest,
    ) -> Result<MeltQuoteCreateResponse<String>, Error> {
        self.create_melt_quote(request).await
    }

    async fn get_mint_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MintQuoteResponse<String>, Error> {
        self.fetch_mint_quote_status(method, quote_id).await
    }

    async fn get_melt_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        self.fetch_melt_quote_status(method, quote_id).await
    }

    async fn post_melt(
        &self,
        method: &PaymentMethod,
        request: MeltRequest<String>,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        let outputs = request.outputs().clone();
        if let Some(outputs) = &outputs {
            self.public_config
                .validate_blinded_change_outputs(outputs)
                .map_err(map_federation_validation_error)?;
            // Retain the original blinded change outputs so a later status
            // recovery can verify every member's change share against them.
            // The wallet's own durable copies remain the long-term home; this
            // bounded store covers in-process recovery after an ambiguous
            // melt response.
            self.melt_change_outputs
                .write()
                .await
                .insert(request.quote().to_string(), outputs.clone());
        }
        self.validate_member_active_keysets().await?;

        let mut verifier = RequestShareVerification::new(self, ShareAmountValidation::Change);
        let result = self
            .collect_threshold_response(
                ThresholdCollectSpec {
                    timeout_operation: "melt request",
                    insufficient_label: "melt responses",
                    timeout: self.config.member_request_timeout,
                    stop_on_rejection: true,
                    propagate_catch_up: false,
                    propagate_aggregation_error: false,
                    include_aggregation_in_insufficient: true,
                },
                |connector| {
                    let method = method.clone();
                    let request = request.clone();
                    async move { connector.post_melt(&method, request).await }
                },
                |responses| {
                    self.aggregate_melt_response_with_verifier(
                        outputs.as_deref(),
                        responses,
                        &mut verifier,
                    )
                },
            )
            .await;

        match &result {
            Ok(response)
                if matches!(
                    response.state(),
                    MeltQuoteState::Failed | MeltQuoteState::Unpaid
                ) =>
            {
                self.melt_change_outputs
                    .write()
                    .await
                    .remove(request.quote());
            }
            Err(err) if err.is_definitive_failure() => {
                self.melt_change_outputs
                    .write()
                    .await
                    .remove(request.quote());
            }
            _ => {}
        }
        #[cfg(feature = "prometheus")]
        if result.is_err() {
            self.record_aggregation_failure("melt");
        }
        result
    }

    async fn post_swap(&self, request: SwapRequest) -> Result<SwapResponse, Error> {
        let response = self
            .collect_mint_shares(request.outputs(), "swap", |connector| {
                let request = request.clone();
                async move {
                    connector
                        .post_swap(request)
                        .await
                        .map(|response| MintResponse {
                            signatures: response.signatures,
                        })
                }
            })
            .await?;

        Ok(SwapResponse {
            signatures: response.signatures,
        })
    }

    async fn get_mint_info(&self) -> Result<MintInfo, Error> {
        let (_, mint_info) = self.validate_member_active_keysets_with_mint_info().await?;
        if let Some(mint_info) = mint_info {
            return Ok(mint_info);
        }

        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        let public_config = self.public_config.clone();
        let config_digest = self.config_digest;
        let results = self
            .collect_member_results(
                move |member_id, connector| {
                    let public_config = public_config.clone();
                    async move {
                        let mint_info = connector.get_mint_info().await?;
                        validate_member_mint_info_with_config_digest(
                            &public_config,
                            member_id,
                            &mint_info,
                            config_digest,
                        )?;
                        Ok(mint_info)
                    }
                },
                Some(self.config.member_fallback_timeout),
                0,
                "mint info request",
                |responses, _failures| {
                    select_threshold_mint_info(
                        responses.iter().map(|(member_id, info)| (*member_id, info)),
                        threshold,
                    )
                    .is_some()
                },
            )
            .await;

        if let Some(mint_info) = select_threshold_mint_info(
            results
                .responses
                .iter()
                .map(|(member_id, info)| (*member_id, info)),
            threshold,
        ) {
            return Ok(mint_info);
        }

        *self.valid_member_connectors_cache.write().await = None;
        Err(Error::InvalidMintResponse(format!(
            "no threshold of federation members advertised matching mint info: required {}, received {}, failures: {}",
            threshold,
            results.responses.len(),
            results.failure_summary()
        )))
    }

    async fn post_check_state(
        &self,
        request: CheckStateRequest,
    ) -> Result<CheckStateResponse, Error> {
        self.validate_member_active_keysets().await?;

        self.collect_threshold_response(
            ThresholdCollectSpec {
                timeout_operation: "check-state request",
                insufficient_label: "check-state responses",
                timeout: self.config.member_request_timeout,
                stop_on_rejection: false,
                propagate_catch_up: false,
                propagate_aggregation_error: true,
                include_aggregation_in_insufficient: false,
            },
            |connector| {
                let request = request.clone();
                async move { connector.post_check_state(request).await }
            },
            |responses| self.aggregate_check_state_response(&request, responses),
        )
        .await
    }

    async fn post_restore(&self, request: RestoreRequest) -> Result<RestoreResponse, Error> {
        self.public_config
            .validate_blinded_restore_outputs(&request.outputs)
            .map_err(map_federation_validation_error)?;
        self.validate_member_active_keysets().await?;

        let mut verifier = RequestShareVerification::new(self, ShareAmountValidation::Restore);
        let result = self
            .collect_threshold_response(
                ThresholdCollectSpec {
                    timeout_operation: "restore request",
                    insufficient_label: "restore responses",
                    timeout: self.config.member_request_timeout,
                    stop_on_rejection: false,
                    propagate_catch_up: false,
                    propagate_aggregation_error: true,
                    include_aggregation_in_insufficient: false,
                },
                |connector| {
                    let request = request.clone();
                    async move { connector.post_restore(request).await }
                },
                |responses| {
                    self.aggregate_restore_response_with_verifier(
                        &request.outputs,
                        responses,
                        &mut verifier,
                    )
                },
            )
            .await;
        #[cfg(feature = "prometheus")]
        if result.is_err() {
            self.record_aggregation_failure("restore");
        }
        result
    }

    async fn get_auth_wallet(&self) -> Option<AuthWallet> {
        for connector in self.member_connectors.values() {
            if let Some(wallet) = connector.get_auth_wallet().await {
                return Some(wallet);
            }
        }

        None
    }

    async fn set_auth_wallet(&self, wallet: Option<AuthWallet>) {
        join_all(self.member_connectors.values().map(|connector| {
            let connector = connector.clone();
            let wallet = wallet.clone();
            async move {
                connector.set_auth_wallet(wallet).await;
            }
        }))
        .await;
    }
}
