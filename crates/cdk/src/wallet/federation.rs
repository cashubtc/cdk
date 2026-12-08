//! Wallet-side federation validation and aggregation helpers.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use cdk_common::error::ErrorResponse;
use cdk_common::federation::{
    FederationConfig, FederationConfigDigest, FederationError, FederationInvite, MemberId,
};
use cdk_common::{
    MeltQuoteCreateResponse, MeltQuoteRequest, MeltQuoteResponse, MintQuoteRequest,
    MintQuoteResponse,
};
use futures::future::join_all;
use futures::stream::{FuturesUnordered, StreamExt};
use futures::FutureExt;

use super::performance::record_wallet_performance_stage;
use super::{AuthWallet, BaseHttpClient, HttpClient, HttpTransport, MintConnector};
use crate::nuts::nut01::{
    aggregate_blind_signature_shares, batch_verify_blind_signature_shares,
    verify_blind_signature_share, BlsBlindSignatureShare,
};
use crate::nuts::{
    BatchCheckMintQuoteRequest, BatchMintRequest, BlindSignature, BlindedMessage,
    CheckStateRequest, CheckStateResponse, CurrencyUnit, Id, KeySet, KeySetInfo, KeysetResponse,
    MeltQuoteState, MeltRequest, MintInfo, MintRequest, MintResponse, Nuts, PaymentMethod,
    RestoreRequest, RestoreResponse, SwapRequest, SwapResponse,
};
use crate::{Amount, Error};

mod registry;
mod validation;

pub use self::registry::{
    FederationConnectorPolicy, FederationImportOptions, FederationRegistry,
    FederationRegistryError, FederationSource, RegisteredFederation, FEDERATION_KV_NAMESPACE,
    FEDERATION_REGISTRY_ENTRY_VERSION, FEDERATION_REGISTRY_KV_NAMESPACE,
};
use self::validation::{
    federated_keyset_to_keyset, federated_keyset_to_keyset_info, validate_member_active_keysets,
    validate_member_advertised_keyset,
};

const FEDERATION_CATCH_UP_MAX_RETRIES: u16 = 100;
const FEDERATION_CATCH_UP_RETRY_DELAY: Duration = Duration::from_millis(100);

fn canonical_mint_info_nuts(nuts: &Nuts) -> Nuts {
    let mut canonical = nuts.clone();
    canonical
        .nut04
        .methods
        .sort_by_cached_key(|item| serde_json::to_string(item).unwrap_or_default());
    canonical
        .nut05
        .methods
        .sort_by_cached_key(|item| serde_json::to_string(item).unwrap_or_default());
    canonical
        .nut15
        .methods
        .sort_by_cached_key(|item| serde_json::to_string(item).unwrap_or_default());
    for supported in &mut canonical.nut17.supported {
        supported
            .commands
            .sort_by_cached_key(|item| serde_json::to_string(item).unwrap_or_default());
    }
    canonical
        .nut17
        .supported
        .sort_by_cached_key(|item| serde_json::to_string(item).unwrap_or_default());
    canonical
        .nut19
        .cached_endpoints
        .sort_by_cached_key(|item| serde_json::to_string(item).unwrap_or_default());
    if let Some(nut21) = &mut canonical.nut21 {
        nut21
            .protected_endpoints
            .sort_by_cached_key(|item| serde_json::to_string(item).unwrap_or_default());
    }
    if let Some(nut22) = &mut canonical.nut22 {
        nut22
            .protected_endpoints
            .sort_by_cached_key(|item| serde_json::to_string(item).unwrap_or_default());
    }
    if let Some(methods) = &mut canonical.nut29.methods {
        methods.sort();
    }
    canonical
}

fn select_threshold_mint_info<'a, I>(responses: I, threshold: usize) -> Option<MintInfo>
where
    I: IntoIterator<Item = (MemberId, &'a MintInfo)>,
{
    struct MintInfoGroup<'a> {
        count: usize,
        member_id: MemberId,
        nuts: Nuts,
        max_array_length: Option<u64>,
        info: &'a MintInfo,
    }

    let required = threshold.max(1);
    let unique: BTreeMap<MemberId, &MintInfo> = responses.into_iter().collect();
    if unique.len() < required {
        return None;
    }

    let mut groups: Vec<MintInfoGroup<'_>> = Vec::new();
    for (member_id, info) in unique {
        let nuts = canonical_mint_info_nuts(&info.nuts);
        let max_array_length = info.max_array_length;
        if let Some(group) = groups
            .iter_mut()
            .find(|group| group.nuts == nuts && group.max_array_length == max_array_length)
        {
            group.count = group.count.saturating_add(1);
        } else {
            groups.push(MintInfoGroup {
                count: 1,
                member_id,
                nuts,
                max_array_length,
                info,
            });
        }
    }

    groups
        .into_iter()
        .filter(|group| group.count >= required)
        .max_by(|a, b| {
            a.count
                .cmp(&b.count)
                .then_with(|| b.member_id.cmp(&a.member_id))
        })
        .map(|group| group.info.clone())
}

fn member_websocket_url(mint_url: &crate::mint_url::MintUrl) -> Option<url::Url> {
    let mut url = mint_url.join_paths(&["v1", "ws"]).ok()?;
    match url.scheme() {
        "https" => url.set_scheme("wss").ok()?,
        "http" => url.set_scheme("ws").ok()?,
        "iroh" => {}
        _ => return None,
    }
    Some(url)
}

type MemberConnectors = BTreeMap<MemberId, Arc<dyn MintConnector + Send + Sync>>;

#[derive(Debug, Clone)]
struct VerifiedMemberShares {
    metadata: Vec<(Amount, Id)>,
    shares: Vec<BlsBlindSignatureShare>,
}

/// A single request's verified shares. The borrowed connector fixes the configuration and
/// member roster; exact inputs and responses guard reuse when restore groups differ.
struct RequestShareVerification<'a> {
    connector: &'a FederatedMintConnector,
    amount_validation: ShareAmountValidation,
    entries: BTreeMap<MemberId, VerifiedShareResponse>,
    #[cfg(test)]
    shares_verified: usize,
}

struct VerifiedShareResponse {
    outputs: Vec<BlindedMessage>,
    response: MintResponse,
    result: Result<VerifiedMemberShares, String>,
}

impl<'a> RequestShareVerification<'a> {
    fn new(
        connector: &'a FederatedMintConnector,
        amount_validation: ShareAmountValidation,
    ) -> Self {
        Self {
            connector,
            amount_validation,
            entries: BTreeMap::new(),
            #[cfg(test)]
            shares_verified: 0,
        }
    }

    fn verify(
        &mut self,
        outputs: &[BlindedMessage],
        member: MemberId,
        response: &MintResponse,
    ) -> Result<VerifiedMemberShares, String> {
        if let Some(cached) = self.entries.get(&member) {
            if cached.outputs == outputs && cached.response == *response {
                return cached.result.clone();
            }
        }
        #[cfg(test)]
        {
            self.shares_verified += response.signatures.len();
        }
        let result = self
            .connector
            .valid_member_share_set(outputs, member, response, self.amount_validation)
            .map_err(|error| error.to_string());
        self.entries.insert(
            member,
            VerifiedShareResponse {
                outputs: outputs.to_vec(),
                response: response.clone(),
                result: result.clone(),
            },
        );
        result
    }

    fn aggregate(
        &mut self,
        outputs: &[BlindedMessage],
        member_responses: &[(MemberId, MintResponse)],
    ) -> Result<MintResponse, Error> {
        let amount_validation = self.amount_validation;
        match amount_validation {
            ShareAmountValidation::Exact => self
                .connector
                .public_config
                .validate_blinded_outputs(outputs)?,
            ShareAmountValidation::Change => self
                .connector
                .public_config
                .validate_blinded_change_outputs(outputs)?,
            ShareAmountValidation::Restore => self
                .connector
                .public_config
                .validate_blinded_restore_outputs(outputs)?,
        }

        let threshold = usize::from(
            self.connector
                .public_config
                .threshold_params
                .signature_threshold,
        );
        if member_responses.len() < threshold {
            return Err(Error::InvalidMintResponse(format!(
                "insufficient federation signature shares: required {}, received {}",
                threshold,
                member_responses.len()
            )));
        }

        let mut valid_shares = Vec::new();
        let mut invalid_members = Vec::new();
        for (member_id, response) in member_responses {
            match self.verify(outputs, *member_id, response) {
                Ok(verified) => valid_shares.push((*member_id, verified)),
                Err(err) => invalid_members.push(format!("member {} ignored: {}", member_id, err)),
            }
        }
        let share_sets = group_by_view(valid_shares, |(_, verified)| Ok(verified.metadata.clone()));

        let max_valid_group = share_sets
            .iter()
            .map(|(_, members)| members.len())
            .max()
            .unwrap_or(0);
        let (metadata, selected_members) = first_quorum(share_sets, threshold)
            .map(|(metadata, members)| {
                let members = members
                    .into_iter()
                    .take(threshold)
                    .map(|(member_id, verified)| (member_id, verified.shares))
                    .collect::<Vec<_>>();
                (metadata, members)
            })
            .ok_or_else(|| {
                let invalid = if invalid_members.is_empty() {
                    "none".to_string()
                } else {
                    invalid_members.join("; ")
                };
                Error::InvalidMintResponse(format!(
                    "insufficient valid federation signature shares: required {}, largest compatible set {}, invalid responses: {}",
                    threshold, max_valid_group, invalid
                ))
            })?;

        let aggregation_started_at = Instant::now();
        let aggregate_signatures = metadata
            .into_iter()
            .enumerate()
            .map(|(index, (amount, keyset_id))| {
                let shares = selected_members
                    .iter()
                    .map(|(_, shares)| shares[index])
                    .collect::<Vec<_>>();
                let aggregate_signature = aggregate_blind_signature_shares(threshold, &shares)?;
                Ok(BlindSignature {
                    amount,
                    keyset_id,
                    c: aggregate_signature.into(),
                    dleq: None,
                })
            })
            .collect::<Result<Vec<_>, Error>>();
        record_wallet_performance_stage(
            "share_aggregation",
            aggregation_started_at,
            outputs.len(),
            aggregate_signatures.is_ok(),
        );
        let aggregate_signatures = aggregate_signatures?;

        Ok(MintResponse {
            signatures: aggregate_signatures,
        })
    }
}

