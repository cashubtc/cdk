//! Enrollment and reads for the primary mint's proof-state feed.

use std::collections::HashSet;

use bitcoin::secp256k1::XOnlyPublicKey;
use cdk_common::mint_url::MintUrl;
use cdk_common::nutxx::{
    BatchRequest, Delegate, FirehoseResponse, FirehoseUrls, PrimarySettings, ProofStateEvent,
    Reserve, SequenceRange,
};
use cdk_common::util::tagged_hash::tagged_hash_parts;
use cdk_common::{PublicKey, SecretKey};
use serde::{Deserialize, Serialize};

use super::{Mint, MintBuilder};
use crate::Error;

const PAGE_SIZE: i64 = 1000;
const MAX_SELECTORS: usize = 100;

/// The public reserve and delegates enrolled by the operator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirehoseEnrollment {
    /// Canonical mint URL shared with the nominees, fixed for this feed.
    pub mint_url: MintUrl,
    /// Public reserve hints.
    pub reserve: Reserve,
    /// Ordered delegates and their separate feed credentials.
    pub delegates: Vec<FirehoseDelegate>,
}

/// An enrolled delegate and the public key of its bearer credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirehoseDelegate {
    /// Public nomination.
    pub delegate: Delegate,
    /// Public key derived from an independent, randomly generated bearer secret.
    pub feed_key: PublicKey,
}

