//! Shared test fixtures and builders for federation unit and integration tests.

use std::collections::BTreeMap;
use std::str::FromStr;

use cashu::mint_url::MintUrl;
use cashu::nuts::nut01::BlsSecretKey;
use cashu::{Amount, CurrencyUnit, SecretKey};

use super::{
    generate_trusted_dealer_configs, FederationConfig, MemberConfigPrivate, MemberId,
    ThresholdParams, TrustedDealerKeysetSpec, TrustedDealerMember,
};

/// Build a valid non-zero [`MemberId`] for tests.
///
/// # Panics
///
/// Panics if `value == 0`.
#[must_use]
pub fn member_id(value: u16) -> MemberId {
    MemberId::new(value).expect("valid test member id")
}

/// Build a deterministic placeholder [`MemberConfigPrivate`] for tests.
///
/// # Panics
///
/// Panics if `value == 0`.
#[must_use]
pub fn private_member(value: u16) -> MemberConfigPrivate {
    MemberConfigPrivate {
        federation_id: None,
        member_id: member_id(value),
        identity_secret_key: SecretKey::from_slice(&[value as u8; 32]).expect("identity secret"),
        keyset_secret_shares: BTreeMap::new(),
        setup_transcript_hash: None,
    }
}

/// Fluent builder for deterministic trusted-dealer test federations.
///
/// Replaces duplicated `transport_config*` and `generate_trusted_dealer_configs`
/// setup boilerplate across `cdk-common`, `cdk`, `cdk-federation`, `cdk-axum`,
/// and `cdk-integration-tests`.
#[derive(Debug, Clone)]
pub struct TestFederationBuilder {
    member_ids: Vec<MemberId>,
    threshold_params: Option<ThresholdParams>,
    federation_api_urls: Option<Vec<MintUrl>>,
    keysets: Option<Vec<TrustedDealerKeysetSpec>>,
    coefficient_seed: u8,
    api_url_suffix: &'static str,
}

impl Default for TestFederationBuilder {
    fn default() -> Self {
        Self::new(2)
    }
}

impl TestFederationBuilder {
    /// Start a builder with `member_count` sequential members `1..=member_count`.
    #[must_use]
    pub fn new(member_count: u16) -> Self {
        Self {
            member_ids: (1..=member_count).map(member_id).collect(),
            threshold_params: None,
            federation_api_urls: None,
            keysets: None,
            coefficient_seed: 11,
            api_url_suffix: "/api",
        }
    }

    /// Override explicit member IDs.
    #[must_use]
    pub fn with_member_ids<I>(mut self, ids: I) -> Self
    where
        I: IntoIterator<Item = MemberId>,
    {
        self.member_ids = ids.into_iter().collect();
        self
    }

    /// Override threshold parameters.
    #[must_use]
    pub fn with_threshold(mut self, threshold_params: ThresholdParams) -> Self {
        self.threshold_params = Some(threshold_params);
        self
    }

    /// Override federation API URLs for each member.
    #[must_use]
    pub fn with_federation_api_urls(mut self, urls: Vec<MintUrl>) -> Self {
        self.federation_api_urls = Some(urls);
        self
    }

    /// Override keyset specifications.
    #[must_use]
    pub fn with_keysets(mut self, keysets: Vec<TrustedDealerKeysetSpec>) -> Self {
        self.keysets = Some(keysets);
        self
    }

    /// Override starting byte seed for default BLS polynomial coefficients.
    #[must_use]
    pub fn with_coefficient_seed(mut self, seed: u8) -> Self {
        self.coefficient_seed = seed;
        self
    }

    /// Override suffix appended to default `https://fed{i}.example.com` URLs.
    #[must_use]
    pub fn with_api_url_suffix(mut self, suffix: &'static str) -> Self {
        self.api_url_suffix = suffix;
        self
    }

    /// Generate the public federation config and ordered per-member private configs.
    ///
    /// # Panics
    ///
    /// Panics if the configured test parameters are invalid.
    #[must_use]
    pub fn build(self) -> (FederationConfig, Vec<MemberConfigPrivate>) {
        let member_count =
            u16::try_from(self.member_ids.len()).expect("test member count fits u16");
        let threshold_params = self.threshold_params.unwrap_or_else(|| match member_count {
            2 => ThresholdParams::new(2, 2, 2).expect("2-of-2 threshold params"),
            3 => ThresholdParams::new(3, 2, 2).expect("2-of-3 threshold params"),
            n => ThresholdParams::with_bft_consensus(n, (n / 2) + 1).expect("bft threshold params"),
        });

        let api_urls = self.federation_api_urls.unwrap_or_else(|| {
            (1..=member_count)
                .map(|index| {
                    MintUrl::from_str(&format!(
                        "https://fed{index}.example.com{}",
                        self.api_url_suffix
                    ))
                    .expect("federation api url")
                })
                .collect()
        });
        assert_eq!(
            self.member_ids.len(),
            api_urls.len(),
            "federation API URLs must match member count"
        );

        let members = self
            .member_ids
            .iter()
            .zip(api_urls)
            .enumerate()
            .map(|(index, (&id, federation_api_url))| {
                let ord = u16::try_from(index + 1).expect("member ordinal");
                TrustedDealerMember::new(
                    id,
                    MintUrl::from_str(&format!("https://mint{ord}.example.com"))
                        .expect("public mint url"),
                    federation_api_url,
                    SecretKey::from_slice(&[ord as u8; 32]).expect("identity secret"),
                )
            })
            .collect();

        let keysets = self.keysets.unwrap_or_else(|| {
            let coefficients = (0..threshold_params.signature_threshold)
                .map(|offset| {
                    let seed = self
                        .coefficient_seed
                        .saturating_add(u8::try_from(offset).expect("threshold fits u8"));
                    BlsSecretKey::from_reduced_bytes(&[seed; 32])
                })
                .collect();
            vec![TrustedDealerKeysetSpec::new(
                CurrencyUnit::Sat,
                true,
                0,
                None,
                BTreeMap::from([(Amount::from(1), coefficients)]),
            )]
        });

        let bundle = generate_trusted_dealer_configs(threshold_params, members, keysets)
            .expect("trusted dealer bundle");
        let private_configs = self
            .member_ids
            .iter()
            .map(|id| {
                bundle
                    .private_configs
                    .get(id)
                    .expect("member private config")
                    .clone()
            })
            .collect();

        (bundle.public_config, private_configs)
    }
}