/// Wallet mint connector that fans out signing requests to federation members.
///
/// The connector preserves the existing wallet-to-mint protocol surface: member
/// mints return ordinary Cashu responses whose `C_` values are threshold BLS
/// signature shares, and the connector verifies and aggregates those shares
/// before returning a normal aggregate Cashu response to the wallet.
#[derive(Clone)]
pub struct FederatedMintConnector {
    public_config: FederationConfig,
    config_digest: FederationConfigDigest,
    member_connectors: MemberConnectors,
    quote_coordinator_member_id: MemberId,
    config: FederatedMintConnectorConfig,
    valid_member_connectors_cache: Arc<tokio::sync::RwLock<Option<MemberConnectors>>>,
    /// Original blinded change outputs retained per melt quote so status
    /// recovery can verify every member's change share and ignore invalid
    /// members instead of letting one bad share poison an honest threshold.
    melt_change_outputs: Arc<tokio::sync::RwLock<RetainedMeltChangeOutputs>>,
}

/// Bounded FIFO store for melt change blinded messages retained for verified
/// status recovery. Evicts the oldest entry when full so long-lived wallets
/// never silently drop active melt quotes after 1,024 melts.
#[derive(Debug, Default)]
struct RetainedMeltChangeOutputs {
    entries: BTreeMap<String, (u64, Vec<cdk_common::BlindedMessage>)>,
    order: VecDeque<(u64, String)>,
    next_generation: u64,
}

impl RetainedMeltChangeOutputs {
    fn insert(&mut self, quote_id: String, outputs: Vec<cdk_common::BlindedMessage>) {
        self.next_generation = self.next_generation.wrapping_add(1);
        let generation = self.next_generation;
        self.entries.insert(quote_id.clone(), (generation, outputs));
        self.order.push_back((generation, quote_id));
        while self.entries.len() > FEDERATION_MAX_RETAINED_MELT_CHANGE_QUOTES {
            let Some((queued_gen, oldest_key)) = self.order.pop_front() else {
                break;
            };
            if self
                .entries
                .get(&oldest_key)
                .is_some_and(|(current_gen, _)| *current_gen == queued_gen)
            {
                self.entries.remove(&oldest_key);
            }
        }
        if self.order.len() > FEDERATION_MAX_RETAINED_MELT_CHANGE_QUOTES * 2 {
            self.order.retain(|(queued_gen, key)| {
                self.entries
                    .get(key)
                    .is_some_and(|(current_gen, _)| *current_gen == *queued_gen)
            });
        }
    }

    fn get(&self, quote_id: &str) -> Option<&Vec<cdk_common::BlindedMessage>> {
        self.entries.get(quote_id).map(|(_, outputs)| outputs)
    }

    fn remove(&mut self, quote_id: &str) {
        self.entries.remove(quote_id);
    }
}

