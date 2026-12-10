//! Member keyset discovery, MintInfo threshold selection, and WebSocket routing.

use std::collections::BTreeMap;
use std::sync::Arc;

use cdk_common::federation::MemberId;
use futures::stream::{FuturesUnordered, StreamExt};
use futures::FutureExt;

use super::connector::FederatedMintConnector;
use super::validation::{
    validate_member_active_keysets, validate_member_mint_info_with_config_digest,
};
use crate::nuts::{Id, KeySet, KeySetInfo, MintInfo, Nuts};
use crate::wallet::MintConnector;
use crate::Error;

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

pub(super) fn select_threshold_mint_info<'a, I>(responses: I, threshold: usize) -> Option<MintInfo>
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

pub(super) fn member_websocket_url(mint_url: &crate::mint_url::MintUrl) -> Option<url::Url> {
    let mut url = mint_url.join_paths(&["v1", "ws"]).ok()?;
    match url.scheme() {
        "https" => url.set_scheme("wss").ok()?,
        "http" => url.set_scheme("ws").ok()?,
        "iroh" => {}
        _ => return None,
    }
    Some(url)
}

impl FederatedMintConnector {
    pub(super) fn websocket_member_id(&self, requested_url: &str) -> Option<MemberId> {
        let requested_url = url::Url::parse(requested_url).ok()?;
        self.public_config
            .members
            .iter()
            .find_map(|(member_id, member)| {
                (member_websocket_url(&member.public_mint_url).as_ref() == Some(&requested_url))
                    .then_some(*member_id)
            })
    }

    pub(super) fn active_aggregate_keysets(&self) -> Vec<KeySet> {
        self.public_config
            .keysets
            .iter()
            .filter(|keyset| keyset.active)
            .map(KeySet::from)
            .collect()
    }

    pub(super) fn aggregate_keyset_infos(&self) -> Vec<KeySetInfo> {
        self.public_config
            .keysets
            .iter()
            .map(KeySetInfo::from)
            .collect()
    }

    pub(super) fn aggregate_keyset(&self, keyset_id: Id) -> Result<KeySet, Error> {
        self.public_config
            .keysets
            .iter()
            .find(|keyset| keyset.id == keyset_id)
            .map(KeySet::from)
            .ok_or(Error::UnknownKeySet)
    }

    pub(super) async fn validate_member_active_keysets(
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
                let validation = validate_member_mint_info_with_config_digest(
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

    pub(super) async fn validate_member_active_keysets_with_mint_info(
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
}
