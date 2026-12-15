use std::collections::HashSet;
use std::sync::Arc;

use cdk_common::amount::{FeeAndAmounts, KeysetFeeAndAmounts};
use cdk_common::wallet::KeysetLoadPolicy;
use tracing::instrument;

use crate::nuts::{CurrencyUnit, Id, KeySet, KeySetInfo, Keys, Proofs, Token};
use crate::wallet::mint_metadata_cache::{MintMetadata, RefreshOutcome};
use crate::{ensure_cdk, Error, Wallet};

#[derive(Debug)]
pub(crate) struct KeysetSnapshot {
    pub(crate) unit: CurrencyUnit,
    pub(crate) metadata: Arc<MintMetadata>,
    pub(crate) keysets: Vec<Arc<KeySetInfo>>,
    pub(crate) active_keyset: Result<KeySet, Error>,
}

impl KeysetSnapshot {
    pub(super) fn fees_and_amounts(&self) -> KeysetFeeAndAmounts {
        self.metadata
            .keysets_for_unit(&self.unit)
            .map(|info| {
                // Input proofs only need the fee. Splitting outputs requires
                // the denominations of the selected keyset.
                let entry = match self.metadata.keys.get(&info.id) {
                    Some(keys) => fee_and_amounts_from_keys(info.input_fee_ppk, keys),
                    None => (info.input_fee_ppk, Vec::new()).into(),
                };
                (info.id, entry)
            })
            .collect()
    }
}

impl Wallet {
    /// Warm only this wallet's unit, even when another wallet supplied the listing.
    /// A failed prefetch must not hide usable mint info or a verified output keyset.
    /// Runs at most once per listing version for each unit.
    pub(super) async fn prefetch_active_keys(&self, metadata: &MintMetadata) {
        self.metadata_cache
            .prefetch_unit_active_keys(
                &self.localstore,
                &self.client,
                &self.unit,
                metadata.status.version(),
            )
            .await;
    }

    async fn refresh_or_fallback(
        &self,
        fallback: Option<Arc<MintMetadata>>,
    ) -> Result<(Arc<MintMetadata>, Option<Error>), Error> {
        match self
            .metadata_cache
            .load_from_mint(&self.localstore, &self.client)
            .await
        {
            Ok(fresh) => Ok((fresh, None)),
            Err(err) => match fallback.or_else(|| self.metadata_cache.get_cached()) {
                Some(cached) => {
                    tracing::warn!(
                        "Failed to refresh keysets from mint: {}. Using cached data.",
                        err
                    );
                    Ok((cached, Some(err)))
                }
                None => Err(err),
            },
        }
    }

    pub(super) async fn load_metadata_or_refresh<F>(
        &self,
        policy: KeysetLoadPolicy,
        needs_refresh: F,
    ) -> Result<(Arc<MintMetadata>, Option<Error>), Error>
    where
        F: FnOnce(&MintMetadata) -> bool,
    {
        match policy {
            KeysetLoadPolicy::CacheOnly => Ok((
                self.metadata_cache.load_cached(&self.localstore).await?,
                None,
            )),
            KeysetLoadPolicy::CacheThenNetwork => {
                let (metadata, refresh_outcome) = self
                    .metadata_cache
                    .load_with_refresh_status(&self.localstore, &self.client)
                    .await?;
                match refresh_outcome {
                    RefreshOutcome::NotAttempted if needs_refresh(&metadata) => {
                        self.refresh_or_fallback(Some(metadata)).await
                    }
                    RefreshOutcome::NotAttempted | RefreshOutcome::Succeeded => {
                        Ok((metadata, None))
                    }
                    RefreshOutcome::Failed(err) => Ok((metadata, Some(err))),
                }
            }
            KeysetLoadPolicy::Refresh => self.refresh_or_fallback(None).await,
        }
    }

    fn any_missing_keys<F>(&self, metadata: &MintMetadata, filter: F) -> bool
    where
        F: Fn(&KeySetInfo) -> bool,
    {
        metadata
            .keysets_for_unit(&self.unit)
            .any(|ks| filter(ks) && !metadata.keys.contains_key(&ks.id))
    }

    async fn load_keyset_parts(
        &self,
        id: Id,
        policy: KeysetLoadPolicy,
    ) -> Result<(Arc<KeySetInfo>, Arc<Keys>), Error> {
        let (metadata, refresh_err) = self
            .load_metadata_or_refresh(policy, |metadata| {
                !metadata.status.fetched_from_mint()
                    && metadata
                        .keysets
                        .get(&id)
                        .is_none_or(|ks| ks.unit == self.unit && !metadata.keys.contains_key(&id))
            })
            .await?;
        let Some(info) = metadata.keysets.get(&id).filter(|ks| ks.unit == self.unit) else {
            return Err(refresh_err.unwrap_or(Error::UnknownKeySet));
        };
        if let Some(keys) = metadata.keys.get(&id) {
            return Ok((info.clone(), keys.clone()));
        }
        if policy == KeysetLoadPolicy::CacheOnly || refresh_err.is_some() {
            return Err(refresh_err.unwrap_or(Error::UnknownKeySet));
        }
        let resolved = self
            .metadata_cache
            .load_keys(&self.localstore, &self.client, std::slice::from_ref(info))
            .await?;
        let keys = resolved.keys.get(&id).ok_or(Error::UnknownKeySet)?;
        let listed = resolved.keysets.get(&id).ok_or(Error::UnknownKeySet)?;
        Ok((listed.clone(), keys.clone()))
    }

    async fn load_unit_keys(&self, policy: KeysetLoadPolicy) -> Result<Arc<MintMetadata>, Error> {
        let (metadata, refresh_err) = self
            .load_metadata_or_refresh(policy, |metadata| {
                !metadata.status.fetched_from_mint()
                    && (metadata.keysets_for_unit(&self.unit).next().is_none()
                        || self.any_missing_keys(metadata, |_| true))
            })
            .await?;
        if let Some(err) = refresh_err {
            if !metadata
                .keysets_for_unit(&self.unit)
                .any(|ks| metadata.keys.contains_key(&ks.id))
            {
                return Err(err);
            }
            return Ok(metadata);
        }
        if policy == KeysetLoadPolicy::CacheOnly {
            return Ok(metadata);
        }
        let missing: Vec<_> = metadata
            .keysets_for_unit(&self.unit)
            .filter(|ks| !metadata.keys.contains_key(&ks.id))
            .cloned()
            .collect();
        if missing.is_empty() {
            return Ok(metadata);
        }
        self.metadata_cache
            .load_keys(&self.localstore, &self.client, &missing)
            .await
    }

    /// Ids of this wallet's keysets that have passed their `final_expiry`.
    ///
    /// Reads cached metadata only, so proof listing never triggers network I/O.
    /// Scoped to `self.unit` so expired keysets on other units do not affect
    /// this wallet's queries. A wallet that has never cached keyset metadata
    /// reports no expired keysets so balance queries work on a fresh wallet.
    pub(crate) async fn expired_keyset_ids(&self) -> Result<HashSet<Id>, Error> {
        let metadata = match self.metadata_cache.load_cached(&self.localstore).await {
            Ok(metadata) => metadata,
            Err(Error::UnknownKeySet) => return Ok(HashSet::new()),
            Err(err) => return Err(err),
        };

        Ok(metadata
            .keysets_for_unit(&self.unit)
            .filter(|keyset| keyset.is_expired())
            .map(|keyset| keyset.id)
            .collect())
    }

    /// Borrow shared `Arc<Keys>` for a single keyset without cloning the `Keys` map.
    pub(crate) async fn keyset_keys_with_policy(
        &self,
        keyset_id: Id,
        policy: KeysetLoadPolicy,
    ) -> Result<Arc<Keys>, Error> {
        let (_, keys) = self.load_keyset_parts(keyset_id, policy).await?;
        Ok(keys)
    }