/// Maximum number of melt quotes whose change outputs the connector retains
/// for verified status recovery. Entries are dropped on successful verified
/// aggregation; the cap only bounds retention for never-recovered melts.
const FEDERATION_MAX_RETAINED_MELT_CHANGE_QUOTES: usize = 1_024;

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
        if self.member_fallback_timeout.is_zero() {
            return Err(Error::InvalidMintResponse(
                "federation member fallback timeout must be greater than zero".to_string(),
            ));
        }
        if self.member_request_timeout.is_zero() {
            return Err(Error::InvalidMintResponse(
                "federation member request timeout must be greater than zero".to_string(),
            ));
        }
        if self.quote_status_member_timeout.is_zero() {
            return Err(Error::InvalidMintResponse(
                "federation quote-status member timeout must be greater than zero".to_string(),
            ));
        }
        if self.fanout_concurrency == 0 {
            return Err(Error::InvalidMintResponse(
                "federation fanout concurrency must be greater than zero".to_string(),
            ));
        }
        if self.quote_visibility_attempts == 0 {
            return Err(Error::InvalidMintResponse(
                "federation quote visibility attempts must be greater than zero".to_string(),
            ));
        }
        if self.quote_visibility_retry_delay.is_zero() {
            return Err(Error::InvalidMintResponse(
                "federation quote visibility retry delay must be greater than zero".to_string(),
            ));
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShareAmountValidation {
    Exact,
    Change,
    Restore,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MeltChangeSignatureView {
    amount: Amount,
    keyset_id: Id,
    has_dleq: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MeltQuoteStatusView {
    method: PaymentMethod,
    quote: String,
    amount: Amount,
    fee_reserve: Amount,
    state: MeltQuoteState,
    payment_proof: Option<String>,
    request: Option<String>,
    unit: Option<CurrencyUnit>,
    change: Option<Vec<MeltChangeSignatureView>>,
}

#[derive(Debug)]
struct FederationMemberFailure {
    member_id: MemberId,
    error: Error,
    rejection: Option<ErrorResponse>,
}

fn into_wallet_error(error: Error) -> Error {
    match error {
        Error::MintErrorResponse(response) => Error::from(response),
        error => error,
    }
}

// A quorum can conclusively reject this request even when the error is not
// safe for wallet proof rollback (for example, the inputs are already spent).
fn is_terminal_member_rejection(error: &Error) -> bool {
    error.is_definitive_failure()
        || matches!(
            error,
            Error::TokenAlreadySpent | Error::BlindedMessageAlreadySigned
        )
}

impl FederationMemberFailure {
    fn new(member_id: MemberId, error: Error) -> Self {
        if let Error::MintErrorResponse(rejection) = error {
            let error = Error::from(rejection.clone());
            let rejection = is_terminal_member_rejection(&error).then_some(rejection);
            return Self {
                member_id,
                error,
                rejection,
            };
        }

        if is_terminal_member_rejection(&error) {
            let rejection = ErrorResponse::from(error);
            return Self {
                member_id,
                error: Error::from(rejection.clone()),
                rejection: Some(rejection),
            };
        }

        Self {
            member_id,
            error,
            rejection: None,
        }
    }
}

#[derive(Debug)]
struct FederationMemberResults<R> {
    responses: Vec<(MemberId, R)>,
    failures: Vec<FederationMemberFailure>,
}

impl<R> FederationMemberResults<R> {
    fn failure_summary(&self) -> String {
        self.failures
            .iter()
            .map(|failure| format!("member {}: {}", failure.member_id, failure.error))
            .collect::<Vec<_>>()
            .join("; ")
    }

    fn threshold_rejection(&self, threshold: usize) -> Option<ErrorResponse> {
        threshold_rejection(&self.failures, threshold).cloned()
    }

    fn catch_up_error(&self) -> Option<Error> {
        (!self.failures.is_empty()
            && self
                .failures
                .iter()
                .all(|failure| failure.error.is_federation_catch_up()))
        .then(|| Error::FederationCatchUp {
            detail: format!(
                "federation members did not finish catching up before the wallet retry deadline: {}",
                self.failure_summary()
            ),
        })
    }
}

fn threshold_rejection(
    failures: &[FederationMemberFailure],
    threshold: usize,
) -> Option<&ErrorResponse> {
    failures.iter().find_map(|candidate| {
        let rejection = candidate.rejection.as_ref()?;
        (failures
            .iter()
            .filter(|failure| failure.rejection.as_ref() == Some(rejection))
            .count()
            >= threshold)
            .then_some(rejection)
    })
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
    /// Create a wallet connector for a static federation roster.
    pub fn new(
        public_config: FederationConfig,
        member_connectors: MemberConnectors,
    ) -> Result<Self, Error> {
        Self::new_with_config(
            public_config,
            member_connectors,
            FederatedMintConnectorConfig::default(),
        )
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
        Self::from_public_config_urls_with_config(invite.config, config)
    }

    /// Create a wallet connector from public member URLs in a federation config.
    pub fn from_public_config_urls(public_config: FederationConfig) -> Result<Self, Error> {
        Self::from_public_config_urls_with_config(
            public_config,
            FederatedMintConnectorConfig::default(),
        )
    }

    /// Create a wallet connector from public member URLs and an explicit policy.
    pub fn from_public_config_urls_with_config(
        public_config: FederationConfig,
        config: FederatedMintConnectorConfig,
    ) -> Result<Self, Error> {
        public_config.validate()?;
        Self::from_validated_public_config_urls_with_config(public_config, config)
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
        let member_connectors = public_config
            .members
            .iter()
            .map(|(member_id, member)| {
                (
                    *member_id,
                    Arc::new(
                        HttpClient::new(member.public_mint_url.clone(), None)
                            .with_preserved_error_responses(),
                    ) as Arc<dyn MintConnector + Send + Sync>,
                )
            })
            .collect();
        Self::new_with_validated_config_and_member_cache(
            public_config,
            member_connectors,
            config,
            true,
        )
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
        let member_connectors = public_config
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
                        .with_preserved_error_responses(),
                    ) as Arc<dyn MintConnector + Send + Sync>,
                )
            })
            .collect();
        Self::new_with_validated_config_and_member_cache(
            public_config,
            member_connectors,
            config,
            true,
        )
    }

    /// Create a wallet connector with an explicit member-call policy.
    pub fn new_with_config(
        public_config: FederationConfig,
        member_connectors: MemberConnectors,
        config: FederatedMintConnectorConfig,
    ) -> Result<Self, Error> {
        public_config.validate()?;
        Self::new_with_validated_config(public_config, member_connectors, config)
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
        Self::new_with_validated_config_and_member_cache(
            public_config,
            member_connectors,
            config,
            false,
        )
    }

    fn new_with_validated_config_and_member_cache(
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
            melt_change_outputs: Arc::new(tokio::sync::RwLock::new(
                RetainedMeltChangeOutputs::default(),
            )),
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

    fn effective_fanout_concurrency(&self) -> usize {
        self.config
            .fanout_concurrency
            .min(self.member_connectors.len())
            .max(1)
    }

    fn websocket_member_id(&self, requested_url: &str) -> Option<MemberId> {
        let requested_url = url::Url::parse(requested_url).ok()?;
        self.public_config
            .members
            .iter()
            .find_map(|(member_id, member)| {
                (member_websocket_url(&member.public_mint_url).as_ref() == Some(&requested_url))
                    .then_some(*member_id)
            })
    }

    #[cfg(feature = "prometheus")]
    fn record_aggregation_failure(&self, operation: &str) {
        cdk_prometheus::METRICS.record_federation_aggregation_failure("wallet", operation);
    }

    async fn call_first_healthy_member<R, F, Fut>(
        &self,
        operation: &str,
        mut call_member: F,
    ) -> Result<R, Error>
    where
        F: FnMut(Arc<dyn MintConnector + Send + Sync>) -> Fut,
        Fut: std::future::Future<Output = Result<R, Error>>,
    {
        let mut failures = Vec::new();

        for (member_id, connector) in &self.member_connectors {
            match tokio::time::timeout(
                self.config.member_fallback_timeout,
                call_member(connector.clone()),
            )
            .await
            {
                Err(_) => failures.push(format!(
                    "member {}: timed out after {}s",
                    member_id,
                    self.config.member_fallback_timeout.as_secs()
                )),
                Ok(result) => match result {
                    Ok(response) => return Ok(response),
                    Err(err) if err.is_definitive_failure() => {
                        return Err(into_wallet_error(err));
                    }
                    Err(err) => failures.push(format!("member {}: {}", member_id, err)),
                },
            }
        }

        Err(Error::InvalidMintResponse(format!(
            "no healthy federation member accepted {}: {}",
            operation,
            failures.join("; ")
        )))
    }

    fn ordered_quote_creation_connectors(
        &self,
    ) -> Vec<(MemberId, Arc<dyn MintConnector + Send + Sync>)> {
        let member_connectors = &self.member_connectors;
        let mut ordered_connectors = Vec::with_capacity(member_connectors.len());
        if let Some(connector) = member_connectors.get(&self.quote_coordinator_member_id) {
            ordered_connectors.push((self.quote_coordinator_member_id, connector.clone()));
        }
        for (member_id, connector) in member_connectors {
            if *member_id != self.quote_coordinator_member_id {
                ordered_connectors.push((*member_id, connector.clone()));
            }
        }
        ordered_connectors
    }

    async fn collect_member_results<R, F, Fut, Stop>(
        &self,
        mut call_member: F,
        per_member_timeout: Option<Duration>,
        max_member_retries: u16,
        timeout_operation: &'static str,
        mut stop_after: Stop,
    ) -> FederationMemberResults<R>
    where
        F: FnMut(MemberId, Arc<dyn MintConnector + Send + Sync>) -> Fut,
        Fut: Future<Output = Result<R, Error>>,
        Stop: FnMut(&[(MemberId, R)], &[FederationMemberFailure]) -> bool,
    {
        let mut responses = Vec::new();
        let mut failures = Vec::new();
        let mut members = self.member_connectors.iter();
        let mut pending = FuturesUnordered::new();
        let concurrency = self
            .config
            .fanout_concurrency
            .min(self.member_connectors.len())
            .max(1);
        let start_call = |member_id: MemberId,
                          attempt: u16,
                          retry_delay: Option<Duration>,
                          fut: Fut| async move {
            if let Some(retry_delay) = retry_delay {
                tokio::time::sleep(retry_delay).await;
            }
            let result = match per_member_timeout {
                Some(timeout) => match tokio::time::timeout(timeout, fut).await {
                    Ok(result) => result,
                    Err(_) => Err(Error::InvalidMintResponse(format!(
                        "member {} {} timed out after {}s",
                        member_id,
                        timeout_operation,
                        timeout.as_secs()
                    ))),
                },
                None => fut.await,
            };
            (member_id, attempt, result)
        };

        while pending.len() < concurrency {
            let Some((member_id, connector)) = members.next() else {
                break;
            };
            pending.push(start_call(
                *member_id,
                0,
                None,
                call_member(*member_id, connector.clone()),
            ));
        }

        while let Some((member_id, attempt, result)) = pending.next().await {
            match result {
                Ok(response) => responses.push((member_id, response)),
                Err(err) => {
                    let catch_up_retry = err.is_federation_catch_up();
                    let retry_limit = if catch_up_retry {
                        max_member_retries.max(FEDERATION_CATCH_UP_MAX_RETRIES)
                    } else {
                        max_member_retries
                    };
                    if !err.is_definitive_failure() && attempt < retry_limit {
                        if let Some(connector) = self.member_connectors.get(&member_id).cloned() {
                            pending.push(start_call(
                                member_id,
                                attempt.saturating_add(1),
                                catch_up_retry.then_some(FEDERATION_CATCH_UP_RETRY_DELAY),
                                call_member(member_id, connector),
                            ));
                            continue;
                        }
                    }

                    failures.push(FederationMemberFailure::new(member_id, err));
                }
            }

            while pending.len() < concurrency {
                let Some((member_id, connector)) = members.next() else {
                    break;
                };
                pending.push(start_call(
                    *member_id,
                    0,
                    None,
                    call_member(*member_id, connector.clone()),
                ));
            }

            if members.len() == 0 && stop_after(&responses, &failures) {
                // Poll every already-scheduled member once before returning. This starts
                // the full default fanout without making threshold liveness wait for a
                // slow minority.
                while let Some((member_id, _, result)) = pending.next().now_or_never().flatten() {
                    match result {
                        Ok(response) => responses.push((member_id, response)),
                        Err(err) => failures.push(FederationMemberFailure::new(member_id, err)),
                    }
                }
                return FederationMemberResults {
                    responses,
                    failures,
                };
            }
        }

        FederationMemberResults {
            responses,
            failures,
        }
    }

    fn active_aggregate_keysets(&self) -> Vec<KeySet> {
        self.public_config
            .keysets
            .iter()
            .filter(|keyset| keyset.active)
            .map(federated_keyset_to_keyset)
            .collect()
    }

    fn aggregate_keyset_infos(&self) -> Vec<KeySetInfo> {
        self.public_config
            .keysets
            .iter()
            .map(federated_keyset_to_keyset_info)
            .collect()
    }

    fn aggregate_keyset(&self, keyset_id: Id) -> Result<KeySet, Error> {
        self.public_config
            .keysets
            .iter()
            .find(|keyset| keyset.id == keyset_id)
            .map(federated_keyset_to_keyset)
            .ok_or(Error::UnknownKeySet)
    }

    async fn validate_member_active_keysets(
        &self,
    ) -> Result<BTreeMap<MemberId, Arc<dyn MintConnector + Send + Sync>>, Error> {
        Ok(self
            .validate_member_active_keysets_with_mint_info()
            .await?
            .0)
    }

    fn record_member_active_keyset_result(
        &self,
        member_id: MemberId,
        result: Result<(MintInfo, Vec<KeySet>), Error>,
        valid_member_connectors: &mut BTreeMap<MemberId, Arc<dyn MintConnector + Send + Sync>>,
        valid_mint_infos: &mut BTreeMap<MemberId, MintInfo>,
        failures: &mut Vec<String>,
    ) -> bool {
        match result {
            Ok((mint_info, advertised)) => {
                let validation = self::validation::validate_member_mint_info_with_config_digest(
                    &self.public_config,
                    member_id,
                    &mint_info,
                    self.config_digest,
                )
                .and_then(|_| {
                    validate_member_active_keysets(&self.public_config, member_id, &advertised)
                });
                match validation {
                    Ok(()) => {
                        if let Some(connector) = self.member_connectors.get(&member_id) {
                            valid_member_connectors.insert(member_id, connector.clone());
                        }
                        valid_mint_infos.insert(member_id, mint_info);
                        true
                    }
                    Err(err) => {
                        failures.push(format!("member {}: {}", member_id, err));
                        false
                    }
                }
            }
            Err(err) => {
                failures.push(format!("member {}: {}", member_id, err));
                false
            }
        }
    }

    async fn validate_member_active_keysets_with_mint_info(
        &self,
    ) -> Result<
        (
            BTreeMap<MemberId, Arc<dyn MintConnector + Send + Sync>>,
            Option<MintInfo>,
        ),
        Error,
    > {
        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        if let Some(cached) = self.valid_member_connectors_cache.read().await.clone() {
            if cached.len() >= threshold {
                return Ok((cached, None));
            }
        }

        let mut valid_member_connectors = BTreeMap::new();
        let mut valid_members = 0usize;
        let mut valid_mint_infos = BTreeMap::new();
        let mut failures = Vec::new();
        let mut members = self.member_connectors.iter();
        let mut pending = FuturesUnordered::new();
        let concurrency = self.effective_fanout_concurrency();
        let member_request_timeout = self.config.member_request_timeout;
        let start_call = |member_id: MemberId, connector: Arc<dyn MintConnector + Send + Sync>| async move {
            let result = async {
                let mint_info =
                    tokio::time::timeout(member_request_timeout, connector.get_mint_info())
                        .await
                        .map_err(|_| {
                            Error::InvalidMintResponse(format!(
                                "member {} mint info request timed out after {}ms",
                                member_id,
                                member_request_timeout.as_millis()
                            ))
                        })??;
                let keysets =
                    tokio::time::timeout(member_request_timeout, connector.get_mint_keys())
                        .await
                        .map_err(|_| {
                            Error::InvalidMintResponse(format!(
                                "member {} mint key request timed out after {}ms",
                                member_id,
                                member_request_timeout.as_millis()
                            ))
                        })??;
                Ok::<_, Error>((mint_info, keysets))
            }
            .await;
            (member_id, result)
        };

        while pending.len() < concurrency {
            let Some((member_id, connector)) = members.next() else {
                break;
            };
            pending.push(start_call(*member_id, connector.clone()));
        }

        while let Some((member_id, result)) = pending.next().await {
            if self.record_member_active_keyset_result(
                member_id,
                result,
                &mut valid_member_connectors,
                &mut valid_mint_infos,
                &mut failures,
            ) {
                valid_members = valid_members.saturating_add(1);
            }

            if valid_members >= threshold {
                while let Some((member_id, result)) = pending.next().now_or_never().flatten() {
                    self.record_member_active_keyset_result(
                        member_id,
                        result,
                        &mut valid_member_connectors,
                        &mut valid_mint_infos,
                        &mut failures,
                    );
                }
                *self.valid_member_connectors_cache.write().await =
                    Some(valid_member_connectors.clone());
                let agreed_mint_info = select_threshold_mint_info(
                    valid_mint_infos
                        .iter()
                        .map(|(&member_id, info)| (member_id, info)),
                    threshold,
                );
                return Ok((valid_member_connectors, agreed_mint_info));
            }

            while pending.len() < concurrency {
                let Some((member_id, connector)) = members.next() else {
                    break;
                };
                pending.push(start_call(*member_id, connector.clone()));
            }
        }

        if valid_members < threshold {
            return Err(Error::InvalidMintResponse(format!(
                "insufficient federation keyset advertisements: required {}, received {}, failures: {}",
                threshold,
                valid_members,
                failures.join("; ")
            )));
        }

        *self.valid_member_connectors_cache.write().await = Some(valid_member_connectors.clone());
        let agreed_mint_info = select_threshold_mint_info(
            valid_mint_infos
                .iter()
                .map(|(&member_id, info)| (member_id, info)),
            threshold,
        );
        Ok((valid_member_connectors, agreed_mint_info))
    }

    async fn collect_mint_responses<F, Fut>(
        &self,
        outputs: &[BlindedMessage],
        amount_validation: ShareAmountValidation,
        mut call_member: F,
    ) -> Result<MintResponse, Error>
    where
        F: FnMut(Arc<dyn MintConnector + Send + Sync>) -> Fut,
        Fut: Future<Output = Result<MintResponse, Error>>,
    {
        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        let mut aggregate = None;
        let mut verifier = RequestShareVerification::new(self, amount_validation);
        let results = self
            .collect_member_results(
                |_member_id, connector| call_member(connector),
                Some(self.config.member_request_timeout),
                self.config.member_request_max_retries,
                "mint request",
                |responses, failures| {
                    if responses.len() >= threshold {
                        aggregate = verifier.aggregate(outputs, responses).ok();
                    }
                    aggregate.is_some() || threshold_rejection(failures, threshold).is_some()
                },
            )
            .await;

        // Rejection may stop collection before the final ready responses are drained.
        // Only try those responses when collection did not already produce an aggregate.
        if aggregate.is_none() && results.responses.len() >= threshold {
            aggregate = verifier.aggregate(outputs, &results.responses).ok();
        }
        if let Some(response) = aggregate {
            return Ok(response);
        }

        if let Some(rejection) = results.threshold_rejection(threshold) {
            return Err(Error::from(rejection));
        }

        if let Some(catch_up_error) = results.catch_up_error() {
            return Err(catch_up_error);
        }

        Err(Error::InvalidMintResponse(format!(
            "insufficient federation signature shares: required {}, received {}, failures: {}",
            threshold,
            results.responses.len(),
            results.failure_summary()
        )))
    }

    async fn collect_melt_responses<F, Fut>(
        &self,
        outputs: Option<&[BlindedMessage]>,
        mut call_member: F,
    ) -> Result<MeltQuoteResponse<String>, Error>
    where
        F: FnMut(Arc<dyn MintConnector + Send + Sync>) -> Fut,
        Fut: Future<Output = Result<MeltQuoteResponse<String>, Error>>,
    {
        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        let mut aggregate = None;
        let mut verifier = RequestShareVerification::new(self, ShareAmountValidation::Change);
        let results = self
            .collect_member_results(
                |_member_id, connector| call_member(connector),
                Some(self.config.member_request_timeout),
                self.config.member_request_max_retries,
                "melt request",
                |responses, failures| {
                    let Some(group) = owned_matching_melt_response_group(responses, threshold)
                    else {
                        return threshold_rejection(failures, threshold).is_some();
                    };
                    aggregate = Some(self.aggregate_melt_response_with_verifier(
                        outputs,
                        &group,
                        &mut verifier,
                    ));
                    aggregate.as_ref().is_some_and(Result::is_ok)
                        || threshold_rejection(failures, threshold).is_some()
                },
            )
            .await;

        // Ready responses drained after a rejection may still provide a valid result.
        if !aggregate.as_ref().is_some_and(Result::is_ok) {
            if let Some(group) = owned_matching_melt_response_group(&results.responses, threshold) {
                aggregate = Some(self.aggregate_melt_response_with_verifier(
                    outputs,
                    &group,
                    &mut verifier,
                ));
            }
        }
        let aggregation_failure = match aggregate {
            Some(Ok(response)) => return Ok(response),
            Some(Err(error)) => Some(error.to_string()),
            None => None,
        };

        if let Some(rejection) = results.threshold_rejection(threshold) {
            return Err(Error::from(rejection));
        }

        Err(Error::InvalidMintResponse(format!(
            "insufficient federation melt responses: required {}, received {}, failures: {}, aggregation: {}",
            threshold,
            results.responses.len(),
            results.failure_summary(),
            aggregation_failure.as_deref().unwrap_or("no matching threshold")
        )))
    }

    async fn collect_restore_responses<F, Fut>(
        &self,
        requested_outputs: &[BlindedMessage],
        mut call_member: F,
    ) -> Result<RestoreResponse, Error>
    where
        F: FnMut(Arc<dyn MintConnector + Send + Sync>) -> Fut,
        Fut: Future<Output = Result<RestoreResponse, Error>>,
    {
        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        let mut aggregate = None;
        let mut verifier = RequestShareVerification::new(self, ShareAmountValidation::Restore);
        let results = self
            .collect_member_results(
                |_member_id, connector| call_member(connector),
                Some(self.config.member_request_timeout),
                self.config.member_request_max_retries,
                "restore request",
                |responses, _failures| {
                    if responses.len() >= threshold {
                        aggregate = Some(self.aggregate_restore_response_with_verifier(
                            requested_outputs,
                            responses,
                            &mut verifier,
                        ));
                    }
                    aggregate.as_ref().is_some_and(Result::is_ok)
                },
            )
            .await;

        if !aggregate.as_ref().is_some_and(Result::is_ok) && results.responses.len() >= threshold {
            aggregate = Some(self.aggregate_restore_response_with_verifier(
                requested_outputs,
                &results.responses,
                &mut verifier,
            ));
        }

        if let Some(response) = aggregate {
            return response;
        }

        Err(Error::InvalidMintResponse(format!(
            "insufficient federation restore responses: required {}, received {}, failures: {}",
            threshold,
            results.responses.len(),
            results.failure_summary()
        )))
    }

    async fn collect_melt_quote_status_responses<F, Fut>(
        &self,
        quote_id: &str,
        mut call_member: F,
    ) -> Result<MeltQuoteResponse<String>, Error>
    where
        F: FnMut(Arc<dyn MintConnector + Send + Sync>) -> Fut,
        Fut: Future<Output = Result<MeltQuoteResponse<String>, Error>>,
    {
        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        let retained_outputs = self.melt_change_outputs.read().await.get(quote_id).cloned();
        let mut aggregate = None;
        let mut verifier = RequestShareVerification::new(self, ShareAmountValidation::Change);
        let results = self
            .collect_member_results(
                |_member_id, connector| call_member(connector),
                Some(self.config.quote_status_member_timeout),
                self.config.member_request_max_retries,
                "melt quote status",
                |responses, _failures| {
                    if responses.len() >= threshold {
                        aggregate = Some(self.aggregate_melt_quote_status_response_with_verifier(
                            retained_outputs.as_deref(),
                            responses,
                            &mut verifier,
                        ));
                    }
                    aggregate.as_ref().is_some_and(Result::is_ok)
                },
            )
            .await;

        if !aggregate.as_ref().is_some_and(Result::is_ok) && results.responses.len() >= threshold {
            aggregate = Some(self.aggregate_melt_quote_status_response_with_verifier(
                retained_outputs.as_deref(),
                &results.responses,
                &mut verifier,
            ));
        }

        if let Some(outcome) = aggregate {
            let (response, evict_change, omitted_unverified_change) = outcome?;
            if omitted_unverified_change {
                tracing::warn!(
                    quote_id,
                    "omitting unverified federation melt status change; recover it from persisted outputs"
                );
            }
            if evict_change {
                self.melt_change_outputs.write().await.remove(quote_id);
            }
            return Ok(response);
        }

        Err(Error::InvalidMintResponse(format!(
            "insufficient federation melt quote status responses: required {}, received {}, failures: {}",
            threshold,
            results.responses.len(),
            results.failure_summary()
        )))
    }

    async fn collect_mint_quote_status_responses<F, Fut>(
        &self,
        mut call_member: F,
    ) -> Result<Vec<(MemberId, MintQuoteResponse<String>)>, Error>
    where
        F: FnMut(Arc<dyn MintConnector + Send + Sync>) -> Fut,
        Fut: Future<Output = Result<MintQuoteResponse<String>, Error>>,
    {
        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        let results = self
            .collect_member_results(
                |_member_id, connector| call_member(connector),
                Some(self.config.quote_status_member_timeout),
                self.config.member_request_max_retries,
                "mint quote status",
                |responses, _failures| {
                    has_threshold_matching_mint_quote_status(responses, threshold)
                },
            )
            .await;

        if results.responses.len() >= threshold {
            return Ok(results.responses);
        }

        Err(Error::InvalidMintResponse(format!(
            "insufficient federation mint quote status responses: required {}, received {}, failures: {}",
            threshold,
            results.responses.len(),
            results.failure_summary()
        )))
    }

    async fn collect_batch_mint_quote_status_responses<F, Fut>(
        &self,
        expected_count: usize,
        mut call_member: F,
    ) -> Result<Vec<MintQuoteResponse<String>>, Error>
    where
        F: FnMut(Arc<dyn MintConnector + Send + Sync>) -> Fut,
        Fut: Future<Output = Result<Vec<MintQuoteResponse<String>>, Error>>,
    {
        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        let mut aggregate = None;
        let results = self
            .collect_member_results(
                |_member_id, connector| call_member(connector),
                Some(self.config.quote_status_member_timeout),
                self.config.member_request_max_retries,
                "batch mint quote status",
                |responses, _failures| {
                    if responses.len() >= threshold {
                        aggregate =
                            Some(self.aggregate_batch_mint_quote_status_response(
                                expected_count,
                                responses,
                            ));
                    }
                    aggregate.as_ref().is_some_and(Result::is_ok)
                },
            )
            .await;

        if !aggregate.as_ref().is_some_and(Result::is_ok) && results.responses.len() >= threshold {
            aggregate = Some(
                self.aggregate_batch_mint_quote_status_response(expected_count, &results.responses),
            );
        }

        if let Some(response) = aggregate {
            return response;
        }

        Err(Error::InvalidMintResponse(format!(
            "insufficient federation batch mint quote status responses: required {}, received {}, failures: {}",
            threshold,
            results.responses.len(),
            results.failure_summary()
        )))
    }

    async fn collect_check_state_responses<F, Fut>(
        &self,
        request: &CheckStateRequest,
        mut call_member: F,
    ) -> Result<Vec<(MemberId, CheckStateResponse)>, Error>
    where
        F: FnMut(Arc<dyn MintConnector + Send + Sync>) -> Fut,
        Fut: Future<Output = Result<CheckStateResponse, Error>>,
    {
        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        let results = self
            .collect_member_results(
                |_member_id, connector| call_member(connector),
                Some(self.config.member_request_timeout),
                self.config.member_request_max_retries,
                "check-state request",
                |responses, _failures| {
                    responses.len() >= threshold
                        && self
                            .aggregate_check_state_response(request, responses)
                            .is_ok()
                },
            )
            .await;

        if results.responses.len() >= threshold {
            self.aggregate_check_state_response(request, &results.responses)?;
            return Ok(results.responses);
        }

        Err(Error::InvalidMintResponse(format!(
            "insufficient federation check-state responses: required {}, received {}, failures: {}",
            threshold,
            results.responses.len(),
            results.failure_summary()
        )))
    }

    async fn verify_quote_visible_to_threshold<T, F, Fut>(
        &self,
        quote_kind: &'static str,
        mut visibility_check: F,
    ) -> Result<T, Error>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, Error>>,
    {
        let mut last_error = None;
        for attempt in 1..=self.config.quote_visibility_attempts {
            match visibility_check().await {
                Ok(verified) => return Ok(verified),
                Err(err) => {
                    last_error = Some(err);
                    if attempt < self.config.quote_visibility_attempts {
                        tokio::time::sleep(self.config.quote_visibility_retry_delay).await;
                    }
                }
            }
        }

        Err(Error::InvalidMintResponse(format!(
            "federation {} quote was not threshold-visible after {} attempts: {}",
            quote_kind,
            self.config.quote_visibility_attempts,
            last_error
                .map(|err| err.to_string())
                .unwrap_or_else(|| "no status response".to_string())
        )))
    }

    async fn verify_mint_quote_visible_to_threshold(
        &self,
        request: &MintQuoteRequest,
        response: &MintQuoteResponse<String>,
    ) -> Result<MintQuoteResponse<String>, Error> {
        self.verify_quote_visible_to_threshold("mint", || {
            self.mint_quote_visibility_check(request, response)
        })
        .await
    }

    async fn create_quote_with_fallback<R, F, Fut, Validate, Verify, VerifyFut>(
        &self,
        kind: &'static str,
        mut call_member: F,
        validate: Validate,
        mut verify_visible: Verify,
    ) -> Result<R, Error>
    where
        F: FnMut(Arc<dyn MintConnector + Send + Sync>) -> Fut,
        Fut: Future<Output = Result<R, Error>>,
        Validate: Fn(&R) -> Result<(), Error>,
        Verify: FnMut(R) -> VerifyFut,
        VerifyFut: Future<Output = Result<R, Error>>,
    {
        let mut failures = Vec::new();
        for (member_id, connector) in self.ordered_quote_creation_connectors() {
            match tokio::time::timeout(
                self.config.member_fallback_timeout,
                call_member(connector.clone()),
            )
            .await
            {
                Ok(Ok(response)) => match validate(&response) {
                    Ok(()) => match verify_visible(response).await {
                        Ok(verified_response) => return Ok(verified_response),
                        Err(error) => failures.push(format!("member {member_id}: {error}")),
                    },
                    Err(error) => failures.push(format!("member {member_id}: {error}")),
                },
                Ok(Err(error)) if error.is_definitive_failure() => {
                    return Err(into_wallet_error(error))
                }
                Ok(Err(error)) => failures.push(format!("member {member_id}: {error}")),
                Err(_) => failures.push(format!(
                    "member {member_id}: timed out after {}s",
                    self.config.member_fallback_timeout.as_secs()
                )),
            }
        }
        Err(Error::InvalidMintResponse(format!(
            "no healthy federation member accepted {kind} quote creation: {}",
            failures.join("; ")
        )))
    }

    async fn create_mint_quote(
        &self,
        request: MintQuoteRequest,
    ) -> Result<MintQuoteResponse<String>, Error> {
        self.create_quote_with_fallback(
            "mint",
            |connector| {
                let request = request.clone();
                async move { connector.post_mint_quote(request).await }
            },
            |response| validate_mint_quote_response(&request, response),
            |response| {
                let request = request.clone();
                async move {
                    self.verify_mint_quote_visible_to_threshold(&request, &response)
                        .await
                }
            },
        )
        .await
    }

    async fn create_melt_quote(
        &self,
        request: MeltQuoteRequest,
    ) -> Result<MeltQuoteCreateResponse<String>, Error> {
        self.create_quote_with_fallback(
            "melt",
            |connector| {
                let request = request.clone();
                async move { connector.post_melt_quote(request).await }
            },
            |response| validate_melt_quote_response(&request, response),
            |response| {
                let request = request.clone();
                async move {
                    self.verify_melt_quote_visible_to_threshold(&request, &response)
                        .await
                }
            },
        )
        .await
    }

    async fn mint_quote_visibility_check(
        &self,
        request: &MintQuoteRequest,
        response: &MintQuoteResponse<String>,
    ) -> Result<MintQuoteResponse<String>, Error> {
        let method = response.method();
        let quote_id = response.quote().to_string();
        let member_responses = self
            .collect_mint_quote_status_responses(|connector| {
                let method = method.clone();
                let quote_id = quote_id.clone();
                async move { connector.get_mint_quote_status(method, &quote_id).await }
            })
            .await?;
        let visible_response = self.aggregate_mint_quote_status_response(&member_responses)?;
        validate_mint_quote_response(request, &visible_response)?;
        if !mint_quote_creation_matches_visible(response, &visible_response) {
            return Err(Error::InvalidMintResponse(
                "federation quote visibility disagreed with coordinator response".to_string(),
            ));
        }

        Ok(visible_response)
    }

    async fn verify_melt_quote_visible_to_threshold(
        &self,
        request: &MeltQuoteRequest,
        response: &MeltQuoteCreateResponse<String>,
    ) -> Result<MeltQuoteCreateResponse<String>, Error> {
        self.verify_quote_visible_to_threshold("melt", || {
            self.melt_quote_visibility_check(request, response)
        })
        .await
    }

    async fn melt_quote_visibility_check(
        &self,
        request: &MeltQuoteRequest,
        response: &MeltQuoteCreateResponse<String>,
    ) -> Result<MeltQuoteCreateResponse<String>, Error> {
        let method = response.method();
        let quote_id = response.quote().ok_or_else(|| {
            Error::InvalidMintResponse(
                "federation melt quote creation response omitted its quote id".to_string(),
            )
        })?;
        let visible_response = self
            .collect_melt_quote_status_responses(quote_id, |connector| {
                let method = method.clone();
                let quote_id = quote_id.clone();
                async move { connector.get_melt_quote_status(method, &quote_id).await }
            })
            .await?;
        let visible_create = melt_quote_create_response_from_status(visible_response);
        validate_melt_quote_response(request, &visible_create)?;
        if !melt_quote_creation_matches_visible(response, &visible_create) {
            return Err(Error::InvalidMintResponse(
                "federation melt quote visibility disagreed with coordinator response".to_string(),
            ));
        }

        Ok(visible_create)
    }

    fn valid_member_share_set(
        &self,
        outputs: &[BlindedMessage],
        member_id: MemberId,
        response: &MintResponse,
        amount_validation: ShareAmountValidation,
    ) -> Result<VerifiedMemberShares, Error> {
        // NUT-08 signs the prefix needed for actual change. Mint and restore
        // responses must still cover every corresponding output exactly.
        let valid_length = match amount_validation {
            ShareAmountValidation::Change => response.signatures.len() <= outputs.len(),
            ShareAmountValidation::Exact | ShareAmountValidation::Restore => {
                response.signatures.len() == outputs.len()
            }
        };
        if !valid_length {
            return Err(Error::InvalidMintResponse(format!(
                "member {} returned {} signature shares for {} outputs",
                member_id,
                response.signatures.len(),
                outputs.len()
            )));
        }

        let mut metadata = Vec::with_capacity(outputs.len());
        let mut shares = Vec::with_capacity(outputs.len());
        let mut blinded_messages = Vec::with_capacity(outputs.len());
        let mut public_shares = Vec::with_capacity(outputs.len());
        for (output, signature) in outputs.iter().zip(response.signatures.iter()) {
            validate_signature_metadata(signature, output, member_id, amount_validation)?;

            let mut signed_output = output.clone();
            signed_output.amount = signature.amount;
            signed_output.keyset_id = signature.keyset_id;
            let keyset = match amount_validation {
                ShareAmountValidation::Exact | ShareAmountValidation::Change => {
                    self.public_config.validate_blinded_output(&signed_output)?
                }
                ShareAmountValidation::Restore => self
                    .public_config
                    .validate_blinded_restore_output(&signed_output)?,
            };
            let public_share = keyset
                .public_shares
                .get(&member_id)
                .ok_or(FederationError::MissingPublicShares {
                    keyset_id: keyset.id,
                    member_id,
                })?
                .get(&signature.amount)
                .ok_or(FederationError::MissingPublicShareAmount {
                    keyset_id: keyset.id,
                    member_id,
                    amount: signature.amount,
                })?;
            let blinded_message = output.blinded_secret.as_bls_g1()?;
            let share =
                BlsBlindSignatureShare::new(member_id.to_bls_signer_id(), signature.c.as_bls_g1()?);

            metadata.push((signature.amount, signature.keyset_id));
            shares.push(share);
            blinded_messages.push(blinded_message);
            public_shares.push(*public_share);
        }

        let batch_started_at = Instant::now();
        let batch_verification =
            batch_verify_blind_signature_shares(&shares, &blinded_messages, &public_shares);
        record_wallet_performance_stage(
            "member_share_batch_verification",
            batch_started_at,
            shares.len(),
            batch_verification.as_ref().is_ok_and(|verified| *verified),
        );
        if !batch_verification? {
            let scalar_started_at = Instant::now();
            let scalar_verification = (|| {
                for (((share, blinded_message), public_share), (amount, keyset_id)) in shares
                    .iter()
                    .zip(&blinded_messages)
                    .zip(&public_shares)
                    .zip(&metadata)
                {
                    if !verify_blind_signature_share(share, blinded_message, public_share)? {
                        return Err(Error::InvalidMintResponse(format!(
                            "member {} returned an invalid signature share for keyset {} amount {}",
                            member_id, keyset_id, amount
                        )));
                    }
                }
                Ok(())
            })();
            record_wallet_performance_stage(
                "member_share_scalar_fallback",
                scalar_started_at,
                shares.len(),
                scalar_verification.is_ok(),
            );
            scalar_verification?;

            return Err(Error::InvalidMintResponse(format!(
                "member {} signature-share batch verification failed",
                member_id
            )));
        }

        Ok(VerifiedMemberShares { metadata, shares })
    }

    fn aggregate_melt_response_with_verifier(
        &self,
        outputs: Option<&[BlindedMessage]>,
        member_responses: &[(MemberId, MeltQuoteResponse<String>)],
        verifier: &mut RequestShareVerification<'_>,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        let (_, first_response) = member_responses.first().ok_or_else(|| {
            Error::InvalidMintResponse("missing federation melt responses".to_string())
        })?;
        for (member_id, response) in member_responses.iter().skip(1) {
            validate_melt_response_metadata(first_response, response, *member_id)?;
        }

        let Some(first_change) = first_response.change() else {
            for (member_id, response) in member_responses {
                if response.change().is_some() {
                    return Err(Error::InvalidMintResponse(format!(
                        "member {} returned melt change when the threshold set did not",
                        member_id
                    )));
                }
            }
            return Ok(first_response.clone());
        };

        let outputs = outputs.ok_or_else(|| {
            Error::InvalidMintResponse(
                "federation member returned melt change without requested change outputs"
                    .to_string(),
            )
        })?;
        self.public_config
            .validate_blinded_change_outputs(outputs)?;

        if first_change.is_empty() {
            for (member_id, response) in member_responses {
                match response.change() {
                    Some(change) if change.is_empty() => (),
                    _ => {
                        return Err(Error::InvalidMintResponse(format!(
                            "member {} returned mismatched empty melt change",
                            member_id
                        )))
                    }
                }
            }
            return Ok(first_response.clone());
        }

        let mut change_responses = Vec::with_capacity(member_responses.len());
        for (member_id, response) in member_responses {
            let change = response.change().cloned().ok_or_else(|| {
                Error::InvalidMintResponse(format!(
                    "member {} did not return melt change signatures",
                    member_id
                ))
            })?;
            change_responses.push((*member_id, MintResponse { signatures: change }));
        }

        let aggregate_change = verifier.aggregate(outputs, &change_responses)?;
        let mut response = first_response.clone();
        set_melt_response_change(&mut response, Some(aggregate_change.signatures));

        Ok(response)
    }

    fn aggregate_mint_quote_status_response(
        &self,
        member_responses: &[(MemberId, MintQuoteResponse<String>)],
    ) -> Result<MintQuoteResponse<String>, Error> {
        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        let groups = group_by_view(member_responses, |(member_id, response)| {
            mint_quote_status_consensus_view(*member_id, response)
        });

        first_quorum(groups, threshold)
            .and_then(|(_, members)| members.first().map(|(_, response)| response.clone()))
            .ok_or_else(|| {
                Error::InvalidMintResponse(format!(
                    "insufficient matching federation mint quote status responses: required {}",
                    threshold
                ))
            })
    }

    fn aggregate_batch_mint_quote_status_response(
        &self,
        expected_count: usize,
        member_responses: &[(MemberId, Vec<MintQuoteResponse<String>>)],
    ) -> Result<Vec<MintQuoteResponse<String>>, Error> {
        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        let groups = group_by_view(member_responses, |(member_id, response)| {
            if response.len() != expected_count {
                return Err(Error::InvalidMintResponse(format!(
                    "member {} returned {} batch mint quote statuses for {} requested quotes",
                    member_id,
                    response.len(),
                    expected_count
                )));
            }
            response
                .iter()
                .map(|response| mint_quote_status_consensus_view(*member_id, response))
                .collect::<Result<Vec<_>, _>>()
        });

        first_quorum(groups, threshold)
            .and_then(|(_, members)| members.first().map(|(_, response)| response.clone()))
            .ok_or_else(|| {
                Error::InvalidMintResponse(format!(
                    "insufficient matching federation batch mint quote status responses: required {}",
                    threshold
                ))
            })
    }

    fn aggregate_melt_quote_status_response_with_verifier(
        &self,
        retained_outputs: Option<&[BlindedMessage]>,
        member_responses: &[(MemberId, MeltQuoteResponse<String>)],
        verifier: &mut RequestShareVerification<'_>,
    ) -> Result<(MeltQuoteResponse<String>, bool, bool), Error> {
        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        let matching_responses = matching_melt_quote_status_group(member_responses, threshold)
            .ok_or_else(|| {
                Error::InvalidMintResponse(format!(
                    "insufficient matching federation melt quote status responses: required {}",
                    threshold
                ))
            })?;
        let first_response = matching_responses
            .first()
            .map(|(_, response)| *response)
            .ok_or_else(|| {
                Error::InvalidMintResponse(
                    "missing federation melt quote status responses".to_string(),
                )
            })?;
        for (member_id, response) in matching_responses.iter().skip(1) {
            validate_melt_response_metadata(first_response, response, *member_id)?;
        }

        let is_terminal_state = matches!(
            first_response.state(),
            MeltQuoteState::Paid | MeltQuoteState::Failed | MeltQuoteState::Unpaid
        );

        let Some(first_change) = first_response.change() else {
            for (member_id, response) in &matching_responses {
                if response.change().is_some() {
                    return Err(Error::InvalidMintResponse(format!(
                        "member {} returned melt status change when the threshold set did not",
                        member_id
                    )));
                }
            }
            return Ok((first_response.clone(), is_terminal_state, false));
        };

        if first_change.is_empty() {
            for (member_id, response) in &matching_responses {
                match response.change() {
                    Some(change) if change.is_empty() => (),
                    _ => {
                        return Err(Error::InvalidMintResponse(format!(
                            "member {} returned mismatched empty melt status change",
                            member_id
                        )))
                    }
                }
            }
            return Ok((first_response.clone(), is_terminal_state, false));
        }

        // When the original blinded change outputs are retained from the melt
        // request, verify every member share against them and ignore invalid
        // members until a valid threshold remains. One malformed or invalid
        // share must not poison an honest threshold.
        if let Some(outputs) = retained_outputs {
            let change_responses = matching_responses
                .iter()
                .map(|(member_id, response)| {
                    response
                        .change()
                        .cloned()
                        .map(|signatures| (*member_id, MintResponse { signatures }))
                })
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| {
                    Error::InvalidMintResponse(
                        "member did not return melt status change signatures".to_string(),
                    )
                })?;
            let aggregate_change = verifier.aggregate(outputs, &change_responses)?;
            let mut response = first_response.clone();
            set_melt_response_change(&mut response, Some(aggregate_change.signatures));
            return Ok((response, true, false));
        }

        // A rebuilt connector does not possess the original blinded outputs,
        // so it cannot authenticate member shares. Preserve the threshold-paid
        // status but omit unverified change. Wallet saga recovery persists the
        // exact blinded messages before submission and restores them through
        // the output-bound restore path.
        let mut response = first_response.clone();
        set_melt_response_change(&mut response, None);

        Ok((response, false, true))
    }

    fn aggregate_restore_response_with_verifier(
        &self,
        requested_outputs: &[BlindedMessage],
        member_responses: &[(MemberId, RestoreResponse)],
        verifier: &mut RequestShareVerification<'_>,
    ) -> Result<RestoreResponse, Error> {
        self.public_config
            .validate_blinded_restore_outputs(requested_outputs)?;
        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        let matching_responses =
            matching_restore_response_group(requested_outputs, member_responses, threshold)?;
        let first_response = matching_responses
            .first()
            .map(|(_, response)| *response)
            .ok_or_else(|| {
                Error::InvalidMintResponse("missing federation restore responses".to_string())
            })?;

        let restore_share_responses = matching_responses
            .iter()
            .map(|(member_id, response)| {
                (
                    *member_id,
                    MintResponse {
                        signatures: response.signatures.clone(),
                    },
                )
            })
            .collect::<Vec<_>>();
        let aggregate = verifier.aggregate(&first_response.outputs, &restore_share_responses)?;

        Ok(RestoreResponse {
            outputs: first_response.outputs.clone(),
            signatures: aggregate.signatures,
        })
    }

    fn aggregate_check_state_response(
        &self,
        request: &CheckStateRequest,
        member_responses: &[(MemberId, CheckStateResponse)],
    ) -> Result<CheckStateResponse, Error> {
        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        let groups = group_by_view(member_responses, |(member_id, response)| {
            validate_check_state_response(request, response, *member_id)?;
            Ok(response.states.clone())
        });

        first_quorum(groups, threshold)
            .and_then(|(_, members)| members.first().map(|(_, response)| response.clone()))
            .ok_or_else(|| {
                Error::InvalidMintResponse(format!(
                    "insufficient matching federation check-state responses: required {}",
                    threshold
                ))
            })
    }
}