impl FirehoseEnrollment {
    fn settings(&self) -> Result<PrimarySettings, Error> {
        let valid_url = |mint: &MintUrl| {
            mint.join("").is_ok_and(|url| {
                url.scheme() == "https"
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
        };
        if !valid_url(&self.mint_url)
            || self.reserve.method != "onchain"
            || self.delegates.is_empty()
        {
            return Err(Error::Custom(
                "Expected a primary HTTPS URL, on-chain reserve and nominees".to_owned(),
            ));
        }
        let mut delay = 0;
        let mut urls = HashSet::new();
        let mut reserve_keys = HashSet::new();
        let mut feed_keys = HashSet::new();
        for entry in &self.delegates {
            let nominee = &entry.delegate;
            let key: XOnlyPublicKey = nominee
                .pubkey
                .parse()
                .map_err(|_| Error::Custom("Invalid delegate reserve key".to_owned()))?;
            if !valid_url(&nominee.mint_url)
                || nominee.pubkey != key.to_string()
                || nominee.delay <= delay
                || (delay == 0 && nominee.delay < 2)
                || nominee.mint_url == self.mint_url
                || !urls.insert(&nominee.mint_url)
                || !reserve_keys.insert(key)
                || !feed_keys.insert(entry.feed_key.x_only_public_key())
            {
                return Err(Error::Custom(
                    "Expected distinct nominees, keys and increasing delays".to_owned(),
                ));
            }
            delay = nominee.delay;
        }
        if !reserve_keys.is_disjoint(&feed_keys) {
            return Err(Error::Custom(
                "Feed and reserve keys must be distinct".to_owned(),
            ));
        }
        Ok(PrimarySettings {
            supported: true,
            reserves: [self.reserve.clone()],
            delegates: self.delegates.iter().map(|d| d.delegate.clone()).collect(),
            firehose: FirehoseUrls {
                sse: self.mint_url.join("v1/firehose/sse")?.to_string(),
                http: self.mint_url.join("v1/firehose/batch")?.to_string(),
            },
        })
    }
}

impl MintBuilder {
    /// Enroll a primary mint before serving requests.
    pub fn with_firehose(mut self, enrollment: FirehoseEnrollment) -> Self {
        self.firehose_enrollment = Some(enrollment);
        self
    }
}

impl Mint {
    /// End the streaming HTTP response when admission closes so the server
    /// can drain. Delegates resume from their last durable event.
    pub async fn firehose_closed(&self) {
        self.operations.closing().cancelled().await;
    }

    /// Atomically enroll this primary and snapshot its existing proof states.
    ///
    /// Repeating an identical enrollment preserves the existing sequence.
    pub async fn enroll_firehose(&self, enrollment: FirehoseEnrollment) -> Result<(), Error> {
        enrollment.settings()?;
        if self.keyset_rotation.is_some() {
            return Err(Error::Custom(
                "Disable automatic keyset rotation before enrolling a primary".to_owned(),
            ));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.require_reserves && self.reserve_rpc.is_none() {
            return Err(Error::Custom(
                "Firehose enrollment requires a reserve RPC".to_owned(),
            ));
        }
        let now = cdk_common::util::unix_time();
        let mut has_sat = false;
        for keyset in self.keysets().keysets {
            if keyset.id.get_version() == cdk_common::KeySetVersion::Version02
                && keyset.final_expiry.is_none_or(|expiry| expiry >= now)
            {
                if keyset.unit != cdk_common::CurrencyUnit::Sat {
                    return Err(Error::Custom(
                        "Only v3 sat keysets support delegation".to_owned(),
                    ));
                }
                has_sat = true;
            }
        }
        if !has_sat {
            return Err(Error::Custom(
                "Firehose enrollment requires a v3 sat keyset".to_owned(),
            ));
        }
        if !self
            .localstore
            .enroll_firehose(&serde_json::to_string(&enrollment)?)
            .await?
            && self.firehose_enrollment().await?.as_ref() != Some(&enrollment)
        {
            return Err(Error::Custom(
                "This mint already has a firehose enrollment".to_owned(),
            ));
        }
        Ok(())
    }

    /// Return the public primary settings for an enrolled firehose.
    pub async fn firehose_settings(&self) -> Result<Option<PrimarySettings>, Error> {
        self.firehose_enrollment()
            .await?
            .map(|e| e.settings())
            .transpose()
    }

    /// Authenticate a delegate and return the enrolled issuer URL.
    pub async fn authenticate_firehose(&self, bearer: &str) -> Result<Option<MintUrl>, Error> {
        let Ok(secret) = SecretKey::from_hex(bearer) else {
            return Ok(None);
        };
        let public_key = secret.public_key();
        Ok(self.firehose_enrollment().await?.and_then(|enrollment| {
            enrollment
                .delegates
                .iter()
                .any(|d| d.feed_key == public_key)
                .then_some(enrollment.mint_url)
        }))
    }

    pub(super) async fn firehose_enrollment(&self) -> Result<Option<FirehoseEnrollment>, Error> {
        self.localstore
            .firehose_registration()
            .await?
            .map(|value| serde_json::from_str(&value).map_err(Error::from))
            .transpose()
    }

    /// Read a page from the authenticated issuer's committed proof-state feed.
    ///
    /// Returns `None` for an empty selection, too many selectors or an invalid sequence.
    pub async fn firehose_batch(
        &self,
        issuer: &MintUrl,
        request: BatchRequest,
    ) -> Result<Option<FirehoseResponse>, Error> {
        let mut ranges = request.ranges;
        ranges.extend(request.indexes.into_iter().map(|seq| SequenceRange {
            from: seq,
            to: Some(seq),
        }));
        if ranges.is_empty()
            || ranges.len() > MAX_SELECTORS
            || ranges
                .iter()
                .any(|range| range.from < 0 || range.to.is_some_and(|to| to < range.from))
        {
            return Ok(None);
        }
        let page = self.localstore.read_firehose(&ranges, PAGE_SIZE).await?;
        let issuer = issuer.to_string();
        Ok(Some(FirehoseResponse {
            latest: page.latest,
            events: page
                .events
                .into_iter()
                .map(|event| ProofStateEvent {
                    seq: event.seq,
                    proof_hash: proof_hash(&issuer, &event.y),
                    state: event.state,
                })
                .collect(),
        }))
    }
}

pub(super) fn proof_hash(issuer: &str, y: &cdk_common::ProofId) -> String {
    cdk_common::util::hex::encode(tagged_hash_parts(
        "Cashu_DelegationProof",
        &[issuer.as_bytes(), y.as_bytes()],
    ))
}