    /// Get all keysets for this wallet's unit.
    ///
    /// Resolves missing keys for this unit only. Use [`KeysetLoadPolicy::Refresh`]
    /// to ensure every keyset currently listed by the mint is fetched; after a
    /// restart [`KeysetLoadPolicy::CacheThenNetwork`] resolves only keysets
    /// present in the cached listing until the cache expires. With
    /// [`KeysetLoadPolicy::CacheOnly`], returns only keysets whose public keys
    /// are already available.
    #[instrument(skip(self))]
    pub async fn keysets(&self, policy: KeysetLoadPolicy) -> Result<Vec<KeySet>, Error> {
        let metadata = self.load_unit_keys(policy).await?;

        let keysets = self.keysets_from_metadata(&metadata);
        if keysets.is_empty() {
            return Err(Error::UnknownKeySet);
        }
        Ok(keysets)
    }

    fn keysets_from_metadata(&self, metadata: &MintMetadata) -> Vec<KeySet> {
        metadata
            .keysets_for_unit(&self.unit)
            .filter_map(|ks| Some(keyset_from_parts(ks, metadata.keys.get(&ks.id)?)))
            .collect()
    }

    /// Get the active keyset with the lowest fees.
    ///
    /// Filters the keyset listing for active keysets
    /// that have not expired and returns the one with the minimum
    /// `input_fee_ppk`. Expired keysets are skipped because the mint rejects
    /// outputs signed by them. When cached metadata has no usable active
    /// keyset, this method may refresh it even if the cache TTL has not expired.
    #[instrument(skip(self))]
    pub async fn active_keyset(&self) -> Result<KeySet, Error> {
        self.active_keyset_with_policy(Default::default()).await
    }

    /// Load keysets under `policy` and select the active keyset from the same snapshot.
    ///
    /// When `policy` is [`KeysetLoadPolicy::CacheThenNetwork`], refreshes once
    /// from the mint if metadata was only loaded from local storage (which may
    /// hold a partial subset of active keysets) or if cached metadata leaves no
    /// usable active keyset ([`Error::ExpiredKeyset`] or [`Error::NoActiveKeyset`]).
    pub(crate) async fn load_keysets_with_active(
        &self,
        policy: KeysetLoadPolicy,
    ) -> Result<KeysetSnapshot, Error> {
        self.keyset_snapshot(policy, true).await
    }

    async fn keyset_snapshot(
        &self,
        policy: KeysetLoadPolicy,
        allow_inactive_basis: bool,
    ) -> Result<KeysetSnapshot, Error> {
        let is_active = |ks: &KeySetInfo| ks.active && !ks.is_expired();
        let (mut metadata, refresh_err) = self
            .load_metadata_or_refresh(policy, |metadata| {
                !metadata.status.fetched_from_mint()
                    || !metadata
                        .keysets_for_unit(&self.unit)
                        .any(|ks| is_active(ks))
            })
            .await?;
        let online = policy != KeysetLoadPolicy::CacheOnly && refresh_err.is_none();

        let mut keysets: Vec<Arc<KeySetInfo>>;
        let mut attempts = 0;
        loop {
            keysets = metadata
                .keysets_for_unit(&self.unit)
                .filter(|ks| online || metadata.keys.contains_key(&ks.id))
                .cloned()
                .collect();
            if !online || attempts >= 2 {
                break;
            }
            let basis = match select_active_keyset(&keysets) {
                Ok(active) => Some(active.clone()),
                Err(_) if allow_inactive_basis => keysets
                    .iter()
                    .filter(|ks| !ks.is_expired())
                    .min_by_key(|ks| ks.input_fee_ppk)
                    .cloned(),
                Err(_) => None,
            };
            let Some(info) = basis.filter(|info| !metadata.keys.contains_key(&info.id)) else {
                break;
            };
            let before_version = metadata.status.version();
            metadata = self
                .metadata_cache
                .load_keys(&self.localstore, &self.client, std::slice::from_ref(&info))
                .await?;
            attempts += 1;
            if metadata.status.version() == before_version {
                break;
            }
        }

        if keysets.is_empty() {
            return Err(refresh_err.unwrap_or(Error::UnknownKeySet));
        }
        let active_keyset = match select_active_keyset(&keysets) {
            Ok(info) => metadata
                .keys
                .get(&info.id)
                .map(|keys| keyset_from_parts(info, keys))
                .ok_or(Error::UnknownKeySet),
            Err(err) => match refresh_err {
                Some(refresh_err) if self.any_missing_keys(&metadata, is_active) => {
                    Err(refresh_err)
                }
                _ => Err(err),
            },
        };
        Ok(KeysetSnapshot {
            unit: self.unit.clone(),
            metadata,
            keysets,
            active_keyset,
        })
    }

    /// Get the active keyset using a specific [`KeysetLoadPolicy`].
    ///
    /// Same as [`active_keyset()`](Self::active_keyset) but lets callers
    /// control whether the network may be contacted. With
    /// [`KeysetLoadPolicy::CacheThenNetwork`], cached data without a usable
    /// active keyset triggers one refresh even when the cache is fresh. Reports
    /// [`Error::ExpiredKeyset`] rather than [`Error::NoActiveKeyset`] when the
    /// mint has an active keyset and every active keyset has expired.
    #[instrument(skip(self))]
    pub async fn active_keyset_with_policy(
        &self,
        policy: KeysetLoadPolicy,
    ) -> Result<KeySet, Error> {
        self.keyset_snapshot(policy, false).await?.active_keyset
    }

    /// Run an operation and retry once if the mint rejects it with
    /// [`Error::InactiveKeyset`] or [`Error::ExpiredKeyset`], refreshing the
    /// keyset cache before the second attempt.
    ///
    /// Use this around any code path that selects the active keyset, builds
    /// outputs, and posts them to the mint.
    pub(crate) async fn retry_on_inactive_keyset<F, Fut, T>(&self, f: F) -> Result<T, Error>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<T, Error>>,
    {
        match f().await {
            Err(err @ (Error::InactiveKeyset | Error::ExpiredKeyset)) => {
                tracing::info!(
                    "Mint rejected outputs ({}), refreshing keysets and retrying",
                    err
                );

                let old_active = match self
                    .active_keyset_with_policy(KeysetLoadPolicy::CacheOnly)
                    .await
                {
                    Ok(keyset) => Some(keyset.id),
                    Err(cache_err) => {
                        tracing::debug!(
                            "No usable active keyset cached before refresh: {}",
                            cache_err
                        );
                        None
                    }
                };

                let new_active = match self
                    .active_keyset_with_policy(KeysetLoadPolicy::Refresh)
                    .await
                {
                    Ok(keyset) => Some(keyset.id),
                    Err(refresh_err) => {
                        tracing::debug!("No usable active keyset after refresh: {}", refresh_err);
                        None
                    }
                };

                if new_active.is_some() && new_active != old_active {
                    tracing::info!(
                        "Active keyset changed from {:?} to {:?}, retrying operation",
                        old_active,
                        new_active
                    );
                    f().await
                } else {
                    tracing::warn!("No new active keyset found after refresh, not retrying");
                    Err(err)
                }
            }
            other => other,
        }
    }

    /// Get a single keyset by ID.
    #[instrument(skip(self))]
    pub async fn keyset(&self, keyset_id: Id) -> Result<KeySet, Error> {
        self.keyset_with_policy(keyset_id, Default::default()).await
    }

    /// Get a single keyset by ID using a specific [`KeysetLoadPolicy`].
    #[instrument(skip(self))]
    pub async fn keyset_with_policy(
        &self,
        keyset_id: Id,
        policy: KeysetLoadPolicy,
    ) -> Result<KeySet, Error> {
        let (ks, keys) = self.load_keyset_parts(keyset_id, policy).await?;
        Ok(keyset_from_parts(&ks, &keys))
    }