/// Groups `items` by the view `view_of` computes, keeping first-seen order.
///
/// Member responses are grouped by the part that must agree for a quorum.
/// Responses whose `view_of` returns an error are logged and skipped so up to
/// `n - threshold` malformed member responses cannot poison an honest quorum.
fn group_by_view<T, V, I, F>(items: I, mut view_of: F) -> Vec<(V, Vec<T>)>
where
    I: IntoIterator<Item = T>,
    V: PartialEq,
    F: FnMut(&T) -> Result<V, Error>,
{
    let mut groups: Vec<(V, Vec<T>)> = Vec::new();
    for item in items {
        let view = match view_of(&item) {
            Ok(view) => view,
            Err(err) => {
                tracing::warn!("ignoring invalid federation member response: {}", err);
                continue;
            }
        };
        match groups.iter().position(|(candidate, _)| *candidate == view) {
            Some(index) => groups[index].1.push(item),
            None => groups.push((view, vec![item])),
        }
    }
    groups
}

/// The first group, in first-seen order, with at least `threshold` members.
fn first_quorum<V, T>(groups: Vec<(V, Vec<T>)>, threshold: usize) -> Option<(V, Vec<T>)> {
    groups
        .into_iter()
        .find(|(_, members)| members.len() >= threshold)
}

