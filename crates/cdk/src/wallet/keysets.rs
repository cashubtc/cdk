use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use cdk_common::amount::{FeeAndAmounts, KeysetFeeAndAmounts};
use cdk_common::wallet::KeysetLoadPolicy;
use tracing::instrument;

use crate::nuts::{Id, KeySet, KeySetInfo, Keys, Proofs, Token};
use crate::wallet::mint_metadata_cache::MintMetadata;
use crate::{ensure_cdk, Error, Wallet};

#[derive(Debug)]
pub(crate) struct KeysetSnapshot {
    pub(crate) metadata: Arc<MintMetadata>,
    pub(crate) keysets: Vec<KeySet>,
    pub(crate) active_keyset: Result<KeySet, Error>,
}

impl Wallet {
    async fn load_metadata_with_policy(
        &self,
        policy: KeysetLoadPolicy,
    ) -> Result<Arc<MintMetadata>, Error> {
        match policy {
            KeysetLoadPolicy::CacheOnly => self.metadata_cache.load_cached(&self.localstore).await,
            KeysetLoadPolicy::CacheThenNetwork => {
                self.metadata_cache
                    .load(&self.localstore, &self.client)
                    .await
            }
            KeysetLoadPolicy::Refresh => {
                match self
                    .metadata_cache
                    .load_from_mint(&self.localstore, &self.client)
                    .await
                {
                    Ok(m) => Ok(m),
                    Err(e) => match self.metadata_cache.get_cached() {
                        Some(m) => {
                            tracing::warn!(
                                "Failed to refresh keysets from mint: {}. Using cached data.",
                                e
                            );
                            Ok(m)
                        }
                        None => Err(e),
                    },
                }
            }
        }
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
            .keysets
            .values()
            .filter(|keyset| keyset.unit == self.unit && keyset.is_expired())
            .map(|keyset| keyset.id)
            .collect())
    }

    /// Borrow shared `Arc<Keys>` for a single keyset without cloning the `Keys` map.
    pub(crate) async fn keyset_keys_with_policy(
        &self,
        keyset_id: Id,
        policy: KeysetLoadPolicy,
    ) -> Result<Arc<Keys>, Error> {
        let metadata = self.load_metadata_with_policy(policy).await?;
        let ks = metadata
            .keysets
            .get(&keyset_id)
            .filter(|ks| ks.unit == self.unit)
            .ok_or(Error::UnknownKeySet)?;
        metadata
            .keys
            .get(&ks.id)
            .cloned()
            .ok_or(Error::UnknownKeySet)
    }

    /// Get all keysets for this wallet's unit.
    ///
    /// Tries a fresh fetch from the mint. On failure, falls back to any
    /// cached/persisted data. Only hard-fails when the cache is empty
    /// (first-ever fetch).
    #[instrument(skip(self))]
    pub async fn keysets(&self, policy: KeysetLoadPolicy) -> Result<Vec<KeySet>, Error> {
        let metadata = self.load_metadata_with_policy(policy).await?;

        let keysets = self.keysets_from_metadata(&metadata);
        ensure_cdk!(!keysets.is_empty(), Error::UnknownKeySet);
        Ok(keysets)
    }

    fn keysets_from_metadata(&self, metadata: &MintMetadata) -> Vec<KeySet> {
        metadata
            .keysets
            .values()
            .filter(|ks| ks.unit == self.unit)
            .filter_map(|ks| {
                let keys = metadata.keys.get(&ks.id)?;
                Some(KeySet {
                    id: ks.id,
                    unit: ks.unit.clone(),
                    active: Some(ks.active),
                    keys: (**keys).clone(),
                    input_fee_ppk: ks.input_fee_ppk,
                    final_expiry: ks.final_expiry,
                })
            })
            .collect()
    }

    /// Get the active keyset with the lowest fees.
    ///
    /// Filters the output of [`keysets()`](Self::keysets) for active keysets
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
    /// When `policy` is [`KeysetLoadPolicy::CacheThenNetwork`] and cached
    /// metadata leaves no usable active keyset ([`Error::ExpiredKeyset`] or
    /// [`Error::NoActiveKeyset`]), refreshes once from the mint before
    /// concluding none exists, so an operator keyset rotation behind a
    /// long-lived cache is discovered.
    pub(crate) async fn load_keysets_with_active(
        &self,
        policy: KeysetLoadPolicy,
    ) -> Result<KeysetSnapshot, Error> {
        let (mut metadata, can_refresh) = match policy {
            KeysetLoadPolicy::CacheThenNetwork => {
                let (metadata, refresh_attempted) = self
                    .metadata_cache
                    .load_with_refresh_status(&self.localstore, &self.client)
                    .await?;
                (metadata, !refresh_attempted)
            }
            _ => (self.load_metadata_with_policy(policy).await?, false),
        };
        let mut keysets = self.keysets_from_metadata(&metadata);
        let mut active_keyset = select_active_keyset(&keysets).cloned();
        if can_refresh && active_keyset.is_err() {
            metadata = self
                .load_metadata_with_policy(KeysetLoadPolicy::Refresh)
                .await?;
            keysets = self.keysets_from_metadata(&metadata);
            active_keyset = select_active_keyset(&keysets).cloned();
        }

        ensure_cdk!(!keysets.is_empty(), Error::UnknownKeySet);
        Ok(KeysetSnapshot {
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
        self.load_keysets_with_active(policy).await?.active_keyset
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
        let metadata = self.load_metadata_with_policy(policy).await?;
        let ks = metadata
            .keysets
            .get(&keyset_id)
            .filter(|ks| ks.unit == self.unit)
            .ok_or(Error::UnknownKeySet)?;
        let keys = metadata.keys.get(&ks.id).ok_or(Error::UnknownKeySet)?;
        Ok(KeySet {
            id: ks.id,
            unit: ks.unit.clone(),
            active: Some(ks.active),
            keys: (**keys).clone(),
            input_fee_ppk: ks.input_fee_ppk,
            final_expiry: ks.final_expiry,
        })
    }

    /// Decode proofs from a token using all keysets for this mint.
    ///
    /// Loads both active and inactive keysets so that proofs minted under
    /// any keyset can be decoded and redeemed. Uses keyset info directly
    /// from metadata (not full key material), so keysets whose keys were
    /// not persisted can still be resolved.
    #[instrument(skip(self, token))]
    pub(crate) async fn token_proofs(&self, token: &Token) -> Result<Proofs, Error> {
        let metadata = self
            .metadata_cache
            .load(&self.localstore, &self.client)
            .await?;

        let keysets: Vec<KeySetInfo> = metadata
            .keysets
            .values()
            .filter(|ks| ks.unit == self.unit)
            .map(|ks| (**ks).clone())
            .collect();

        if keysets.is_empty() {
            return Err(Error::UnknownKeySet);
        }

        Ok(token.proofs(&keysets)?)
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
        let metadata = self.load_metadata_with_policy(policy).await?;
        let mut fees = HashMap::new();
        for ks in metadata.keysets.values() {
            if ks.unit != self.unit {
                continue;
            }
            let Some(keys) = metadata.keys.get(&ks.id) else {
                continue;
            };
            fees.insert(ks.id, fee_and_amounts_from_keys(ks.input_fee_ppk, keys));
        }
        if fees.is_empty() {
            return Err(Error::UnknownKeySet);
        }
        Ok(fees)
    }

    /// Get the input fee rate for a specific keyset ID
    pub async fn get_keyset_fees_by_id(&self, keyset_id: Id) -> Result<u64, Error> {
        Ok(self
            .get_keyset_fees_and_amounts_by_id(keyset_id)
            .await?
            .fee())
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
        let metadata = self.load_metadata_with_policy(policy).await?;
        let ks = metadata
            .keysets
            .get(&keyset_id)
            .filter(|ks| ks.unit == self.unit)
            .ok_or(Error::UnknownKeySet)?;
        let keys = metadata.keys.get(&ks.id).ok_or(Error::UnknownKeySet)?;
        Ok(fee_and_amounts_from_keys(ks.input_fee_ppk, keys))
    }
}

fn fee_and_amounts_from_keys(input_fee_ppk: u64, keys: &Keys) -> FeeAndAmounts {
    (
        input_fee_ppk,
        keys.iter()
            .map(|(amount, _)| amount.to_u64())
            .collect::<Vec<_>>(),
    )
        .into()
}

/// Active, unexpired keyset IDs from a loaded snapshot.
pub(crate) fn active_keyset_ids(keysets: &[KeySet]) -> Vec<Id> {
    keysets
        .iter()
        .filter(|k| k.active.unwrap_or(false) && !k.is_expired())
        .map(|k| k.id)
        .collect()
}

/// Map each keyset in a loaded snapshot to its fee and supported denominations.
pub(crate) fn keysets_fee_and_amounts(keysets: &[KeySet]) -> KeysetFeeAndAmounts {
    keysets
        .iter()
        .map(|ks| (ks.id, fee_and_amounts_from_keys(ks.input_fee_ppk, &ks.keys)))
        .collect()
}

/// Pick the cheapest active keyset the mint would still sign outputs on.
pub(crate) fn select_active_keyset(keysets: &[KeySet]) -> Result<&KeySet, Error> {
    ensure_cdk!(
        keysets.iter().any(|k| k.active.unwrap_or(false)),
        Error::NoActiveKeyset
    );

    keysets
        .iter()
        .filter(|k| k.active.unwrap_or(false) && !k.is_expired())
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
        test_keyset, test_mint_url, test_proof, MockMintConnector,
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