    /// Decode proofs from a token using all keysets for this mint.
    ///
    /// Loads both active and inactive keysets so that proofs minted under
    /// any keyset can be decoded and redeemed. Uses keyset info directly
    /// from metadata (not full key material), so keysets whose keys were
    /// not persisted can still be resolved. Refreshes once from the mint if
    /// database-loaded metadata lacks a keyset needed to decode the token.
    #[instrument(skip(self, token))]
    pub(crate) async fn token_proofs(&self, token: &Token) -> Result<Proofs, Error> {
        let decode = |metadata: &MintMetadata| {
            let keysets: Vec<KeySetInfo> = metadata
                .keysets_for_unit(&self.unit)
                .map(|ks| (**ks).clone())
                .collect();

            if keysets.is_empty() {
                return Err(Error::UnknownKeySet);
            }

            Ok(token.proofs(&keysets)?)
        };

        let (metadata, refresh_outcome) = self
            .metadata_cache
            .load_with_refresh_status(&self.localstore, &self.client)
            .await?;
        let decode_err = match decode(&metadata) {
            Ok(proofs) => return Ok(proofs),
            Err(err) => err,
        };
        let is_missing_keyset = matches!(
            decode_err,
            Error::UnknownKeySet
                | Error::NUT00(crate::nuts::nut00::Error::NUT02(
                    crate::nuts::nut02::Error::UnknownShortKeysetId
                ))
        );
        if !is_missing_keyset {
            return Err(decode_err);
        }
        match refresh_outcome {
            RefreshOutcome::NotAttempted if !metadata.status.fetched_from_mint() => {
                let fresh = self
                    .metadata_cache
                    .load_from_mint(&self.localstore, &self.client)
                    .await?;
                decode(&fresh)
            }
            RefreshOutcome::Failed(err) => Err(err),
            RefreshOutcome::NotAttempted | RefreshOutcome::Succeeded => Err(decode_err),
        }
    }

    /// Get keyset fees and amounts for all keysets
    pub async fn get_keyset_fees_and_amounts(&self) -> Result<KeysetFeeAndAmounts, Error> {
        self.get_keyset_fees_and_amounts_with_policy(Default::default())
            .await
    }

    /// Same as [`get_keyset_fees_and_amounts()`](Self::get_keyset_fees_and_amounts)
    /// but lets callers control the [`KeysetLoadPolicy`].
    pub async fn get_keyset_fees_and_amounts_with_policy(
        &self,
        policy: KeysetLoadPolicy,
    ) -> Result<KeysetFeeAndAmounts, Error> {
        let metadata = self.load_unit_keys(policy).await?;
        let fees: KeysetFeeAndAmounts = metadata
            .keysets_for_unit(&self.unit)
            .filter_map(|ks| {
                let keys = metadata.keys.get(&ks.id)?;
                Some((ks.id, fee_and_amounts_from_keys(ks.input_fee_ppk, keys)))
            })
            .collect();
        if fees.is_empty() {
            return Err(Error::UnknownKeySet);
        }
        Ok(fees)
    }

    /// Get the input fee rate for a specific keyset ID
    pub async fn get_keyset_fees_by_id(&self, keyset_id: Id) -> Result<u64, Error> {
        self.keyset_fee_rate(keyset_id, Default::default()).await
    }

    /// The fee rate is part of the listing. Only denominations require keys.
    pub(super) async fn keyset_fee_rate(
        &self,
        keyset_id: Id,
        policy: KeysetLoadPolicy,
    ) -> Result<u64, Error> {
        let (metadata, refresh_err) = self
            .load_metadata_or_refresh(policy, |metadata| {
                !metadata.status.fetched_from_mint() && !metadata.keysets.contains_key(&keyset_id)
            })
            .await?;
        metadata
            .keysets
            .get(&keyset_id)
            .filter(|ks| ks.unit == self.unit)
            .map(|ks| ks.input_fee_ppk)
            .ok_or_else(|| refresh_err.unwrap_or(Error::UnknownKeySet))
    }

    /// Get keyset fees and amounts for a specific keyset ID
    pub async fn get_keyset_fees_and_amounts_by_id(
        &self,
        keyset_id: Id,
    ) -> Result<FeeAndAmounts, Error> {
        self.get_keyset_fees_and_amounts_by_id_with_policy(keyset_id, Default::default())
            .await
    }

    /// Get keyset fees and amounts for a specific keyset ID using a specific
    /// [`KeysetLoadPolicy`].
    pub async fn get_keyset_fees_and_amounts_by_id_with_policy(
        &self,
        keyset_id: Id,
        policy: KeysetLoadPolicy,
    ) -> Result<FeeAndAmounts, Error> {
        let (ks, keys) = self.load_keyset_parts(keyset_id, policy).await?;
        Ok(fee_and_amounts_from_keys(ks.input_fee_ppk, &keys))
    }
}

fn keyset_from_parts(ks: &KeySetInfo, keys: &Keys) -> KeySet {
    KeySet {
        id: ks.id,
        unit: ks.unit.clone(),
        active: Some(ks.active),
        keys: keys.clone(),
        input_fee_ppk: ks.input_fee_ppk,
        final_expiry: ks.final_expiry,
    }
}

pub(super) fn fee_and_amounts_from_keys(input_fee_ppk: u64, keys: &Keys) -> FeeAndAmounts {
    (
        input_fee_ppk,
        keys.iter()
            .map(|(amount, _)| amount.to_u64())
            .collect::<Vec<_>>(),
    )
        .into()
}

/// Active, unexpired keyset IDs from a loaded snapshot.
pub(crate) fn active_keyset_ids(keysets: &[Arc<KeySetInfo>]) -> Vec<Id> {
    keysets
        .iter()
        .filter(|k| k.active && !k.is_expired())
        .map(|k| k.id)
        .collect()
}