fn mint_quote_status_consensus_view(
    member_id: MemberId,
    response: &MintQuoteResponse<String>,
) -> Result<serde_json::Value, Error> {
    let mut response = response.clone();
    match &mut response {
        MintQuoteResponse::Bolt11(response) => response.updated_at = 0,
        MintQuoteResponse::Bolt12(response) => response.updated_at = 0,
        MintQuoteResponse::Onchain(response) => response.updated_at = 0,
        MintQuoteResponse::Custom { response, .. } => response.updated_at = 0,
    }
    serde_json::to_value(response).map_err(|err| {
        Error::InvalidMintResponse(format!(
            "member {} returned unserializable mint quote status response: {}",
            member_id, err
        ))
    })
}

fn validate_mint_quote_response(
    request: &MintQuoteRequest,
    response: &MintQuoteResponse<String>,
) -> Result<(), Error> {
    if response.quote().is_empty()
        || response.request().is_empty()
        || response.method() != request.method()
    {
        return Err(Error::InvalidMintResponse(
            "federation member returned an unusable mint quote or a different method".to_string(),
        ));
    }
    let matches_request = match (request, response) {
        (MintQuoteRequest::Bolt11(req), MintQuoteResponse::Bolt11(resp)) => {
            resp.unit.as_ref().is_none_or(|unit| unit == &req.unit)
                && resp.amount.is_none_or(|amount| amount == req.amount)
                && (req.pubkey.is_none() || resp.pubkey == req.pubkey)
        }
        (MintQuoteRequest::Bolt12(req), MintQuoteResponse::Bolt12(resp)) => {
            resp.unit == req.unit
                && (req.amount.is_none() || resp.amount == req.amount)
                && resp.pubkey == req.pubkey
        }
        (MintQuoteRequest::Onchain(req), MintQuoteResponse::Onchain(resp)) => {
            resp.unit == req.unit && resp.pubkey == req.pubkey
        }
        (
            MintQuoteRequest::Custom {
                method,
                request: req,
            },
            MintQuoteResponse::Custom {
                method: resp_method,
                response: resp,
            },
        ) => {
            method == resp_method
                && resp.unit.as_ref().is_none_or(|unit| unit == &req.unit)
                && (req.amount.is_none() || resp.amount == req.amount)
                && (req.pubkey.is_none() || resp.pubkey == req.pubkey)
        }
        _ => false,
    };
    if !matches_request {
        return Err(Error::InvalidMintResponse(
            "federation mint quote response does not match requested terms".to_string(),
        ));
    }
    Ok(())
}

fn mint_quote_creation_matches_visible(
    created: &MintQuoteResponse<String>,
    visible: &MintQuoteResponse<String>,
) -> bool {
    match (created, visible) {
        (MintQuoteResponse::Bolt11(a), MintQuoteResponse::Bolt11(b)) => {
            a.quote == b.quote
                && a.request == b.request
                && a.amount == b.amount
                && a.unit == b.unit
                && a.expiry == b.expiry
                && a.pubkey == b.pubkey
        }
        (MintQuoteResponse::Bolt12(a), MintQuoteResponse::Bolt12(b)) => {
            a.quote == b.quote
                && a.request == b.request
                && a.amount == b.amount
                && a.unit == b.unit
                && a.expiry == b.expiry
                && a.pubkey == b.pubkey
        }
        (MintQuoteResponse::Onchain(a), MintQuoteResponse::Onchain(b)) => {
            a.quote == b.quote
                && a.request == b.request
                && a.unit == b.unit
                && a.expiry == b.expiry
                && a.pubkey == b.pubkey
        }
        (
            MintQuoteResponse::Custom {
                method: ma,
                response: a,
            },
            MintQuoteResponse::Custom {
                method: mb,
                response: b,
            },
        ) => {
            ma == mb
                && a.quote == b.quote
                && a.request == b.request
                && a.method == b.method
                && a.amount == b.amount
                && a.unit == b.unit
                && a.expiry == b.expiry
                && a.pubkey == b.pubkey
                && a.extra == b.extra
        }
        _ => false,
    }
}