/// Pick the cheapest active keyset the mint would still sign outputs on.
fn select_active_keyset(keysets: &[Arc<KeySetInfo>]) -> Result<&Arc<KeySetInfo>, Error> {
    ensure_cdk!(keysets.iter().any(|k| k.active), Error::NoActiveKeyset);

    keysets
        .iter()
        .filter(|k| k.active && !k.is_expired())
        .min_by_key(|k| k.input_fee_ppk)
        .ok_or(Error::ExpiredKeyset)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;
    use crate::nuts::{CurrencyUnit, Token};
    use crate::wallet::test_utils::{
        create_test_db, create_test_wallet_with_mock, make_expired_keyset, make_inactive_keyset,
        test_keyset, test_keyset_with_fee, test_mint_url, test_proof, MockMintConnector,
    };

    async fn wallet_with_keysets(keysets: Vec<KeySet>) -> Wallet {
        let db = create_test_db().await;
        db.add_mint(test_mint_url(), None)
            .await
            .expect("mint should be stored");

        let mock = MockMintConnector::new();
        mock.set_mint_keys_response(Ok(keysets));

        create_test_wallet_with_mock(db, Arc::new(mock)).await
    }

    fn keyset_info(ks: &KeySet) -> KeySetInfo {
        KeySetInfo {
            id: ks.id,
            unit: ks.unit.clone(),
            active: ks.active.unwrap_or(true),
            input_fee_ppk: ks.input_fee_ppk,
            final_expiry: ks.final_expiry,
        }
    }

    fn msat_info(base: &KeySet) -> KeySetInfo {
        KeySetInfo {
            id: Id::v2_from_data(
                &base.keys,
                &CurrencyUnit::Msat,
                base.input_fee_ppk,
                base.final_expiry,
            ),
            unit: CurrencyUnit::Msat,
            ..keyset_info(base)
        }
    }

    fn msat_keyset(base: &KeySet) -> KeySet {
        KeySet {
            id: msat_info(base).id,
            unit: CurrencyUnit::Msat,
            ..base.clone()
        }
    }

    #[tokio::test]
    async fn mint_info_prefetch_is_scoped_to_each_wallet_sharing_the_listing() {
        let db = create_test_db().await;
        let sat = test_keyset();
        let msat = msat_keyset(&sat);
        let inactive = make_inactive_keyset();
        let mock = Arc::new(MockMintConnector::new());
        mock.mint_info.lock().unwrap().time = None;
        mock.set_mint_keys_response(Ok(vec![
            sat.clone(),
            msat.clone(),
            inactive.clone(),
            make_expired_keyset(),
        ]));
        let wallet = create_test_wallet_with_mock(db.clone(), mock.clone()).await;
        let other = crate::wallet::WalletBuilder::new()
            .mint_url(test_mint_url())
            .unit(CurrencyUnit::Msat)
            .localstore(db.clone())
            .seed([7; 64])
            .shared_client(mock.clone())
            .metadata_cache(wallet.metadata_cache.clone())
            .build()
            .unwrap();

        wallet.fetch_mint_info().await.unwrap();
        wallet.load_mint_info().await.unwrap();
        assert_eq!(mock.get_mint_keyset_requests(), vec![sat.id]);
        assert!(wallet
            .keyset_with_policy(inactive.id, KeysetLoadPolicy::CacheOnly)
            .await
            .is_err());
        assert!(other
            .active_keyset_with_policy(KeysetLoadPolicy::CacheOnly)
            .await
            .is_err());
        assert_eq!(mock.get_mint_keyset_requests(), vec![sat.id]);

        other.load_mint_info().await.unwrap();
        assert_eq!(mock.get_mint_keyset_requests(), vec![sat.id, msat.id]);
        assert_eq!(mock.keyset_list_requests.load(Ordering::Relaxed), 1);
        assert_eq!(
            other
                .active_keyset_with_policy(KeysetLoadPolicy::CacheOnly)
                .await
                .unwrap()
                .id,
            msat.id
        );
        assert!(db.get_keys(&inactive.id).await.unwrap().is_none());
        wallet.keyset(inactive.id).await.unwrap();
        assert_eq!(
            mock.get_mint_keyset_requests(),
            vec![sat.id, msat.id, inactive.id]
        );
    }

    #[tokio::test]
    async fn failed_prefetch_leaves_mint_info_and_verified_active_keys_usable() {
        let db = create_test_db().await;
        let mock = Arc::new(MockMintConnector::new());
        let preferred = test_keyset_with_fee(1);
        let other = test_keyset_with_fee(2);
        mock.set_mint_keys_response(Ok(vec![other.clone(), preferred.clone()]));
        mock.set_mint_keyset_override(Some(preferred.clone()));
        let wallet = create_test_wallet_with_mock(db.clone(), mock.clone()).await;

        wallet.load_mint_info().await.unwrap();
        // Repeated cached `load_mint_info` calls must not retry a failed
        // prefetch for the same listing version.
        wallet.load_mint_info().await.unwrap();
        assert_eq!(wallet.active_keyset().await.unwrap().id, preferred.id);
        assert_eq!(
            mock.get_mint_keyset_requests(),
            vec![preferred.id, other.id]
        );
        assert!(db.get_keys(&other.id).await.unwrap().is_none());
        mock.set_mint_keyset_override(None);
        assert_eq!(wallet.keyset(other.id).await.unwrap().keys, other.keys);
    }

    #[tokio::test]
    async fn active_lookup_fetches_only_the_selected_keys_and_reuses_them_offline() {
        let db = create_test_db().await;
        let active = test_keyset();
        let pricier_active = test_keyset_with_fee(active.input_fee_ppk + 10);
        let mut historical = make_inactive_keyset();
        let mut listed = vec![pricier_active, active.clone(), historical.clone()];
        for n in 1..=1000 {
            // Only listings are available for these epochs. Their public
            // keys would fail verification if a lookup requested them.
            historical.id = format!("00{n:014x}").parse().unwrap();
            listed.push(historical.clone());
        }
        listed.push(msat_keyset(&active));
        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(listed));
        let wallet = create_test_wallet_with_mock(db.clone(), mock.clone()).await;

        wallet
            .metadata_cache
            .load_from_mint(&wallet.localstore, &wallet.client)
            .await
            .unwrap();
        assert!(mock.get_mint_keyset_requests().is_empty());
        assert!(matches!(
            wallet
                .active_keyset_with_policy(KeysetLoadPolicy::CacheOnly)
                .await,
            Err(Error::UnknownKeySet)
        ));
        assert!(mock.get_mint_keyset_requests().is_empty());
        let (first, second) = tokio::join!(wallet.active_keyset(), wallet.keyset(active.id));
        assert_eq!(first.unwrap().id, active.id);
        assert_eq!(second.unwrap().keys, active.keys);
        assert_eq!(mock.get_mint_keyset_requests(), vec![active.id]);

        mock.set_keysets_unavailable(true);
        let offline = create_test_wallet_with_mock(db, mock.clone()).await;
        assert_eq!(
            offline
                .active_keyset_with_policy(KeysetLoadPolicy::CacheOnly)
                .await
                .unwrap()
                .keys,
            active.keys
        );
        assert_eq!(mock.get_mint_keyset_requests(), vec![active.id]);
        assert_eq!(mock.keyset_list_requests.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn reopened_wallet_refreshes_metadata_for_unpersisted_historical_keysets() {
        let db = create_test_db().await;
        let active = test_keyset();
        let mut historical_v1 = make_inactive_keyset();
        historical_v1.input_fee_ppk = 100;
        let mut historical_v2 = make_inactive_keyset();
        historical_v2.input_fee_ppk = 200;
        historical_v2.id = Id::v2_from_data(
            &historical_v2.keys,
            &historical_v2.unit,
            historical_v2.input_fee_ppk,
            historical_v2.final_expiry,
        );

        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(vec![
            active.clone(),
            historical_v1.clone(),
            historical_v2.clone(),
        ]));

        // First session only fetches and persists the active keyset.
        let first = create_test_wallet_with_mock(db.clone(), mock.clone()).await;
        assert_eq!(first.active_keyset().await.unwrap().id, active.id);
        assert_eq!(
            db.get_mint_keysets(test_mint_url())
                .await
                .unwrap()
                .unwrap()
                .len(),
            1
        );

        // Reopened wallets load only the persisted active keyset from storage
        // and must refresh the listing once when asked about unpersisted
        // historical keysets via token_proofs, get_proofs_fee, or fee lookup.
        let v2_token = Token::new(
            test_mint_url(),
            vec![test_proof(historical_v2.id, 1)],
            None,
            CurrencyUnit::Sat,
        );
        let reopened_for_token = create_test_wallet_with_mock(db.clone(), mock.clone()).await;
        reopened_for_token.set_metadata_cache_ttl(None);
        let decoded = reopened_for_token.token_proofs(&v2_token).await.unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].keyset_id, historical_v2.id);

        let reopened_for_fee = create_test_wallet_with_mock(db.clone(), mock.clone()).await;
        reopened_for_fee.set_metadata_cache_ttl(None);
        let fee = reopened_for_fee
            .get_proofs_fee(&vec![test_proof(historical_v1.id, 1)])
            .await
            .unwrap();
        assert_eq!(fee.total, crate::Amount::from(1));

        let reopened_for_rate = create_test_wallet_with_mock(db, mock.clone()).await;
        reopened_for_rate.set_metadata_cache_ttl(None);
        assert_eq!(
            reopened_for_rate
                .get_keyset_fees_by_id(historical_v1.id)
                .await
                .unwrap(),
            100
        );

        // None of the metadata-only lookups should have fetched historical keys.
        assert_eq!(mock.get_mint_keyset_requests(), vec![active.id]);
    }

    #[tokio::test]
    async fn reopened_other_unit_wallet_discovers_unit_keysets() {
        let db = create_test_db().await;
        let sat = test_keyset();
        let msat = msat_keyset(&sat);

        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(vec![sat.clone(), msat.clone()]));

        // SAT wallet only persists SAT keysets in local storage.
        let sat_wallet = create_test_wallet_with_mock(db.clone(), mock.clone()).await;
        assert_eq!(sat_wallet.active_keyset().await.unwrap().id, sat.id);
        assert_eq!(
            db.get_mint_keysets(test_mint_url())
                .await
                .unwrap()
                .unwrap()
                .len(),
            1
        );

        // Reopen the same DB with an MSAT wallet: `keysets(Default::default())`
        // and `get_keyset_fees_and_amounts()` must refresh once and discover MSAT.
        let msat_wallet = crate::wallet::WalletBuilder::new()
            .mint_url(test_mint_url())
            .unit(CurrencyUnit::Msat)
            .localstore(db.clone())
            .seed([7; 64])
            .shared_client(mock.clone())
            .build()
            .unwrap();
        msat_wallet.set_metadata_cache_ttl(None);

        let keysets = msat_wallet.keysets(Default::default()).await.unwrap();
        assert_eq!(keysets.len(), 1);
        assert_eq!(keysets[0].id, msat.id);

        let msat_fees_wallet = crate::wallet::WalletBuilder::new()
            .mint_url(test_mint_url())
            .unit(CurrencyUnit::Msat)
            .localstore(db)
            .seed([8; 64])
            .shared_client(mock)
            .build()
            .unwrap();
        msat_fees_wallet.set_metadata_cache_ttl(None);
        let fees = msat_fees_wallet
            .get_keyset_fees_and_amounts()
            .await
            .unwrap();
        assert!(fees.contains_key(&msat.id));
    }

    #[tokio::test]
    async fn reopened_wallet_refreshes_db_listing_to_pick_cheaper_active_keyset() {
        let db = create_test_db().await;
        let cheap = test_keyset_with_fee(1);
        let expensive = test_keyset_with_fee(1_000);

        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(vec![cheap.clone(), expensive.clone()]));

        // Session 1 fetches only the more expensive active keyset by ID, so
        // only that keyset is persisted in storage.
        let first = create_test_wallet_with_mock(db.clone(), mock.clone()).await;
        assert_eq!(first.keyset(expensive.id).await.unwrap().id, expensive.id);
        assert_eq!(
            db.get_mint_keysets(test_mint_url())
                .await
                .unwrap()
                .unwrap()
                .len(),
            1
        );

        // Session 2 reopens the database: CacheOnly stays offline on the
        // persisted keyset, while online active_keyset() refreshes the partial
        // DB listing once and selects the cheaper active keyset.
        let reopened = create_test_wallet_with_mock(db, mock.clone()).await;
        reopened.set_metadata_cache_ttl(None);

        let list_requests_before = mock.keyset_list_requests.load(Ordering::Relaxed);
        assert_eq!(
            reopened
                .active_keyset_with_policy(KeysetLoadPolicy::CacheOnly)
                .await
                .unwrap()
                .id,
            expensive.id
        );
        assert_eq!(
            mock.keyset_list_requests.load(Ordering::Relaxed),
            list_requests_before
        );

        assert_eq!(reopened.active_keyset().await.unwrap().id, cheap.id);
        assert_eq!(
            mock.keyset_list_requests.load(Ordering::Relaxed),
            list_requests_before + 1
        );
        assert_eq!(
            mock.get_mint_keyset_requests(),
            vec![expensive.id, cheap.id]
        );

        // Subsequent active_keyset() calls reuse the fetched listing.
        assert_eq!(reopened.active_keyset().await.unwrap().id, cheap.id);
        assert_eq!(
            mock.keyset_list_requests.load(Ordering::Relaxed),
            list_requests_before + 1
        );
    }

    #[tokio::test]
    async fn offline_snapshot_fees_and_amounts_keeps_keyless_listed_keysets() {
        let db = create_test_db().await;
        let active = test_keyset();
        let mut inactive = make_inactive_keyset();
        inactive.input_fee_ppk = 100;
        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(vec![active.clone(), inactive.clone()]));
        let wallet = create_test_wallet_with_mock(db, mock).await;

        assert_eq!(wallet.active_keyset().await.unwrap().id, active.id);
        let snapshot = wallet
            .load_keysets_with_active(KeysetLoadPolicy::CacheOnly)
            .await
            .unwrap();
        assert_eq!(snapshot.keysets.len(), 1);
        assert_eq!(snapshot.keysets[0].id, active.id);

        let fees = snapshot.fees_and_amounts();
        assert_eq!(fees.get(&inactive.id).unwrap().fee(), 100);
        assert!(fees.get(&inactive.id).unwrap().amounts().is_empty());
        assert!(!fees.get(&active.id).unwrap().amounts().is_empty());
    }

    #[tokio::test]
    async fn fetched_cache_with_missing_active_keys_surfaces_refresh_error() {
        let db = create_test_db().await;
        let active = test_keyset();
        let inactive = make_inactive_keyset();
        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(vec![active.clone(), inactive.clone()]));
        let wallet = create_test_wallet_with_mock(db, mock.clone()).await;

        // Fetch listing from mint and load only the inactive keyset's keys.
        wallet
            .metadata_cache
            .load_from_mint(&wallet.localstore, &wallet.client)
            .await
            .unwrap();
        wallet.keyset(inactive.id).await.unwrap();

        mock.set_keysets_unavailable(true);
        wallet.set_metadata_cache_ttl(Some(std::time::Duration::ZERO));

        assert!(matches!(
            wallet.active_keyset().await,
            Err(Error::HttpError(Some(503), _))
        ));
    }

    #[tokio::test]
    async fn failed_historical_lookup_does_not_block_active_or_later_lookups() {
        let db = create_test_db().await;
        let active = test_keyset();
        let inactive = make_inactive_keyset();
        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(vec![active.clone(), inactive.clone()]));
        let wallet = create_test_wallet_with_mock(db.clone(), mock.clone()).await;
        wallet
            .metadata_cache
            .load_from_mint(&wallet.localstore, &wallet.client)
            .await
            .unwrap();

        mock.set_keysets_unavailable(true);
        assert!(matches!(
            wallet.keyset(inactive.id).await,
            Err(Error::HttpError(Some(503), _))
        ));
        mock.set_keysets_unavailable(false);
        assert_eq!(wallet.active_keyset().await.unwrap().id, active.id);
        assert!(db.get_keys(&inactive.id).await.unwrap().is_none());
        assert_eq!(
            wallet.keyset(inactive.id).await.unwrap().keys,
            inactive.keys
        );
        assert_eq!(
            mock.get_mint_keyset_requests(),
            vec![inactive.id, active.id, inactive.id]
        );
        assert_eq!(mock.keyset_list_requests.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn missing_keys_keep_metadata_calls_offline_and_refresh_on_key_lookup() {
        let db = create_test_db().await;
        let active = test_keyset();
        let inactive = make_inactive_keyset();
        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(vec![active.clone(), inactive.clone()]));
        db.add_mint(test_mint_url(), None).await.unwrap();
        db.add_mint_keysets(
            test_mint_url(),
            vec![
                keyset_info(&active),
                keyset_info(&inactive),
                msat_info(&active),
            ],
        )
        .await
        .unwrap();
        let wallet = create_test_wallet_with_mock(db.clone(), mock.clone()).await;
        wallet.set_metadata_cache_ttl(None);

        assert!(matches!(
            wallet.keysets(KeysetLoadPolicy::CacheOnly).await,
            Err(Error::UnknownKeySet)
        ));
        let token = Token::new(
            test_mint_url(),
            vec![test_proof(inactive.id, 1)],
            None,
            CurrencyUnit::Sat,
        );
        wallet.token_proofs(&token).await.unwrap();
        assert_eq!(
            wallet.get_keyset_fees_by_id(active.id).await.unwrap(),
            active.input_fee_ppk
        );
        wallet.get_keyset_count_fee(&inactive.id, 1).await.unwrap();
        assert!(mock.get_mint_keyset_requests().is_empty());
        assert_eq!(mock.keyset_list_requests.load(Ordering::Relaxed), 0);
        assert_eq!(mock.mint_info_requests.load(Ordering::Relaxed), 0);

        // Requesting keys for a listed keyset without keys escalates once to refresh
        // and heals the cache and database for subsequent operations.
        assert_eq!(wallet.keyset(active.id).await.unwrap().keys, active.keys);
        assert_eq!(wallet.active_keyset().await.unwrap().id, active.id);
        assert_eq!(wallet.keysets(Default::default()).await.unwrap().len(), 2);
        assert_eq!(mock.keyset_list_requests.load(Ordering::Relaxed), 1);
        assert_eq!(mock.mint_info_requests.load(Ordering::Relaxed), 1);

        let offline = create_test_wallet_with_mock(db, mock.clone()).await;
        assert_eq!(
            offline
                .keysets(KeysetLoadPolicy::CacheOnly)
                .await
                .unwrap()
                .len(),
            2
        );
        assert_eq!(mock.keyset_list_requests.load(Ordering::Relaxed), 1);
        assert_eq!(mock.mint_info_requests.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn missing_keys_on_other_unit_do_not_trigger_refresh() {
        let db = create_test_db().await;
        let active = test_keyset();
        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(vec![active.clone()]));
        db.add_mint(test_mint_url(), None).await.unwrap();
        db.add_keys(active.clone()).await.unwrap();
        db.add_mint_keysets(
            test_mint_url(),
            vec![keyset_info(&active), msat_info(&active)],
        )
        .await
        .unwrap();

        let wallet = create_test_wallet_with_mock(db, mock.clone()).await;
        wallet.set_metadata_cache_ttl(None);

        assert_eq!(wallet.keysets(Default::default()).await.unwrap().len(), 1);
        assert_eq!(
            wallet
                .active_keyset_with_policy(KeysetLoadPolicy::CacheOnly)
                .await
                .unwrap()
                .id,
            active.id
        );
        assert_eq!(wallet.keyset(active.id).await.unwrap().keys, active.keys);
        assert_eq!(mock.keyset_list_requests.load(Ordering::Relaxed), 0);
        assert_eq!(mock.mint_info_requests.load(Ordering::Relaxed), 0);
        assert!(mock.get_mint_keyset_requests().is_empty());

        // Online active_keyset() refreshes once for a DB-only listing without
        // fetching keys for either unit, and does not refresh again because
        // another unit lacks keys.
        assert_eq!(wallet.active_keyset().await.unwrap().id, active.id);
        assert_eq!(wallet.active_keyset().await.unwrap().id, active.id);
        assert_eq!(mock.keyset_list_requests.load(Ordering::Relaxed), 1);
        assert!(mock.get_mint_keyset_requests().is_empty());
    }

    #[tokio::test]
    async fn active_keyset_discovers_rotation_when_cached_active_lacks_keys() {
        let db = create_test_db().await;
        let old_active = test_keyset();
        let mut rotated = make_inactive_keyset();
        rotated.active = Some(true);

        db.add_mint(test_mint_url(), None).await.unwrap();
        db.add_mint_keysets(test_mint_url(), vec![keyset_info(&old_active)])
            .await
            .unwrap();

        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(vec![rotated.clone()]));
        let wallet = create_test_wallet_with_mock(db, mock.clone()).await;
        wallet.set_metadata_cache_ttl(None);

        let selected = wallet
            .active_keyset()
            .await
            .expect("refresh should discover rotated active keyset");
        assert_eq!(selected.id, rotated.id);
        assert_eq!(mock.keyset_list_requests.load(Ordering::Relaxed), 1);

        // Subsequent lookups must not re-fetch just because the unlisted old keyset
        // row still has no keys in metadata.
        assert_eq!(wallet.active_keyset().await.unwrap().id, rotated.id);
        assert_eq!(wallet.keysets(Default::default()).await.unwrap().len(), 1);
        assert!(matches!(
            wallet.keyset(old_active.id).await,
            Err(Error::UnknownKeySet)
        ));
        assert_eq!(mock.keyset_list_requests.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn missing_key_refresh_surfaces_errors_for_fresh_and_stale_cache() {
        let db = create_test_db().await;
        let active = test_keyset();
        db.add_mint(test_mint_url(), None).await.unwrap();
        db.add_mint_keysets(test_mint_url(), vec![keyset_info(&active)])
            .await
            .unwrap();

        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(vec![active.clone()]));
        mock.set_keysets_unavailable(true);
        let wallet = create_test_wallet_with_mock(db, mock.clone()).await;
        wallet.set_metadata_cache_ttl(None);

        // Fresh cache loaded from DB without keys surfaces transport and verification errors.
        assert!(matches!(
            wallet.keyset(active.id).await,
            Err(Error::HttpError(Some(503), _))
        ));
        assert!(matches!(
            wallet.keysets(Default::default()).await,
            Err(Error::HttpError(Some(503), _))
        ));

        mock.set_keysets_unavailable(false);
        mock.set_mint_keyset_override(Some(make_inactive_keyset()));
        assert!(matches!(
            wallet.keyset(active.id).await,
            Err(Error::NUT02(
                cdk_common::nuts::nut02::Error::IncorrectKeysetId
            ))
        ));

        // Stale cache without keys also preserves the refresh error without double-fetching.
        mock.set_mint_keyset_override(None);
        mock.set_keysets_unavailable(true);
        wallet.set_metadata_cache_ttl(Some(std::time::Duration::ZERO));

        for check in [
            wallet.keyset(active.id).await.map(|_| ()),
            wallet.keysets(Default::default()).await.map(|_| ()),
            wallet.active_keyset().await.map(|_| ()),
        ] {
            assert!(matches!(check, Err(Error::HttpError(Some(503), _))));
        }
        assert_eq!(mock.keyset_list_requests.load(Ordering::Relaxed), 6);
    }

    #[tokio::test]
    async fn partial_cache_with_missing_active_keys_surfaces_refresh_error() {
        let db = create_test_db().await;
        let active = test_keyset();
        let inactive = make_inactive_keyset();
        db.add_mint(test_mint_url(), None).await.unwrap();
        db.add_keys(inactive.clone()).await.unwrap();
        db.add_mint_keysets(
            test_mint_url(),
            vec![keyset_info(&active), keyset_info(&inactive)],
        )
        .await
        .unwrap();

        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(vec![active.clone(), inactive.clone()]));
        mock.set_keysets_unavailable(true);
        let wallet = create_test_wallet_with_mock(db, mock).await;
        wallet.set_metadata_cache_ttl(None);

        // `active_keyset()` must surface the refresh failure rather than
        // reporting `NoActiveKeyset` just because an inactive keyset has keys.
        assert!(matches!(
            wallet.active_keyset().await,
            Err(Error::HttpError(Some(503), _))
        ));

        // `load_keysets_with_active()` still returns the cached inactive keyset
        // for offline no-output operations while recording the refresh error on
        // `active_keyset`.
        let snapshot = wallet
            .load_keysets_with_active(KeysetLoadPolicy::CacheThenNetwork)
            .await
            .expect("cached inactive keyset should remain available");
        assert_eq!(snapshot.keysets.len(), 1);
        assert_eq!(snapshot.keysets[0].id, inactive.id);
        assert!(matches!(
            snapshot.active_keyset,
            Err(Error::HttpError(Some(503), _))
        ));
    }

    /// A wallet whose keyset cache is primed and never goes stale, so a later
    /// change to the mock's answer is visible only to code that refreshes.
    async fn wallet_with_primed_cache(keysets: Vec<KeySet>) -> (Wallet, Arc<MockMintConnector>) {
        let db = create_test_db().await;
        db.add_mint(test_mint_url(), None)
            .await
            .expect("mint should be stored");

        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(keysets));

        let wallet = create_test_wallet_with_mock(db, mock.clone()).await;
        wallet.set_metadata_cache_ttl(None);
        wallet
            .keysets(KeysetLoadPolicy::Refresh)
            .await
            .expect("keysets should prime the cache");

        (wallet, mock)
    }

    /// The keysets a mint answers with after rotating away from `expired`.
    fn rotation_away_from(expired: &KeySet) -> (Vec<KeySet>, Id) {
        let mut deactivated = expired.clone();
        deactivated.active = Some(false);

        let mut rotated = make_inactive_keyset();
        rotated.active = Some(true);
        let rotated_id = rotated.id;

        (vec![deactivated, rotated], rotated_id)
    }

    #[tokio::test]
    async fn active_keyset_skips_an_expired_keyset() {
        let mut expired = make_expired_keyset();
        expired.active = Some(true);

        let mut unexpired = test_keyset();
        unexpired.input_fee_ppk = expired.input_fee_ppk + 100;

        let wallet = wallet_with_keysets(vec![expired, unexpired.clone()]).await;

        let keyset = wallet.active_keyset().await.expect("keyset should resolve");
        assert_eq!(keyset.id, unexpired.id);
    }

    #[tokio::test]
    async fn active_keyset_reports_no_active_keyset_when_none_is_active() {
        let wallet = wallet_with_keysets(vec![make_inactive_keyset()]).await;

        assert!(matches!(
            wallet.active_keyset().await,
            Err(Error::NoActiveKeyset)
        ));
    }

    /// A caller prices a whole transaction against the list this returns, so
    /// the escalating refresh has to hand back the list it selected from and
    /// not the stale one the first verdict came from.
    #[tokio::test]
    async fn load_keysets_with_active_returns_the_list_it_selected_from() {
        let expired = make_expired_keyset();
        let (wallet, mock) = wallet_with_primed_cache(vec![expired.clone()]).await;

        let (rotation, rotated_id) = rotation_away_from(&expired);
        mock.set_mint_keys_response(Ok(rotation));

        let snapshot = wallet
            .load_keysets_with_active(KeysetLoadPolicy::CacheThenNetwork)
            .await
            .expect("the mint answers");

        assert_eq!(
            snapshot
                .active_keyset
                .expect("the rotated keyset is active and unexpired")
                .id,
            rotated_id
        );
        assert!(snapshot.keysets.iter().any(|k| k.id == rotated_id));
    }

    /// A refresh that reaches no further than the cache leaves the list and the
    /// verdict in agreement, so a caller cannot read a failure against a list
    /// that can sign.
    #[tokio::test]
    async fn load_keysets_with_active_agrees_with_its_list_when_the_refresh_fails() {
        let expired = make_expired_keyset();
        let (wallet, mock) = wallet_with_primed_cache(vec![expired.clone()]).await;

        let (rotation, rotated_id) = rotation_away_from(&expired);
        mock.set_mint_keys_response(Ok(rotation));
        mock.set_keysets_unavailable(true);

        let snapshot = wallet
            .load_keysets_with_active(KeysetLoadPolicy::CacheThenNetwork)
            .await
            .expect("the cache answers for the list");

        assert!(matches!(snapshot.active_keyset, Err(Error::ExpiredKeyset)));
        assert!(snapshot.keysets.iter().all(|k| k.id != rotated_id));
    }

    #[tokio::test]
    async fn active_keyset_does_not_retry_a_refresh_attempt_for_a_stale_cache() {
        let (wallet, mock) = wallet_with_primed_cache(vec![make_expired_keyset()]).await;
        wallet.set_metadata_cache_ttl(Some(std::time::Duration::ZERO));

        for unavailable in [false, true] {
            mock.set_keysets_unavailable(unavailable);
            let before = mock.keyset_list_requests.load(Ordering::Relaxed);
            assert!(matches!(
                wallet.active_keyset().await,
                Err(Error::ExpiredKeyset)
            ));
            assert_eq!(
                mock.keyset_list_requests.load(Ordering::Relaxed),
                before + 1
            );
        }
    }

    /// A cache holding no active keyset at all is stale in the same way.
    #[tokio::test]
    async fn active_keyset_refreshes_when_no_cached_keyset_is_active() {
        let (wallet, mock) = wallet_with_primed_cache(vec![make_inactive_keyset()]).await;

        let rotated = test_keyset();
        mock.set_mint_keys_response(Ok(vec![make_inactive_keyset(), rotated.clone()]));

        let keyset = wallet
            .active_keyset()
            .await
            .expect("the mint has an active keyset");

        assert_eq!(keyset.id, rotated.id);
    }

    /// `CacheOnly` promises no network access, so it reports the cached verdict
    /// even when the mint is already answering with a usable keyset.
    #[tokio::test]
    async fn active_keyset_with_cache_only_policy_stays_offline() {
        let expired = make_expired_keyset();
        let (wallet, mock) = wallet_with_primed_cache(vec![expired.clone()]).await;

        let (rotation, _) = rotation_away_from(&expired);
        mock.set_mint_keys_response(Ok(rotation));

        assert!(matches!(
            wallet
                .active_keyset_with_policy(KeysetLoadPolicy::CacheOnly)
                .await,
            Err(Error::ExpiredKeyset)
        ));
    }

    /// A mint that really has only an expired active keyset still reports
    /// expiry, and the refusal is not latched: the next call asks again.
    #[tokio::test]
    async fn active_keyset_reports_expiry_when_the_mint_confirms_it() {
        let expired = make_expired_keyset();
        let (wallet, mock) = wallet_with_primed_cache(vec![expired.clone()]).await;

        assert!(matches!(
            wallet.active_keyset().await,
            Err(Error::ExpiredKeyset)
        ));

        let (rotation, rotated_id) = rotation_away_from(&expired);
        mock.set_mint_keys_response(Ok(rotation));

        let keyset = wallet
            .active_keyset()
            .await
            .expect("the refusal must not latch");

        assert_eq!(keyset.id, rotated_id);
    }

    #[tokio::test]
    async fn token_proofs_decodes_inactive_keyset_proofs() {
        let active_ks = test_keyset();
        let active_id = active_ks.id;

        let inactive_ks = make_inactive_keyset();
        let inactive_id = inactive_ks.id;

        let db = create_test_db().await;
        let mint_url = test_mint_url();
        db.add_mint(mint_url.clone(), None)
            .await
            .expect("mint should be stored");

        let mock = MockMintConnector::new();
        mock.set_mint_keys_response(Ok(vec![active_ks.clone(), inactive_ks.clone()]));
        let mock = Arc::new(mock);

        let wallet = create_test_wallet_with_mock(db, mock).await;

        let token = Token::new(
            mint_url,
            vec![test_proof(inactive_id, 1)],
            None,
            CurrencyUnit::Sat,
        );

        let active_keysets: Vec<KeySetInfo> = wallet
            .keysets(Default::default())
            .await
            .expect("keysets should load")
            .into_iter()
            .filter(|k| k.active.unwrap_or(false))
            .map(|ks| KeySetInfo {
                id: ks.id,
                unit: ks.unit,
                active: ks.active.unwrap_or(true),
                input_fee_ppk: ks.input_fee_ppk,
                final_expiry: ks.final_expiry,
            })
            .collect();
        assert_eq!(active_keysets.len(), 1);
        assert_eq!(active_keysets[0].id, active_id);
        assert!(
            token.proofs(&active_keysets).is_err(),
            "active-only keysets should not decode an inactive keyset proof"
        );

        let proofs = wallet
            .token_proofs(&token)
            .await
            .expect("all keysets should decode an inactive keyset proof");
        assert_eq!(proofs.len(), 1);
        assert_eq!(proofs[0].keyset_id, inactive_id);
    }

    /// Verify that receiving a token with proofs from an inactive keyset
    /// succeeds through the full receive preparation phase: token decoding,
    /// fee calculation, and active keyset selection for swap outputs.
    #[tokio::test]
    async fn receive_prepares_swap_for_inactive_keyset_proofs() {
        use crate::wallet::receive::saga::ReceiveSaga;
        use crate::wallet::ReceiveOptions;

        let inactive_ks = make_inactive_keyset();
        let inactive_id = inactive_ks.id;

        let db = create_test_db().await;
        let mint_url = test_mint_url();
        db.add_mint(mint_url.clone(), None)
            .await
            .expect("mint should be stored");

        let mock = MockMintConnector::new();
        mock.set_mint_keys_response(Ok(vec![test_keyset(), inactive_ks]));
        let mock = Arc::new(mock);

        let wallet = create_test_wallet_with_mock(db, mock).await;

        // Build proofs as if they came from the inactive keyset
        let proofs = vec![test_proof(inactive_id, 2), test_proof(inactive_id, 1)];

        let saga = ReceiveSaga::new(&wallet);
        // Prepare decodes proofs, looks up the inactive keyset for DLEQ
        // verification, calculates fees, and selects the active keyset for
        // swap outputs. If inactive keysets are not properly loaded, this
        // call would fail with UnknownKeySet.
        let _prepared = saga
            .prepare(proofs, ReceiveOptions::default(), None, None)
            .await
            .expect("prepare should succeed with inactive keyset proofs");
    }

    /// When the active keyset changes after refresh, retry_on_inactive_keyset
    /// should retry and return the second attempt's result.
    #[tokio::test]
    async fn retry_on_inactive_keyset_retries_when_keyset_changes() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        db.add_mint(mint_url.clone(), None).await.unwrap();

        let mock = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db, mock.clone()).await;

        // Prime the cache with the original keyset
        wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();

        // Build a new keyset that will become the active one after rotation
        let new_keyset = make_inactive_keyset();
        let mut rotated = new_keyset;
        rotated.active = Some(true);

        // Deactivate the old keyset
        let mut old = test_keyset();
        old.active = Some(false);

        let call_count = Arc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();
        let mock_clone = mock.clone();

        let result = wallet
            .retry_on_inactive_keyset(|| {
                let call_count = call_count_clone.clone();
                let mock = mock_clone.clone();
                let old = old.clone();
                let rotated = rotated.clone();
                async move {
                    let n = call_count.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // Before the retry, rotate the keysets on the mock
                        // so the refresh picks up the new active keyset.
                        mock.set_mint_keys_response(Ok(vec![old, rotated]));
                        Err(Error::InactiveKeyset)
                    } else {
                        Ok(42u32)
                    }
                }
            })
            .await;

        assert_eq!(result.unwrap(), 42);
        assert_eq!(call_count.load(Ordering::SeqCst), 2);
    }

    /// When the active keyset does NOT change after refresh,
    /// retry_on_inactive_keyset should not retry.
    #[tokio::test]
    async fn retry_on_inactive_keyset_no_retry_when_keyset_unchanged() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        db.add_mint(mint_url.clone(), None).await.unwrap();

        let mock = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db, mock).await;

        // Prime the cache
        wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();

        let call_count = Arc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();

        let result: Result<u32, Error> = wallet
            .retry_on_inactive_keyset(|| {
                let call_count = call_count_clone.clone();
                async move {
                    call_count.fetch_add(1, Ordering::SeqCst);
                    Err(Error::InactiveKeyset)
                }
            })
            .await;

        assert!(matches!(result, Err(Error::InactiveKeyset)));
        // Should only be called once — no retry since keyset didn't change
        assert_eq!(call_count.load(Ordering::SeqCst), 1);
    }

    /// When the operation succeeds on the first try, no retry logic runs.
    #[tokio::test]
    async fn retry_on_inactive_keyset_no_retry_on_success() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        db.add_mint(mint_url.clone(), None).await.unwrap();

        let mock = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db, mock).await;

        // Prime the cache
        wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();

        let call_count = Arc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();

        let result = wallet
            .retry_on_inactive_keyset(|| {
                let call_count = call_count_clone.clone();
                async move {
                    call_count.fetch_add(1, Ordering::SeqCst);
                    Ok(99u32)
                }
            })
            .await;

        assert_eq!(result.unwrap(), 99);
        assert_eq!(call_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn retry_on_inactive_keyset_retries_when_only_the_unexpired_keyset_rotates() {
        let mut expired = make_expired_keyset();
        expired.active = Some(true);
        expired.input_fee_ppk = 1;
        expired.id = Id::v2_from_data(
            &expired.keys,
            &expired.unit,
            expired.input_fee_ppk,
            expired.final_expiry,
        );

        let old = test_keyset();
        assert!(old.input_fee_ppk > expired.input_fee_ppk);

        let db = create_test_db().await;
        db.add_mint(test_mint_url(), None)
            .await
            .expect("mint should be stored");

        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(vec![expired.clone(), old.clone()]));
        let wallet = create_test_wallet_with_mock(db, mock.clone()).await;

        wallet
            .keysets(KeysetLoadPolicy::Refresh)
            .await
            .expect("keysets should prime the cache");

        let mut rotated = make_inactive_keyset();
        rotated.active = Some(true);

        let mut deactivated = old;
        deactivated.active = Some(false);

        let call_count = Arc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();
        let mock_clone = mock.clone();

        let result = wallet
            .retry_on_inactive_keyset(|| {
                let call_count = call_count_clone.clone();
                let mock = mock_clone.clone();
                let rotation = vec![expired.clone(), deactivated.clone(), rotated.clone()];
                async move {
                    if call_count.fetch_add(1, Ordering::SeqCst) == 0 {
                        mock.set_mint_keys_response(Ok(rotation));
                        Err(Error::InactiveKeyset)
                    } else {
                        Ok(7u32)
                    }
                }
            })
            .await;

        assert_eq!(result.expect("the retry should succeed"), 7);
        assert_eq!(call_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn retry_on_inactive_keyset_retries_on_expired_keyset_when_rotated() {
        let old = test_keyset();

        let db = create_test_db().await;
        db.add_mint(test_mint_url(), None)
            .await
            .expect("mint should be stored");

        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(vec![old.clone()]));
        let wallet = create_test_wallet_with_mock(db, mock.clone()).await;

        wallet
            .keysets(KeysetLoadPolicy::Refresh)
            .await
            .expect("keysets should prime the cache");

        let mut rotated = make_inactive_keyset();
        rotated.active = Some(true);

        let mut deactivated = old;
        deactivated.active = Some(false);

        let call_count = Arc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();
        let mock_clone = mock.clone();

        let result = wallet
            .retry_on_inactive_keyset(|| {
                let call_count = call_count_clone.clone();
                let mock = mock_clone.clone();
                let rotation = vec![deactivated.clone(), rotated.clone()];
                async move {
                    if call_count.fetch_add(1, Ordering::SeqCst) == 0 {
                        mock.set_mint_keys_response(Ok(rotation));
                        Err(Error::ExpiredKeyset)
                    } else {
                        Ok(42u32)
                    }
                }
            })
            .await;

        assert_eq!(result.expect("the retry should succeed"), 42);
        assert_eq!(call_count.load(Ordering::SeqCst), 2);
    }

    /// When the in-memory cache's TTL has expired, `CacheThenNetwork` should
    /// fetch fresh data from the mint — not return stale data from the database.
    #[tokio::test]
    async fn load_fetches_from_mint_when_ttl_expired() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        db.add_mint(mint_url.clone(), None).await.unwrap();

        let mock = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db, mock.clone()).await;

        // Prime cache + DB with the default keyset (fee = 101)
        let initial = wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();
        let initial_fee = initial[0].input_fee_ppk;
        assert_eq!(initial_fee, 101);

        // Expire the cache immediately
        wallet.set_metadata_cache_ttl(Some(std::time::Duration::ZERO));

        // Update the mock to return a keyset with a different fee
        let mut updated_keyset = test_keyset();
        updated_keyset.input_fee_ppk = 999;
        mock.set_mint_keys_response(Ok(vec![updated_keyset]));

        // CacheThenNetwork should fetch from mint since TTL expired
        let refreshed = wallet
            .keysets(KeysetLoadPolicy::CacheThenNetwork)
            .await
            .unwrap();
        assert_eq!(
            refreshed[0].input_fee_ppk, 999,
            "expected fresh data from mint, got stale cache/db data"
        );
    }
}