fn melt_quote_create_response_from_status(
    response: MeltQuoteResponse<String>,
) -> MeltQuoteCreateResponse<String> {
    match response {
        MeltQuoteResponse::Bolt11(r) => MeltQuoteCreateResponse::Bolt11(r),
        MeltQuoteResponse::Bolt12(r) => MeltQuoteCreateResponse::Bolt12(r),
        MeltQuoteResponse::Onchain(r) => MeltQuoteCreateResponse::Onchain(r),
        MeltQuoteResponse::Custom(r) => MeltQuoteCreateResponse::Custom(r),
    }
}

fn melt_quote_creation_matches_visible(
    created: &MeltQuoteCreateResponse<String>,
    visible: &MeltQuoteCreateResponse<String>,
) -> bool {
    match (created, visible) {
        (MeltQuoteCreateResponse::Bolt11(a), MeltQuoteCreateResponse::Bolt11(b)) => {
            a.quote == b.quote
                && a.amount == b.amount
                && a.fee_reserve == b.fee_reserve
                && a.expiry == b.expiry
                && a.request == b.request
                && a.unit == b.unit
                && a.method == b.method
        }
        (MeltQuoteCreateResponse::Bolt12(a), MeltQuoteCreateResponse::Bolt12(b)) => {
            a.quote == b.quote
                && a.amount == b.amount
                && a.fee_reserve == b.fee_reserve
                && a.expiry == b.expiry
                && a.request == b.request
                && a.unit == b.unit
                && a.method == b.method
        }
        (MeltQuoteCreateResponse::Onchain(a), MeltQuoteCreateResponse::Onchain(b)) => {
            a.quote == b.quote
                && a.amount == b.amount
                && a.unit == b.unit
                && a.method == b.method
                && a.expiry == b.expiry
                && a.request == b.request
                && a.fee_options == b.fee_options
        }
        (MeltQuoteCreateResponse::Custom((ma, a)), MeltQuoteCreateResponse::Custom((mb, b))) => {
            ma == mb
                && a.quote == b.quote
                && a.method == b.method
                && a.amount == b.amount
                && a.fee_reserve == b.fee_reserve
                && a.expiry == b.expiry
                && a.request == b.request
                && a.unit == b.unit
                && a.extra == b.extra
        }
        _ => false,
    }
}

fn validate_melt_quote_response(
    request: &MeltQuoteRequest,
    response: &MeltQuoteCreateResponse<String>,
) -> Result<(), Error> {
    if response.quote().is_none_or(String::is_empty) || response.method() != request.method() {
        return Err(Error::InvalidMintResponse(
            "federation member returned an unusable melt quote or a different method".to_string(),
        ));
    }
    let matches_request = match (request, response) {
        (MeltQuoteRequest::Bolt11(req), MeltQuoteCreateResponse::Bolt11(resp)) => {
            resp.unit.as_ref().is_none_or(|unit| unit == &req.unit)
        }
        (MeltQuoteRequest::Bolt12(req), MeltQuoteCreateResponse::Bolt12(resp)) => {
            resp.unit.as_ref().is_none_or(|unit| unit == &req.unit)
        }
        (MeltQuoteRequest::Onchain(req), MeltQuoteCreateResponse::Onchain(resp)) => {
            resp.unit == req.unit && resp.amount == req.amount
        }
        (MeltQuoteRequest::Custom(req), MeltQuoteCreateResponse::Custom((resp_method, resp))) => {
            resp_method.as_str() == req.method.as_str()
                && resp.unit.as_ref().is_none_or(|unit| unit == &req.unit)
        }
        _ => false,
    };
    if !matches_request {
        return Err(Error::InvalidMintResponse(
            "federation melt quote response does not match requested terms".to_string(),
        ));
    }

    Ok(())
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl MintConnector for FederatedMintConnector {
    fn confirm_paid_melt_notification(&self) -> bool {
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
                        self::validation::validate_member_mint_info_with_config_digest(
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
        self.public_config
            .validate_blinded_outputs(&request.outputs)
            .map_err(map_federation_validation_error)?;
        self.validate_member_active_keysets().await?;

        let result = self
            .collect_mint_responses(
                &request.outputs,
                ShareAmountValidation::Exact,
                |connector| {
                    let method = method.clone();
                    let request = request.clone();
                    async move { connector.post_mint(&method, request).await }
                },
            )
            .await;
        #[cfg(feature = "prometheus")]
        if result.is_err() {
            self.record_aggregation_failure("mint");
        }
        result
    }

    async fn post_batch_check_mint_quote_status(
        &self,
        method: &PaymentMethod,
        request: BatchCheckMintQuoteRequest<String>,
    ) -> Result<Vec<MintQuoteResponse<String>>, Error> {
        let expected_count = request.quotes.len();
        self.collect_batch_mint_quote_status_responses(expected_count, |connector| {
            let method = method.clone();
            let request = request.clone();
            async move {
                connector
                    .post_batch_check_mint_quote_status(&method, request)
                    .await
            }
        })
        .await
    }

    async fn post_batch_mint(
        &self,
        method: &PaymentMethod,
        request: BatchMintRequest<String>,
    ) -> Result<MintResponse, Error> {
        self.public_config
            .validate_blinded_outputs(&request.outputs)
            .map_err(map_federation_validation_error)?;
        self.validate_member_active_keysets().await?;

        let result = self
            .collect_mint_responses(
                &request.outputs,
                ShareAmountValidation::Exact,
                |connector| {
                    let method = method.clone();
                    let request = request.clone();
                    async move { connector.post_batch_mint(&method, request).await }
                },
            )
            .await;
        #[cfg(feature = "prometheus")]
        if result.is_err() {
            self.record_aggregation_failure("mint");
        }
        result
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
        let member_responses = self
            .collect_mint_quote_status_responses(|connector| {
                let method = method.clone();
                let quote_id = quote_id.to_string();
                async move { connector.get_mint_quote_status(method, &quote_id).await }
            })
            .await?;

        self.aggregate_mint_quote_status_response(&member_responses)
    }

    async fn get_melt_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        self.collect_melt_quote_status_responses(quote_id, |connector| {
            let method = method.clone();
            let quote_id = quote_id.to_string();
            async move { connector.get_melt_quote_status(method, &quote_id).await }
        })
        .await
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

        let result = self
            .collect_melt_responses(outputs.as_deref(), |connector| {
                let method = method.clone();
                let request = request.clone();
                async move { connector.post_melt(&method, request).await }
            })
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
        self.public_config
            .validate_blinded_outputs(request.outputs())
            .map_err(map_federation_validation_error)?;
        self.validate_member_active_keysets().await?;

        let result = self
            .collect_mint_responses(
                request.outputs(),
                ShareAmountValidation::Exact,
                |connector| {
                    let request = request.clone();
                    async move {
                        connector
                            .post_swap(request)
                            .await
                            .map(|response| MintResponse {
                                signatures: response.signatures,
                            })
                    }
                },
            )
            .await;
        #[cfg(feature = "prometheus")]
        if result.is_err() {
            self.record_aggregation_failure("swap");
        }
        let response = result?;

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
                        self::validation::validate_member_mint_info_with_config_digest(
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

        let member_responses = self
            .collect_check_state_responses(&request, |connector| {
                let request = request.clone();
                async move { connector.post_check_state(request).await }
            })
            .await?;

        self.aggregate_check_state_response(&request, &member_responses)
    }

    async fn post_restore(&self, request: RestoreRequest) -> Result<RestoreResponse, Error> {
        self.public_config
            .validate_blinded_restore_outputs(&request.outputs)
            .map_err(map_federation_validation_error)?;
        self.validate_member_active_keysets().await?;

        let result = self
            .collect_restore_responses(&request.outputs, |connector| {
                let request = request.clone();
                async move { connector.post_restore(request).await }
            })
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

fn map_federation_validation_error(err: FederationError) -> Error {
    match err {
        FederationError::InactiveFederatedKeyset { .. } => Error::InactiveKeyset,
        err => Error::Federation(err),
    }
}

fn validate_signature_metadata(
    signature: &BlindSignature,
    output: &BlindedMessage,
    member_id: MemberId,
    amount_validation: ShareAmountValidation,
) -> Result<(), Error> {
    let amount_matches = match amount_validation {
        ShareAmountValidation::Exact => signature.amount == output.amount,
        ShareAmountValidation::Change | ShareAmountValidation::Restore => {
            output.amount == Amount::ZERO || signature.amount == output.amount
        }
    };
    if !amount_matches {
        return Err(Error::InvalidMintResponse(format!(
            "member {} signature amount ({}) does not match requested amount ({})",
            member_id, signature.amount, output.amount
        )));
    }
    if signature.keyset_id != output.keyset_id {
        return Err(Error::InvalidMintResponse(format!(
            "member {} signature keyset ({}) does not match requested keyset ({})",
            member_id, signature.keyset_id, output.keyset_id
        )));
    }
    if signature.dleq.is_some() {
        return Err(Error::InvalidMintResponse(format!(
            "member {} returned DLEQ data for a BLS federation share",
            member_id
        )));
    }

    Ok(())
}

fn validate_melt_response_metadata(
    expected: &MeltQuoteResponse<String>,
    response: &MeltQuoteResponse<String>,
    member_id: MemberId,
) -> Result<(), Error> {
    if expected.method() != response.method()
        || expected.quote() != response.quote()
        || expected.amount() != response.amount()
        || expected.fee_reserve() != response.fee_reserve()
        || expected.state() != response.state()
        || expected.payment_proof() != response.payment_proof()
        || expected.request() != response.request()
        || expected.unit() != response.unit()
    {
        return Err(Error::InvalidMintResponse(format!(
            "member {} returned mismatched melt response metadata",
            member_id
        )));
    }

    Ok(())
}

fn melt_quote_status_view(response: &MeltQuoteResponse<String>) -> MeltQuoteStatusView {
    let change = response.change().map(|signatures| {
        signatures
            .iter()
            .map(|signature| MeltChangeSignatureView {
                amount: signature.amount,
                keyset_id: signature.keyset_id,
                has_dleq: signature.dleq.is_some(),
            })
            .collect()
    });

    MeltQuoteStatusView {
        method: response.method(),
        quote: response.quote().clone(),
        amount: response.amount(),
        fee_reserve: response.fee_reserve(),
        state: response.state(),
        payment_proof: response.payment_proof().map(ToOwned::to_owned),
        request: response.request().map(ToOwned::to_owned),
        unit: response.unit(),
        change,
    }
}

fn has_threshold_matching_mint_quote_status(
    responses: &[(MemberId, MintQuoteResponse<String>)],
    threshold: usize,
) -> bool {
    // Compare the same view the aggregator compares, so members that only
    // differ in `updated_at` count toward one quorum.
    let groups = group_by_view(responses, |(member_id, response)| {
        mint_quote_status_consensus_view(*member_id, response)
    });
    first_quorum(groups, threshold).is_some()
}

fn matching_melt_quote_status_group(
    responses: &[(MemberId, MeltQuoteResponse<String>)],
    threshold: usize,
) -> Option<Vec<(MemberId, &MeltQuoteResponse<String>)>> {
    let groups = group_by_view(
        responses
            .iter()
            .map(|(member_id, response)| (*member_id, response)),
        |(_, response)| Ok(melt_quote_status_view(response)),
    );

    groups
        .into_iter()
        .filter(|(_, members)| members.len() >= threshold)
        .max_by_key(|(view, _)| match view.state {
            MeltQuoteState::Paid => 4,
            MeltQuoteState::Failed => 3,
            MeltQuoteState::Unpaid => 2,
            MeltQuoteState::Pending => 1,
            MeltQuoteState::Unknown => 0,
        })
        .map(|(_, members)| members)
}

fn owned_matching_melt_response_group(
    responses: &[(MemberId, MeltQuoteResponse<String>)],
    threshold: usize,
) -> Option<Vec<(MemberId, MeltQuoteResponse<String>)>> {
    matching_melt_quote_status_group(responses, threshold).map(|group| {
        group
            .into_iter()
            .map(|(member_id, response)| (member_id, response.clone()))
            .collect()
    })
}

fn matching_restore_response_group<'a>(
    requested_outputs: &[BlindedMessage],
    responses: &'a [(MemberId, RestoreResponse)],
    threshold: usize,
) -> Result<Vec<(MemberId, &'a RestoreResponse)>, Error> {
    let groups = group_by_view(
        responses
            .iter()
            .map(|(member_id, response)| (*member_id, response)),
        |(member_id, response)| {
            validate_restore_response(requested_outputs, response, *member_id)?;
            Ok(response.outputs.clone())
        },
    );

    first_quorum(groups, threshold)
        .map(|(_, members)| members)
        .ok_or_else(|| {
            Error::InvalidMintResponse(format!(
                "insufficient matching federation restore responses: required {}",
                threshold
            ))
        })
}

fn validate_restore_response(
    requested_outputs: &[BlindedMessage],
    response: &RestoreResponse,
    member_id: MemberId,
) -> Result<(), Error> {
    if response.outputs.len() != response.signatures.len() {
        return Err(Error::InvalidMintResponse(format!(
            "member {} returned {} restore outputs for {} signatures",
            member_id,
            response.outputs.len(),
            response.signatures.len()
        )));
    }

    let positions = requested_outputs
        .iter()
        .enumerate()
        .map(|(index, output)| (output.blinded_secret, (index, output)))
        .collect::<BTreeMap<_, _>>();
    let mut last_position = None;

    for output in &response.outputs {
        let (position, requested_output) =
            positions.get(&output.blinded_secret).ok_or_else(|| {
                Error::InvalidMintResponse(format!(
                    "member {} returned restore output not present in request",
                    member_id
                ))
            })?;
        if output != *requested_output {
            return Err(Error::InvalidMintResponse(format!(
                "member {} returned mismatched restore output metadata",
                member_id
            )));
        }
        if last_position.is_some_and(|last| *position <= last) {
            return Err(Error::InvalidMintResponse(format!(
                "member {} returned restore outputs out of request order",
                member_id
            )));
        }
        last_position = Some(*position);
    }

    Ok(())
}

fn validate_check_state_response(
    request: &CheckStateRequest,
    response: &CheckStateResponse,
    member_id: MemberId,
) -> Result<(), Error> {
    if response.states.len() != request.ys.len() {
        return Err(Error::InvalidMintResponse(format!(
            "member {} returned {} proof states for {} requested proofs",
            member_id,
            response.states.len(),
            request.ys.len()
        )));
    }

    for (proof_state, y) in response.states.iter().zip(&request.ys) {
        if proof_state.y != *y {
            return Err(Error::InvalidMintResponse(format!(
                "member {} returned proof states out of request order",
                member_id
            )));
        }
    }

    Ok(())
}

fn set_melt_response_change(
    response: &mut MeltQuoteResponse<String>,
    change: Option<Vec<BlindSignature>>,
) {
    match response {
        MeltQuoteResponse::Bolt11(response) => {
            response.change = change;
        }
        MeltQuoteResponse::Bolt12(response) => {
            response.change = change;
        }
        MeltQuoteResponse::Onchain(response) => {
            response.change = change;
        }
        MeltQuoteResponse::Custom((_, response)) => {
            response.change = change;
        }
    }
}

#[cfg(test)]
mod tests;
