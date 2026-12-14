//! Cashu Token
//!
//! <https://github.com/cashubtc/nuts/blob/main/00.md>

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use bitcoin::base64::engine::{general_purpose, GeneralPurpose};
use bitcoin::base64::{alphabet, Engine as _};
use bitcoin::hashes::sha256;
use serde::{Deserialize, Serialize};

use super::{
    deserialize_v4_pubkey_option, Error, Proof, ProofV3, ProofV4, Proofs, SpendInfo, Witness,
};
use crate::mint_url::MintUrl;
use crate::nut02::{KeySetVersion, ShortKeysetId};
use crate::nuts::nut10::SpendingConditions;
use crate::nuts::nut12::ProofDleq;
use crate::nuts::{CurrencyUnit, DhkePoint, Id, Kind, PublicKey};
use crate::secret::Secret;
use crate::{ensure_cdk, Amount, KeySetInfo};

fn token_value<'a>(
    proofs: impl Iterator<Item = (&'a crate::secret::Secret, Amount)>,
) -> Result<Amount, Error> {
    let mut seen = HashSet::new();
    let mut total = Some(Amount::ZERO);
    for (secret, amount) in proofs {
        // NUT-00 receive-time verification counts each secret at most once,
        // even across keyset versions with different hash-to-curve functions.
        if !seen.insert(secret) {
            return Err(Error::DuplicateProofs);
        }
        total = total.and_then(|sum| sum.checked_add(amount));
    }
    total.ok_or(crate::amount::Error::AmountOverflow.into())
}

/// Token Enum
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Token {
    /// Token V3
    TokenV3(TokenV3),
    /// Token V4
    TokenV4(TokenV4),
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TokenV3(token) => fmt::Display::fmt(token, f),
            Self::TokenV4(token) => fmt::Display::fmt(token, f),
        }
    }
}

impl Token {
    /// Create new [`Token`]
    pub fn new(
        mint_url: MintUrl,
        proofs: Proofs,
        memo: Option<String>,
        unit: CurrencyUnit,
    ) -> Self {
        let mut proofs = proofs;
        let aggregate = proofs
            .iter()
            .find_map(|p| p.c_pq.as_ref().filter(|p| !p.is_standalone()));
        let pq = aggregate.map(|p| serde_bytes::ByteBuf::from(p.bytes().to_vec()));
        let groups = if pq.is_some() {
            // Preserve aggregate order even for interleaved keysets.
            proofs.sort_by_key(|p| p.c_pq.as_ref().and_then(super::pq::TransferProof::position));
            proofs
                .chunk_by(|a, b| a.keyset_id == b.keyset_id)
                .map(|chunk| TokenV4Token::new(chunk[0].keyset_id, chunk.to_vec()))
                .collect()
        } else {
            let mut by_keyset = HashMap::<Id, Vec<Proof>>::new();
            for proof in proofs {
                by_keyset.entry(proof.keyset_id).or_default().push(proof);
            }
            by_keyset
                .into_iter()
                .map(|(id, proofs)| TokenV4Token::new(id, proofs))
                .collect()
        };
        Token::TokenV4(TokenV4 {
            mint_url,
            unit,
            memo,
            token: groups,
            pq,
        })
    }

    /// Construct a transferable token and validate the aggregate coverage.
    pub fn try_new(
        mint_url: MintUrl,
        proofs: Proofs,
        memo: Option<String>,
        unit: CurrencyUnit,
    ) -> Result<Self, Error> {
        let token = Self::new(mint_url, proofs, memo, unit);
        if let Self::TokenV4(v4) = &token {
            v4.validate_coverage()?;
        }
        Ok(token)
    }

    /// Proofs in [`Token`]
    pub fn proofs(&self, mint_keysets: &[KeySetInfo]) -> Result<Proofs, Error> {
        match self {
            Self::TokenV3(token) => token.proofs(mint_keysets),
            Self::TokenV4(token) => token.proofs(mint_keysets),
        }
    }

    /// Total value of [`Token`]
    pub fn value(&self) -> Result<Amount, Error> {
        match self {
            Self::TokenV3(token) => token.value(),
            Self::TokenV4(token) => token.value(),
        }
    }

    /// [`Token`] memo
    pub fn memo(&self) -> &Option<String> {
        match self {
            Self::TokenV3(token) => token.memo(),
            Self::TokenV4(token) => token.memo(),
        }
    }

    /// Unit
    pub fn unit(&self) -> Option<CurrencyUnit> {
        match self {
            Self::TokenV3(token) => token.unit().clone(),
            Self::TokenV4(token) => Some(token.unit().clone()),
        }
    }

    /// Mint url
    pub fn mint_url(&self) -> Result<MintUrl, Error> {
        match self {
            Self::TokenV3(token) => {
                let mint_urls = token.mint_urls();

                ensure_cdk!(mint_urls.len() == 1, Error::UnsupportedToken);

                mint_urls.first().ok_or(Error::UnsupportedToken).cloned()
            }
            Self::TokenV4(token) => Ok(token.mint_url.clone()),
        }
    }

    /// To v3 string
    pub fn to_v3_string(&self) -> Result<String, Error> {
        let v3_token = match self {
            Self::TokenV3(token) => token.clone(),
            Self::TokenV4(token) => token.clone().try_into()?,
        };

        Ok(v3_token.to_string())
    }

    /// Serialize the token to raw binary
    pub fn to_raw_bytes(&self) -> Result<Vec<u8>, Error> {
        match self {
            Self::TokenV3(_) => Err(Error::UnsupportedToken),
            Self::TokenV4(token) => token.to_raw_bytes(),
        }
    }

    /// Return all proof secrets in this token without keyset-id mapping, across V3/V4
    /// This is intended for spending-condition inspection where only the secret matters.
    pub fn token_secrets(&self) -> Vec<&crate::secret::Secret> {
        match self {
            Token::TokenV3(t) => t
                .token
                .iter()
                .flat_map(|kt| kt.proofs.iter().map(|p| &p.secret))
                .collect(),
            Token::TokenV4(t) => t
                .token
                .iter()
                .flat_map(|kt| kt.proofs.iter().map(|p| &p.secret))
                .collect(),
        }
    }

    /// Extract unique spending conditions across all proofs
    pub fn spending_conditions(&self) -> Result<HashSet<SpendingConditions>, Error> {
        let mut set = HashSet::new();
        for secret in self.token_secrets().into_iter() {
            if let Ok(cond) = SpendingConditions::try_from(secret) {
                set.insert(cond);
            }
        }
        Ok(set)
    }

    /// Collect pubkeys for P2PK-locked ecash
    pub fn p2pk_pubkeys(&self) -> Result<HashSet<PublicKey>, Error> {
        let mut keys: HashSet<PublicKey> = HashSet::new();
        for secret in self.token_secrets().into_iter() {
            if let Ok(cond) = SpendingConditions::try_from(secret) {
                if cond.kind() == Kind::P2PK {
                    if let Some(ps) = cond.pubkeys() {
                        keys.extend(ps);
                    }
                }
            }
        }
        Ok(keys)
    }

    /// Collect refund pubkeys from P2PK conditions
    pub fn p2pk_refund_pubkeys(&self) -> Result<HashSet<PublicKey>, Error> {
        let mut keys: HashSet<PublicKey> = HashSet::new();
        for secret in self.token_secrets().into_iter() {
            if let Ok(cond) = SpendingConditions::try_from(secret) {
                if cond.kind() == Kind::P2PK {
                    if let Some(ps) = cond.refund_keys() {
                        keys.extend(ps);
                    }
                }
            }
        }
        Ok(keys)
    }

    /// Collect HTLC hashes
    pub fn htlc_hashes(&self) -> Result<HashSet<sha256::Hash>, Error> {
        let mut hashes: HashSet<sha256::Hash> = HashSet::new();
        for secret in self.token_secrets().into_iter() {
            if let Ok(SpendingConditions::HTLCConditions { data, .. }) =
                SpendingConditions::try_from(secret)
            {
                hashes.insert(data);
            }
        }
        Ok(hashes)
    }

    /// Collect unique locktimes from spending conditions
    pub fn locktimes(&self) -> Result<BTreeSet<u64>, Error> {
        let mut set: BTreeSet<u64> = BTreeSet::new();
        for secret in self.token_secrets().into_iter() {
            if let Ok(cond) = SpendingConditions::try_from(secret) {
                if let Some(lt) = cond.locktime() {
                    set.insert(lt);
                }
            }
        }
        Ok(set)
    }
}

impl FromStr for Token {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::decode(s, None)
    }
}

impl Token {
    /// Decode a token, checking its total proof count before decoding curve points.
    pub fn from_str_with_proof_limit(s: &str, max: usize) -> Result<Self, Error> {
        Self::decode(s, Some(max))
    }

    fn decode(s: &str, max: Option<usize>) -> Result<Self, Error> {
        let (is_v3, s) = match (s.strip_prefix("cashuA"), s.strip_prefix("cashuB")) {
            (Some(s), None) => (true, s),
            (None, Some(s)) => (false, s),
            _ => return Err(Error::UnsupportedToken),
        };

        let decode_config = general_purpose::GeneralPurposeConfig::new()
            .with_decode_padding_mode(bitcoin::base64::engine::DecodePaddingMode::Indifferent);
        let decoded = GeneralPurpose::new(&alphabet::URL_SAFE, decode_config).decode(s)?;

        if is_v3 {
            if let Some(max) = max {
                #[derive(Deserialize)]
                struct Envelope {
                    token: Vec<Group>,
                    #[serde(default, rename = "memo")]
                    _memo: Option<serde::de::IgnoredAny>,
                    #[serde(default, rename = "unit")]
                    _unit: Option<serde::de::IgnoredAny>,
                }
                #[derive(Deserialize)]
                struct Group {
                    #[serde(rename = "mint")]
                    _mint: serde::de::IgnoredAny,
                    proofs: Vec<serde::de::IgnoredAny>,
                }

                let envelope: Envelope = serde_json::from_slice(&decoded)?;
                Self::check_proof_count(envelope.token.iter().map(|g| g.proofs.len()).sum(), max)?;
            }
            let decoded_str = String::from_utf8(decoded)?;
            Ok(Self::TokenV3(serde_json::from_str(&decoded_str)?))
        } else {
            Self::decode_cbor(&decoded, max)
        }
    }

    fn check_proof_count(actual: usize, max: usize) -> Result<(), Error> {
        if actual > max {
            return Err(Error::TooManyProofs { actual, max });
        }
        Ok(())
    }

    fn decode_cbor(bytes: &[u8], max: Option<usize>) -> Result<Self, Error> {
        if let Some(max) = max {
            // Match the wire structs' field order for positional CBOR as well as maps.
            #[derive(Deserialize)]
            struct Envelope {
                #[serde(rename = "m")]
                _mint: serde::de::IgnoredAny,
                #[serde(rename = "u")]
                _unit: serde::de::IgnoredAny,
                #[serde(rename = "d", default)]
                _memo: Option<serde::de::IgnoredAny>,
                t: Vec<Group>,
            }
            #[derive(Deserialize)]
            struct Group {
                #[serde(rename = "i")]
                _id: serde::de::IgnoredAny,
                p: Vec<serde::de::IgnoredAny>,
            }

            let envelope: Envelope = ciborium::from_reader(bytes)?;
            Self::check_proof_count(envelope.t.iter().map(|g| g.p.len()).sum(), max)?;
        }
        Ok(Self::TokenV4(ciborium::from_reader(bytes)?))
    }

    /// Decode a raw binary token with a limit across all keyset groups.
    pub fn from_raw_with_proof_limit(bytes: &[u8], max: usize) -> Result<Self, Error> {
        Self::decode_cbor(
            bytes
                .strip_prefix(b"crawB")
                .ok_or(Error::UnsupportedToken)?,
            Some(max),
        )
    }

    /// Number of proofs across all mint or keyset groups.
    pub fn proof_count(&self) -> usize {
        match self {
            Self::TokenV3(t) => t.token.iter().map(|g| g.proofs.len()).sum(),
            Self::TokenV4(t) => t.token.iter().map(|g| g.proofs.len()).sum(),
        }
    }
}

impl TryFrom<&Vec<u8>> for Token {
    type Error = Error;

    fn try_from(bytes: &Vec<u8>) -> Result<Self, Self::Error> {
        ensure_cdk!(bytes.len() >= 5, Error::UnsupportedToken);
        let prefix = String::from_utf8(bytes[..5].to_vec())?;
        ensure_cdk!(prefix == "crawB", Error::UnsupportedToken);
        Self::decode_cbor(&bytes[5..], None)
    }
}

/// Token V3 Token
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenV3Token {
    /// Url of mint
    pub mint: MintUrl,
    /// [`Vec<ProofV3>`]
    pub proofs: Vec<ProofV3>,
}

impl TokenV3Token {
    /// Create new [`TokenV3Token`]
    pub fn new(mint_url: MintUrl, proofs: Proofs) -> Self {
        Self {
            mint: mint_url,
            proofs: proofs.into_iter().map(ProofV3::from).collect(),
        }
    }
}

/// Token
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenV3 {
    /// Proofs in [`Token`] by mint
    pub token: Vec<TokenV3Token>,
    /// Memo for token
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memo: Option<String>,
    /// Token Unit
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<CurrencyUnit>,
}

impl TokenV3 {
    /// Create new [`Token`]
    pub fn new(
        mint_url: MintUrl,
        proofs: Proofs,
        memo: Option<String>,
        unit: Option<CurrencyUnit>,
    ) -> Result<Self, Error> {
        ensure_cdk!(!proofs.is_empty(), Error::ProofsRequired);

        Ok(Self {
            token: vec![TokenV3Token::new(mint_url, proofs)],
            memo,
            unit,
        })
    }

    /// Proofs
    pub fn proofs(&self, mint_keysets: &[KeySetInfo]) -> Result<Proofs, Error> {
        let mut proofs: Proofs = vec![];
        for t in self.token.iter() {
            for p in t.proofs.iter() {
                let long_id = Id::from_short_keyset_id(&p.keyset_id, mint_keysets)?;
                proofs.push(p.into_proof(&long_id));
            }
        }
        Ok(proofs)
    }

    /// Value - errors if duplicate proofs are found
    #[inline]
    pub fn value(&self) -> Result<Amount, Error> {
        token_value(
            self.token
                .iter()
                .flat_map(|group| group.proofs.iter().map(|p| (&p.secret, p.amount))),
        )
    }

    /// Memo
    #[inline]
    pub fn memo(&self) -> &Option<String> {
        &self.memo
    }

    /// Unit
    #[inline]
    pub fn unit(&self) -> &Option<CurrencyUnit> {
        &self.unit
    }

    /// Mint Url
    pub fn mint_urls(&self) -> Vec<MintUrl> {
        let mut mint_urls = Vec::new();

        for token in self.token.iter() {
            mint_urls.push(token.mint.clone());
        }

        mint_urls
    }

    /// Checks if a token has multiple mints
    ///
    /// These tokens are not supported by this crate
    pub fn is_multi_mint(&self) -> bool {
        self.token.len() > 1
    }
}

impl FromStr for TokenV3 {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.strip_prefix("cashuA").ok_or(Error::UnsupportedToken)?;

        let decode_config = general_purpose::GeneralPurposeConfig::new()
            .with_decode_padding_mode(bitcoin::base64::engine::DecodePaddingMode::Indifferent);
        let decoded = GeneralPurpose::new(&alphabet::URL_SAFE, decode_config).decode(s)?;
        let decoded_str = String::from_utf8(decoded)?;
        let token: TokenV3 = serde_json::from_str(&decoded_str)?;
        Ok(token)
    }
}

impl fmt::Display for TokenV3 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let json_string = serde_json::to_string(self).map_err(|_| fmt::Error)?;
        let encoded = general_purpose::URL_SAFE.encode(json_string);
        write!(f, "cashuA{encoded}")
    }
}

impl TryFrom<TokenV4> for TokenV3 {
    type Error = Error;
    fn try_from(token: TokenV4) -> Result<Self, Error> {
        if token
            .token
            .iter()
            .any(|group| group.keyset_id.get_version() == KeySetVersion::Version03)
        {
            return Err(Error::UnsupportedToken);
        }
        let proofs: Vec<ProofV3> = token
            .token
            .into_iter()
            .flat_map(|token| {
                let v3 = token.keyset_id.get_version().uses_nutroot();
                token.proofs.into_iter().map(move |p| ProofV3 {
                    amount: p.amount,
                    keyset_id: token.keyset_id.clone(),
                    secret: p.secret,
                    c: p.c,
                    // v3 proofs in tokens never carry a witness (NUT-00).
                    witness: match v3 {
                        true => None,
                        false => p.witness,
                    },
                    dleq: p.dleq,
                    spend_info: p.spend_info,
                })
            })
            .collect();

        let token_v3_token = TokenV3Token {
            mint: token.mint_url,
            proofs,
        };
        Ok(TokenV3 {
            token: vec![token_v3_token],
            memo: token.memo,
            unit: Some(token.unit),
        })
    }
}

/// Token V4
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "EncodedTokenV4")]
pub struct TokenV4 {
    /// Aggregate covering every V4 entry which omits a standalone proof.
    #[serde(rename = "pq", default, skip_serializing_if = "Option::is_none")]
    pub pq: Option<serde_bytes::ByteBuf>,
    /// Mint Url
    #[serde(rename = "m")]
    pub mint_url: MintUrl,
    /// Token Unit
    #[serde(rename = "u")]
    pub unit: CurrencyUnit,
    /// Memo for token
    #[serde(rename = "d", skip_serializing_if = "Option::is_none")]
    pub memo: Option<String>,
    /// Proofs grouped by keyset_id
    #[serde(rename = "t")]
    pub token: Vec<TokenV4Token>,
}

#[derive(Deserialize)]
struct EncodedTokenV4 {
    #[serde(rename = "m")]
    mint_url: MintUrl,
    #[serde(rename = "u")]
    unit: CurrencyUnit,
    #[serde(rename = "d")]
    memo: Option<String>,
    #[serde(rename = "t")]
    token: Vec<TokenV4Token>,
    #[serde(default, deserialize_with = "super::pq::present")]
    pq: Option<serde_bytes::ByteBuf>,
}
impl TryFrom<EncodedTokenV4> for TokenV4 {
    type Error = Error;
    fn try_from(raw: EncodedTokenV4) -> Result<Self, Error> {
        let token = Self {
            mint_url: raw.mint_url,
            unit: raw.unit,
            memo: raw.memo,
            token: raw.token,
            pq: raw.pq,
        };
        token.validate_coverage()?;
        Ok(token)
    }
}

impl TokenV4 {
    fn validate_coverage(&self) -> Result<(), Error> {
        let mut covered = 0;
        for group in &self.token {
            let hybrid = group.keyset_id.get_version() == KeySetVersion::Version03;
            for proof in &group.proofs {
                match (hybrid, &proof.c_pq) {
                    (false, Some(_)) => return Err(Error::UnsupportedToken),
                    (false, None) => (),
                    (true, Some(p)) if p.is_standalone() => (),
                    (true, p) => {
                        if let Some(p) = p {
                            if p.position() != Some(covered)
                                || self.pq.as_deref().map(|v| v.as_slice()) != Some(p.bytes())
                            {
                                return Err(Error::UnsupportedToken);
                            }
                        }
                        covered += 1;
                    }
                }
            }
        }
        if match &self.pq {
            None => covered == 0,
            Some(p) => (1..=16).contains(&covered) && p.len() == 2696 + 6413 * covered,
        } {
            Ok(())
        } else {
            Err(Error::UnsupportedToken)
        }
    }

    /// Proofs from token
    pub fn proofs(&self, mint_keysets: &[KeySetInfo]) -> Result<Proofs, Error> {
        self.validate_coverage()?;
        let mut proofs: Proofs = vec![];
        for t in self.token.iter() {
            let long_id = Id::from_short_keyset_id(&t.keyset_id, mint_keysets)?;
            proofs.extend(t.proofs.iter().map(|p| p.into_proof(&long_id)));
        }
        if let Some(pq) = &self.pq {
            let indices = proofs
                .iter()
                .enumerate()
                .filter(|(_, p)| {
                    p.keyset_id.get_version() == KeySetVersion::Version03
                        && p.c_pq.as_ref().is_none_or(|a| !a.is_standalone())
                })
                .map(|(i, _)| i)
                .collect::<Vec<_>>();
            for &i in &indices {
                proofs[i].c_pq = None;
            }
            super::pq::attach(
                &mut proofs,
                Some(vec![super::pq::PqBatchProof {
                    indices,
                    proof: pq.to_vec(),
                }]),
            )
            .map_err(|_| Error::UnsupportedToken)?;
        }
        Ok(proofs)
    }

    /// Value - errors if duplicate proofs are found
    #[inline]
    pub fn value(&self) -> Result<Amount, Error> {
        token_value(
            self.token
                .iter()
                .flat_map(|group| group.proofs.iter().map(|p| (&p.secret, p.amount))),
        )
    }

    /// Memo
    #[inline]
    pub fn memo(&self) -> &Option<String> {
        &self.memo
    }

    /// Unit
    #[inline]
    pub fn unit(&self) -> &CurrencyUnit {
        &self.unit
    }

    /// Serialize the token to raw binary
    pub fn to_raw_bytes(&self) -> Result<Vec<u8>, Error> {
        self.validate_coverage()?;
        let mut prefix = b"crawB".to_vec();
        let mut data = Vec::new();
        ciborium::into_writer(self, &mut data).map_err(Error::CiboriumSerError)?;
        prefix.extend(data);
        Ok(prefix)
    }
}

impl fmt::Display for TokenV4 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use serde::ser::Error;
        self.validate_coverage().map_err(|_| fmt::Error)?;
        let mut data = Vec::new();
        ciborium::into_writer(self, &mut data).map_err(|e| fmt::Error::custom(e.to_string()))?;
        let encoded = general_purpose::URL_SAFE.encode(data);
        write!(f, "cashuB{encoded}")
    }
}

impl FromStr for TokenV4 {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.strip_prefix("cashuB").ok_or(Error::UnsupportedToken)?;

        let decode_config = general_purpose::GeneralPurposeConfig::new()
            .with_decode_padding_mode(bitcoin::base64::engine::DecodePaddingMode::Indifferent);
        let decoded = GeneralPurpose::new(&alphabet::URL_SAFE, decode_config).decode(s)?;
        let token: TokenV4 = ciborium::from_reader(&decoded[..])?;
        Ok(token)
    }
}

impl TryFrom<&Vec<u8>> for TokenV4 {
    type Error = Error;

    fn try_from(bytes: &Vec<u8>) -> Result<Self, Self::Error> {
        ensure_cdk!(bytes.len() >= 5, Error::UnsupportedToken);

        let prefix = String::from_utf8(bytes[..5].to_vec())?;
        ensure_cdk!(prefix.as_str() == "crawB", Error::UnsupportedToken);

        Ok(ciborium::from_reader(&bytes[5..])?)
    }
}

impl TryFrom<TokenV3> for TokenV4 {
    type Error = Error;
    fn try_from(token: TokenV3) -> Result<Self, Self::Error> {
        let mint_urls = token.mint_urls();
        let proofs: Vec<ProofV3> = token.token.into_iter().flat_map(|t| t.proofs).collect();

        ensure_cdk!(mint_urls.len() == 1, Error::UnsupportedToken);

        let mint_url = mint_urls.first().ok_or(Error::UnsupportedToken)?;

        let proofs = proofs
            .into_iter()
            .fold(
                HashMap::<ShortKeysetId, Vec<ProofV4>>::new(),
                |mut acc, val| {
                    let mut proof = ProofV4::from(val.clone());
                    if val.keyset_id.get_version().uses_nutroot() {
                        // v3 proofs in tokens never carry a witness (NUT-00).
                        proof.witness = None;
                    }
                    acc.entry(val.keyset_id.clone()).or_default().push(proof);
                    acc
                },
            )
            .into_iter()
            .map(|(id, proofs)| TokenV4Token {
                keyset_id: id,
                proofs,
            })
            .collect();

        Ok(TokenV4 {
            pq: None,
            mint_url: mint_url.clone(),
            token: proofs,
            memo: token.memo,
            unit: token.unit.ok_or(Error::UnsupportedUnit)?,
        })
    }
}

/// Token V4 Token
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TokenV4Token {
    /// `Keyset id`
    #[serde(
        rename = "i",
        serialize_with = "serialize_v4_keyset_id",
        deserialize_with = "deserialize_v4_keyset_id"
    )]
    pub keyset_id: ShortKeysetId,
    /// Proofs
    #[serde(rename = "p")]
    pub proofs: Vec<ProofV4>,
}

impl<'de> Deserialize<'de> for TokenV4Token {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        /// A V4 proof with `c` still encoded. The proof does not carry its
        /// keyset id, so `c` is decoded once the token's keyset version, and
        /// with it the curve, is known.
        #[derive(Deserialize)]
        struct EncodedProofV4 {
            #[serde(rename = "cpq", default, deserialize_with = "super::pq::present")]
            c_pq: Option<super::pq::TransferProof>,
            #[serde(rename = "a")]
            amount: Amount,
            #[serde(rename = "s")]
            secret: Secret,
            c: Vec<u8>,
            #[serde(rename = "w", alias = "witness", default)]
            witness: Option<ciborium::Value>,
            #[serde(rename = "d", default)]
            dleq: Option<ProofDleq>,
            #[serde(
                rename = "pe",
                default,
                deserialize_with = "deserialize_v4_pubkey_option"
            )]
            p2pk_e: Option<PublicKey>,
            #[serde(rename = "si", default)]
            spend_info: Option<ciborium::Value>,
        }

        #[derive(Deserialize)]
        struct EncodedTokenV4Token {
            #[serde(rename = "i", deserialize_with = "deserialize_v4_keyset_id")]
            keyset_id: ShortKeysetId,
            #[serde(rename = "p")]
            proofs: Vec<EncodedProofV4>,
        }

        let encoded = EncodedTokenV4Token::deserialize(deserializer)?;
        let version = encoded.keyset_id.get_version();
        let proofs = encoded
            .proofs
            .into_iter()
            .map(|proof| {
                if version != KeySetVersion::Version03 && proof.c_pq.is_some()
                    || version == KeySetVersion::Version03 && proof.dleq.is_some()
                {
                    return Err(serde::de::Error::custom("unexpected proof authentication"));
                }
                let c = DhkePoint::from_slice_for_version(&proof.c, version).map_err(|err| {
                    serde::de::Error::custom(format!(
                        "invalid proof signature for keyset version {version}: {err}"
                    ))
                })?;
                // v3 proofs in tokens never carry a witness (NUT-00); ignore
                // any `w` field without parsing it as a legacy witness.
                let witness = match version {
                    KeySetVersion::Version02 | KeySetVersion::Version03 => None,
                    KeySetVersion::Version00 | KeySetVersion::Version01 => proof
                        .witness
                        .filter(|value| !value.is_null())
                        .map(|value| value.deserialized::<Witness>())
                        .transpose()
                        .map_err(serde::de::Error::custom)?,
                };
                // `si` carries nutroot spend info on v3 proofs (NUT-00); pre-v3
                // V4 receivers must ignore unknown proof fields.
                let spend_info = match version {
                    KeySetVersion::Version02 | KeySetVersion::Version03 => proof
                        .spend_info
                        .filter(|value| !value.is_null())
                        .map(SpendInfo::from_v4_cbor_value)
                        .transpose()
                        .map_err(serde::de::Error::custom)?,
                    KeySetVersion::Version00 | KeySetVersion::Version01 => None,
                };
                Ok(ProofV4 {
                    c_pq: proof.c_pq,
                    amount: proof.amount,
                    secret: proof.secret,
                    c,
                    witness,
                    dleq: proof.dleq,
                    p2pk_e: proof.p2pk_e,
                    spend_info,
                })
            })
            .collect::<Result<Vec<_>, D::Error>>()?;
        Ok(Self {
            keyset_id: encoded.keyset_id,
            proofs,
        })
    }
}

fn serialize_v4_keyset_id<S>(keyset_id: &ShortKeysetId, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_bytes(&keyset_id.to_bytes())
}

fn deserialize_v4_keyset_id<'de, D>(deserializer: D) -> Result<ShortKeysetId, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let bytes = Vec::<u8>::deserialize(deserializer)?;
    ShortKeysetId::from_bytes(&bytes).map_err(serde::de::Error::custom)
}

impl TokenV4Token {
    /// Create new [`TokenV4Token`]
    pub fn new(keyset_id: Id, proofs: Proofs) -> Self {
        // Create a short keyset id from id
        let short_id = ShortKeysetId::from(keyset_id);
        let v3 = keyset_id.get_version().uses_nutroot();
        Self {
            keyset_id: short_id,
            proofs: proofs
                .into_iter()
                .map(|proof| {
                    let mut proof = ProofV4::from(proof);
                    if v3 {
                        // v3 proofs in tokens never carry a witness (NUT-00).
                        proof.witness = None;
                    }
                    proof
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use bip39::rand::{self, RngCore};
    use bitcoin::hashes::sha256::Hash as Sha256Hash;
    use bitcoin::hashes::Hash;

    use super::*;
    use crate::dhke::hash_to_curve;
    use crate::mint_url::MintUrl;
    use crate::nuts::nut01::{BlsG1PublicKey, DhkePoint};
    use crate::nuts::nut10::{Conditions, SpendingConditions};
    use crate::nuts::nut11::SigFlag;
    use crate::secret::Secret;
    use crate::util::hex;

    #[test]
    fn token_proof_limits_cover_all_groups_before_point_decoding() {
        // Placeholders are intentionally not decodable as proofs.
        let v3 = serde_json::json!({"token": [
            {"mint": "https://mint.test", "proofs": [null]},
            {"mint": "https://mint.test", "proofs": [null]}
        ]});
        let encoded = format!("cashuA{}", general_purpose::URL_SAFE.encode(v3.to_string()));
        assert!(matches!(
            Token::from_str_with_proof_limit(&encoded, 1),
            Err(Error::TooManyProofs { actual: 2, max: 1 })
        ));
        let v4 = serde_json::json!({"m": "https://mint.test", "u": "sat", "t": [
            {"i": [], "p": [null]}, {"i": [], "p": [null]}
        ]});
        let mut raw = b"crawB".to_vec();
        ciborium::into_writer(&v4, &mut raw).unwrap();
        let encoded = format!("cashuB{}", general_purpose::URL_SAFE.encode(&raw[5..]));
        for result in [
            Token::from_raw_with_proof_limit(&raw, 1),
            Token::from_str_with_proof_limit(&encoded, 1),
        ] {
            assert!(matches!(
                result,
                Err(Error::TooManyProofs { actual: 2, max: 1 })
            ));
        }
    }

    #[test]
    fn test_token_padding() {
        let token_str_with_padding = "cashuAeyJ0b2tlbiI6W3sibWludCI6Imh0dHBzOi8vODMzMy5zcGFjZTozMzM4IiwicHJvb2ZzIjpbeyJhbW91bnQiOjIsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6IjQwNzkxNWJjMjEyYmU2MWE3N2UzZTZkMmFlYjRjNzI3OTgwYmRhNTFjZDA2YTZhZmMyOWUyODYxNzY4YTc4MzciLCJDIjoiMDJiYzkwOTc5OTdkODFhZmIyY2M3MzQ2YjVlNDM0NWE5MzQ2YmQyYTUwNmViNzk1ODU5OGE3MmYwY2Y4NTE2M2VhIn0seyJhbW91bnQiOjgsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6ImZlMTUxMDkzMTRlNjFkNzc1NmIwZjhlZTBmMjNhNjI0YWNhYTNmNGUwNDJmNjE0MzNjNzI4YzcwNTdiOTMxYmUiLCJDIjoiMDI5ZThlNTA1MGI4OTBhN2Q2YzA5NjhkYjE2YmMxZDVkNWZhMDQwZWExZGUyODRmNmVjNjlkNjEyOTlmNjcxMDU5In1dfV0sInVuaXQiOiJzYXQiLCJtZW1vIjoiVGhhbmsgeW91IHZlcnkgbXVjaC4ifQ==";

        let token = TokenV3::from_str(token_str_with_padding).unwrap();

        let token_str_without_padding = "cashuAeyJ0b2tlbiI6W3sibWludCI6Imh0dHBzOi8vODMzMy5zcGFjZTozMzM4IiwicHJvb2ZzIjpbeyJhbW91bnQiOjIsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6IjQwNzkxNWJjMjEyYmU2MWE3N2UzZTZkMmFlYjRjNzI3OTgwYmRhNTFjZDA2YTZhZmMyOWUyODYxNzY4YTc4MzciLCJDIjoiMDJiYzkwOTc5OTdkODFhZmIyY2M3MzQ2YjVlNDM0NWE5MzQ2YmQyYTUwNmViNzk1ODU5OGE3MmYwY2Y4NTE2M2VhIn0seyJhbW91bnQiOjgsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6ImZlMTUxMDkzMTRlNjFkNzc1NmIwZjhlZTBmMjNhNjI0YWNhYTNmNGUwNDJmNjE0MzNjNzI4YzcwNTdiOTMxYmUiLCJDIjoiMDI5ZThlNTA1MGI4OTBhN2Q2YzA5NjhkYjE2YmMxZDVkNWZhMDQwZWExZGUyODRmNmVjNjlkNjEyOTlmNjcxMDU5In1dfV0sInVuaXQiOiJzYXQiLCJtZW1vIjoiVGhhbmsgeW91IHZlcnkgbXVjaC4ifQ";

        let token_without = TokenV3::from_str(token_str_without_padding).unwrap();

        assert_eq!(token, token_without);
        assert_eq!(
            Token::from_str_with_proof_limit(token_str_with_padding, 2).unwrap(),
            Token::TokenV3(token)
        );
    }

    #[test]
    fn test_token_v4_str_round_trip() {
        let token_str = "cashuBpGF0gaJhaUgArSaMTR9YJmFwgaNhYQFhc3hAOWE2ZGJiODQ3YmQyMzJiYTc2ZGIwZGYxOTcyMTZiMjlkM2I4Y2MxNDU1M2NkMjc4MjdmYzFjYzk0MmZlZGI0ZWFjWCEDhhhUP_trhpXfStS6vN6So0qWvc2X3O4NfM-Y1HISZ5JhZGlUaGFuayB5b3VhbXVodHRwOi8vbG9jYWxob3N0OjMzMzhhdWNzYXQ=";
        let token = TokenV4::from_str(token_str).unwrap();

        assert_eq!(
            token.mint_url,
            MintUrl::from_str("http://localhost:3338").unwrap()
        );
        assert_eq!(
            token.token[0].keyset_id,
            ShortKeysetId::from_str("00ad268c4d1f5826").unwrap()
        );

        let encoded = &token.to_string();

        let token_data = TokenV4::from_str(encoded).unwrap();

        assert_eq!(token_data, token);
    }

    #[test]
    fn test_token_accessors_preserve_v3_and_v4_metadata() {
        let token_v3_str = "cashuAeyJ0b2tlbiI6W3sibWludCI6Imh0dHBzOi8vODMzMy5zcGFjZTozMzM4IiwicHJvb2ZzIjpbeyJhbW91bnQiOjIsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6IjQwNzkxNWJjMjEyYmU2MWE3N2UzZTZkMmFlYjRjNzI3OTgwYmRhNTFjZDA2YTZhZmMyOWUyODYxNzY4YTc4MzciLCJDIjoiMDJiYzkwOTc5OTdkODFhZmIyY2M3MzQ2YjVlNDM0NWE5MzQ2YmQyYTUwNmViNzk1ODU5OGE3MmYwY2Y4NTE2M2VhIn0seyJhbW91bnQiOjgsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6ImZlMTUxMDkzMTRlNjFkNzc1NmIwZjhlZTBmMjNhNjI0YWNhYTNmNGUwNDJmNjE0MzNjNzI4YzcwNTdiOTMxYmUiLCJDIjoiMDI5ZThlNTA1MGI4OTBhN2Q2YzA5NjhkYjE2YmMxZDVkNWZhMDQwZWExZGUyODRmNmVjNjlkNjEyOTlmNjcxMDU5In1dfV0sInVuaXQiOiJzYXQiLCJtZW1vIjoiVGhhbmsgeW91LiJ9";
        let token_v4_str = "cashuBpGF0gaJhaUgArSaMTR9YJmFwgaNhYQFhc3hAOWE2ZGJiODQ3YmQyMzJiYTc2ZGIwZGYxOTcyMTZiMjlkM2I4Y2MxNDU1M2NkMjc4MjdmYzFjYzk0MmZlZGI0ZWFjWCEDhhhUP_trhpXfStS6vN6So0qWvc2X3O4NfM-Y1HISZ5JhZGlUaGFuayB5b3VhbXVodHRwOi8vbG9jYWxob3N0OjMzMzhhdWNzYXQ=";

        let token_v3 = TokenV3::from_str(token_v3_str).unwrap();
        assert_eq!(token_v3.memo(), &Some("Thank you.".to_string()));
        assert_eq!(token_v3.unit(), &Some(CurrencyUnit::Sat));
        assert!(!token_v3.is_multi_mint());

        let mut multi_mint_v3 = token_v3.clone();
        multi_mint_v3.token.push(token_v3.token[0].clone());
        assert!(multi_mint_v3.is_multi_mint());

        let token = Token::TokenV3(token_v3);
        assert_eq!(token.memo(), &Some("Thank you.".to_string()));
        assert_eq!(token.unit(), Some(CurrencyUnit::Sat));
        assert_eq!(
            TokenV3::from_str(&token.to_v3_string().unwrap()).unwrap(),
            TokenV3::from_str(token_v3_str).unwrap()
        );

        let token_v3 = TokenV3 {
            token: vec![],
            memo: None,
            unit: Some(CurrencyUnit::Eur),
        };
        assert_eq!(token_v3.unit(), &Some(CurrencyUnit::Eur));
        assert_eq!(Token::TokenV3(token_v3).unit(), Some(CurrencyUnit::Eur));

        let token_v4 = TokenV4::from_str(token_v4_str).unwrap();
        assert_eq!(token_v4.memo(), &Some("Thank you".to_string()));
        assert_eq!(token_v4.unit(), &CurrencyUnit::Sat);

        let token = Token::TokenV4(token_v4);
        assert_eq!(token.memo(), &Some("Thank you".to_string()));
        assert_eq!(token.unit(), Some(CurrencyUnit::Sat));
        assert!(token.to_v3_string().unwrap().starts_with("cashuA"));

        let token_v4 = TokenV4 {
            pq: None,
            mint_url: MintUrl::from_str("https://example.com").unwrap(),
            unit: CurrencyUnit::Usd,
            memo: None,
            token: vec![],
        };
        assert_eq!(token_v4.unit(), &CurrencyUnit::Usd);
        assert_eq!(Token::TokenV4(token_v4).unit(), Some(CurrencyUnit::Usd));
    }

    #[test]
    fn test_generic_token_parser_accepts_v3_prefix() {
        let token_v3_str = "cashuAeyJ0b2tlbiI6W3sibWludCI6Imh0dHBzOi8vODMzMy5zcGFjZTozMzM4IiwicHJvb2ZzIjpbeyJhbW91bnQiOjIsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6IjQwNzkxNWJjMjEyYmU2MWE3N2UzZTZkMmFlYjRjNzI3OTgwYmRhNTFjZDA2YTZhZmMyOWUyODYxNzY4YTc4MzciLCJDIjoiMDJiYzkwOTc5OTdkODFhZmIyY2M3MzQ2YjVlNDM0NWE5MzQ2YmQyYTUwNmViNzk1ODU5OGE3MmYwY2Y4NTE2M2VhIn0seyJhbW91bnQiOjgsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6ImZlMTUxMDkzMTRlNjFkNzc1NmIwZjhlZTBmMjNhNjI0YWNhYTNmNGUwNDJmNjE0MzNjNzI4YzcwNTdiOTMxYmUiLCJDIjoiMDI5ZThlNTA1MGI4OTBhN2Q2YzA5NjhkYjE2YmMxZDVkNWZhMDQwZWExZGUyODRmNmVjNjlkNjEyOTlmNjcxMDU5In1dfV0sInVuaXQiOiJzYXQiLCJtZW1vIjoiVGhhbmsgeW91LiJ9";

        assert!(matches!(
            Token::from_str(token_v3_str).unwrap(),
            Token::TokenV3(_)
        ));
    }

    #[test]
    fn test_token_proofs_extract_v3_and_v4_proofs() {
        let token_v3_str = "cashuAeyJ0b2tlbiI6W3sibWludCI6Imh0dHBzOi8vODMzMy5zcGFjZTozMzM4IiwicHJvb2ZzIjpbeyJhbW91bnQiOjIsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6IjQwNzkxNWJjMjEyYmU2MWE3N2UzZTZkMmFlYjRjNzI3OTgwYmRhNTFjZDA2YTZhZmMyOWUyODYxNzY4YTc4MzciLCJDIjoiMDJiYzkwOTc5OTdkODFhZmIyY2M3MzQ2YjVlNDM0NWE5MzQ2YmQyYTUwNmViNzk1ODU5OGE3MmYwY2Y4NTE2M2VhIn0seyJhbW91bnQiOjgsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6ImZlMTUxMDkzMTRlNjFkNzc1NmIwZjhlZTBmMjNhNjI0YWNhYTNmNGUwNDJmNjE0MzNjNzI4YzcwNTdiOTMxYmUiLCJDIjoiMDI5ZThlNTA1MGI4OTBhN2Q2YzA5NjhkYjE2YmMxZDVkNWZhMDQwZWExZGUyODRmNmVjNjlkNjEyOTlmNjcxMDU5In1dfV0sInVuaXQiOiJzYXQiLCJtZW1vIjoiVGhhbmsgeW91LiJ9";
        let token_v4_str = "cashuBpGF0gaJhaUgArSaMTR9YJmFwgaNhYQFhc3hAOWE2ZGJiODQ3YmQyMzJiYTc2ZGIwZGYxOTcyMTZiMjlkM2I4Y2MxNDU1M2NkMjc4MjdmYzFjYzk0MmZlZGI0ZWFjWCEDhhhUP_trhpXfStS6vN6So0qWvc2X3O4NfM-Y1HISZ5JhZGlUaGFuayB5b3VhbXVodHRwOi8vbG9jYWxob3N0OjMzMzhhdWNzYXQ=";

        let proofs = TokenV3::from_str(token_v3_str)
            .unwrap()
            .proofs(&[])
            .unwrap();
        assert_eq!(proofs.len(), 2);
        assert_eq!(
            Amount::try_sum(proofs.iter().map(|proof| proof.amount)).unwrap(),
            10.into()
        );

        let proofs = TokenV4::from_str(token_v4_str)
            .unwrap()
            .proofs(&[])
            .unwrap();
        assert_eq!(proofs.len(), 1);
        assert_eq!(proofs[0].amount, Amount::ONE);
    }

    #[test]
    fn test_token_v4_multi_keyset() {
        let token_str_multi_keysets = "cashuBo2F0gqJhaUgA_9SLj17PgGFwgaNhYQFhc3hAYWNjMTI0MzVlN2I4NDg0YzNjZjE4NTAxNDkyMThhZjkwZjcxNmE1MmJmNGE1ZWQzNDdlNDhlY2MxM2Y3NzM4OGFjWCECRFODGd5IXVW-07KaZCvuWHk3WrnnpiDhHki6SCQh88-iYWlIAK0mjE0fWCZhcIKjYWECYXN4QDEzMjNkM2Q0NzA3YTU4YWQyZTIzYWRhNGU5ZjFmNDlmNWE1YjRhYzdiNzA4ZWIwZDYxZjczOGY0ODMwN2U4ZWVhY1ghAjRWqhENhLSsdHrr2Cw7AFrKUL9Ffr1XN6RBT6w659lNo2FhAWFzeEA1NmJjYmNiYjdjYzY0MDZiM2ZhNWQ1N2QyMTc0ZjRlZmY4YjQ0MDJiMTc2OTI2ZDNhNTdkM2MzZGNiYjU5ZDU3YWNYIQJzEpxXGeWZN5qXSmJjY8MzxWyvwObQGr5G1YCCgHicY2FtdWh0dHA6Ly9sb2NhbGhvc3Q6MzMzOGF1Y3NhdA==";

        let token = Token::from_str_with_proof_limit(token_str_multi_keysets, 3).unwrap();
        let amount = token.value().expect("valid amount");

        assert_eq!(amount, Amount::from(4));

        let unit = token.unit().unwrap();
        assert_eq!(CurrencyUnit::Sat, unit);

        match token {
            Token::TokenV4(token) => {
                let tokens: Vec<ShortKeysetId> =
                    token.token.iter().map(|t| t.keyset_id.clone()).collect();

                assert_eq!(tokens.len(), 2);

                assert!(tokens.contains(&ShortKeysetId::from_str("00ffd48b8f5ecf80").unwrap()));
                assert!(tokens.contains(&ShortKeysetId::from_str("00ad268c4d1f5826").unwrap()));

                let mint_url = token.mint_url;

                assert_eq!("http://localhost:3338", &mint_url.to_string());
            }
            _ => {
                panic!("Token should be a v4 token")
            }
        }
    }

    #[test]
    fn test_tokenv4_from_tokenv3() {
        let token_v3_str = "cashuAeyJ0b2tlbiI6W3sibWludCI6Imh0dHBzOi8vODMzMy5zcGFjZTozMzM4IiwicHJvb2ZzIjpbeyJhbW91bnQiOjIsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6IjQwNzkxNWJjMjEyYmU2MWE3N2UzZTZkMmFlYjRjNzI3OTgwYmRhNTFjZDA2YTZhZmMyOWUyODYxNzY4YTc4MzciLCJDIjoiMDJiYzkwOTc5OTdkODFhZmIyY2M3MzQ2YjVlNDM0NWE5MzQ2YmQyYTUwNmViNzk1ODU5OGE3MmYwY2Y4NTE2M2VhIn0seyJhbW91bnQiOjgsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6ImZlMTUxMDkzMTRlNjFkNzc1NmIwZjhlZTBmMjNhNjI0YWNhYTNmNGUwNDJmNjE0MzNjNzI4YzcwNTdiOTMxYmUiLCJDIjoiMDI5ZThlNTA1MGI4OTBhN2Q2YzA5NjhkYjE2YmMxZDVkNWZhMDQwZWExZGUyODRmNmVjNjlkNjEyOTlmNjcxMDU5In1dfV0sInVuaXQiOiJzYXQiLCJtZW1vIjoiVGhhbmsgeW91LiJ9";
        let token_v3 =
            TokenV3::from_str(token_v3_str).expect("TokenV3 should be created from string");
        let token_v4 = TokenV4::try_from(token_v3).expect("TokenV3 should be converted to TokenV4");
        let token_v4_expected = "cashuBpGFtd2h0dHBzOi8vODMzMy5zcGFjZTozMzM4YXVjc2F0YWRqVGhhbmsgeW91LmF0gaJhaUgAmh8pMlPkHmFwgqNhYQJhc3hANDA3OTE1YmMyMTJiZTYxYTc3ZTNlNmQyYWViNGM3Mjc5ODBiZGE1MWNkMDZhNmFmYzI5ZTI4NjE3NjhhNzgzN2FjWCECvJCXmX2Br7LMc0a15DRak0a9KlBut5WFmKcvDPhRY-qjYWEIYXN4QGZlMTUxMDkzMTRlNjFkNzc1NmIwZjhlZTBmMjNhNjI0YWNhYTNmNGUwNDJmNjE0MzNjNzI4YzcwNTdiOTMxYmVhY1ghAp6OUFC4kKfWwJaNsWvB1dX6BA6h3ihPbsadYSmfZxBZ";
        assert_eq!(token_v4.to_string(), token_v4_expected);
    }

    #[test]
    fn test_token_v4_omits_empty_dleq() {
        let mint_url = MintUrl::from_str("https://example.com").unwrap();
        let keyset_id =
            Id::from_bytes(&[vec![KeySetVersion::Version02.to_byte()], vec![1; 32]].concat())
                .expect("valid keyset id");
        let proof = Proof {
            c_pq: None,
            amount: Amount::from(1),
            keyset_id,
            secret: Secret::generate(),
            c: BlsG1PublicKey::hash_to_curve(b"signature").into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        };

        let token = Token::new(
            mint_url,
            vec![proof].into_iter().collect(),
            None,
            CurrencyUnit::Sat,
        );
        let raw = token.to_raw_bytes().expect("token serializes");

        assert!(!raw.windows(3).any(|window| window == [0x61, 0x64, 0xf6]));
    }

    #[test]
    fn test_token_str_round_trip() {
        let token_str = "cashuAeyJ0b2tlbiI6W3sibWludCI6Imh0dHBzOi8vODMzMy5zcGFjZTozMzM4IiwicHJvb2ZzIjpbeyJhbW91bnQiOjIsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6IjQwNzkxNWJjMjEyYmU2MWE3N2UzZTZkMmFlYjRjNzI3OTgwYmRhNTFjZDA2YTZhZmMyOWUyODYxNzY4YTc4MzciLCJDIjoiMDJiYzkwOTc5OTdkODFhZmIyY2M3MzQ2YjVlNDM0NWE5MzQ2YmQyYTUwNmViNzk1ODU5OGE3MmYwY2Y4NTE2M2VhIn0seyJhbW91bnQiOjgsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6ImZlMTUxMDkzMTRlNjFkNzc1NmIwZjhlZTBmMjNhNjI0YWNhYTNmNGUwNDJmNjE0MzNjNzI4YzcwNTdiOTMxYmUiLCJDIjoiMDI5ZThlNTA1MGI4OTBhN2Q2YzA5NjhkYjE2YmMxZDVkNWZhMDQwZWExZGUyODRmNmVjNjlkNjEyOTlmNjcxMDU5In1dfV0sInVuaXQiOiJzYXQiLCJtZW1vIjoiVGhhbmsgeW91LiJ9";

        let token = TokenV3::from_str(token_str).unwrap();
        assert_eq!(
            token.token[0].mint,
            MintUrl::from_str("https://8333.space:3338").unwrap()
        );
        assert_eq!(
            token.token[0].proofs[0].clone().keyset_id,
            ShortKeysetId::from_str("009a1f293253e41e").unwrap()
        );
        assert_eq!(token.unit.clone().unwrap(), CurrencyUnit::Sat);

        let encoded = &token.to_string();

        let token_data = TokenV3::from_str(encoded).unwrap();

        assert_eq!(token_data, token);
    }

    #[test]
    fn incorrect_tokens() {
        let incorrect_prefix = "casshuAeyJ0b2tlbiI6W3sibWludCI6Imh0dHBzOi8vODMzMy5zcGFjZTozMzM4IiwicHJvb2ZzIjpbeyJhbW91bnQiOjIsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6IjQwNzkxNWJjMjEyYmU2MWE3N2UzZTZkMmFlYjRjNzI3OTgwYmRhNTFjZDA2YTZhZmMyOWUyODYxNzY4YTc4MzciLCJDIjoiMDJiYzkwOTc5OTdkODFhZmIyY2M3MzQ2YjVlNDM0NWE5MzQ2YmQyYTUwNmViNzk1ODU5OGE3MmYwY2Y4NTE2M2VhIn0seyJhbW91bnQiOjgsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6ImZlMTUxMDkzMTRlNjFkNzc1NmIwZjhlZTBmMjNhNjI0YWNhYTNmNGUwNDJmNjE0MzNjNzI4YzcwNTdiOTMxYmUiLCJDIjoiMDI5ZThlNTA1MGI4OTBhN2Q2YzA5NjhkYjE2YmMxZDVkNWZhMDQwZWExZGUyODRmNmVjNjlkNjEyOTlmNjcxMDU5In1dfV0sInVuaXQiOiJzYXQiLCJtZW1vIjoiVGhhbmsgeW91LiJ9";

        let incorrect_prefix_token = TokenV3::from_str(incorrect_prefix);

        assert!(incorrect_prefix_token.is_err());

        let no_prefix = "eyJ0b2tlbiI6W3sibWludCI6Imh0dHBzOi8vODMzMy5zcGFjZTozMzM4IiwicHJvb2ZzIjpbeyJhbW91bnQiOjIsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6IjQwNzkxNWJjMjEyYmU2MWE3N2UzZTZkMmFlYjRjNzI3OTgwYmRhNTFjZDA2YTZhZmMyOWUyODYxNzY4YTc4MzciLCJDIjoiMDJiYzkwOTc5OTdkODFhZmIyY2M3MzQ2YjVlNDM0NWE5MzQ2YmQyYTUwNmViNzk1ODU5OGE3MmYwY2Y4NTE2M2VhIn0seyJhbW91bnQiOjgsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6ImZlMTUxMDkzMTRlNjFkNzc1NmIwZjhlZTBmMjNhNjI0YWNhYTNmNGUwNDJmNjE0MzNjNzI4YzcwNTdiOTMxYmUiLCJDIjoiMDI5ZThlNTA1MGI4OTBhN2Q2YzA5NjhkYjE2YmMxZDVkNWZhMDQwZWExZGUyODRmNmVjNjlkNjEyOTlmNjcxMDU5In1dfV0sInVuaXQiOiJzYXQiLCJtZW1vIjoiVGhhbmsgeW91LiJ9";

        let no_prefix_token = TokenV3::from_str(no_prefix);

        assert!(no_prefix_token.is_err());

        let correct_token = "cashuAeyJ0b2tlbiI6W3sibWludCI6Imh0dHBzOi8vODMzMy5zcGFjZTozMzM4IiwicHJvb2ZzIjpbeyJhbW91bnQiOjIsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6IjQwNzkxNWJjMjEyYmU2MWE3N2UzZTZkMmFlYjRjNzI3OTgwYmRhNTFjZDA2YTZhZmMyOWUyODYxNzY4YTc4MzciLCJDIjoiMDJiYzkwOTc5OTdkODFhZmIyY2M3MzQ2YjVlNDM0NWE5MzQ2YmQyYTUwNmViNzk1ODU5OGE3MmYwY2Y4NTE2M2VhIn0seyJhbW91bnQiOjgsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSIsInNlY3JldCI6ImZlMTUxMDkzMTRlNjFkNzc1NmIwZjhlZTBmMjNhNjI0YWNhYTNmNGUwNDJmNjE0MzNjNzI4YzcwNTdiOTMxYmUiLCJDIjoiMDI5ZThlNTA1MGI4OTBhN2Q2YzA5NjhkYjE2YmMxZDVkNWZhMDQwZWExZGUyODRmNmVjNjlkNjEyOTlmNjcxMDU5In1dfV0sInVuaXQiOiJzYXQiLCJtZW1vIjoiVGhhbmsgeW91LiJ9";

        let correct_token = TokenV3::from_str(correct_token);

        assert!(correct_token.is_ok());
    }

    #[test]
    fn test_token_v4_raw_roundtrip() {
        let token_raw = hex::decode("6372617742a4617481a261694800ad268c4d1f5826617081a3616101617378403961366462623834376264323332626137366462306466313937323136623239643362386363313435353363643237383237666331636339343266656462346561635821038618543ffb6b8695df4ad4babcde92a34a96bdcd97dcee0d7ccf98d4721267926164695468616e6b20796f75616d75687474703a2f2f6c6f63616c686f73743a33333338617563736174").unwrap();
        let token = TokenV4::try_from(&token_raw).expect("Token deserialization error");
        let token_raw_ = token.to_raw_bytes().expect("Token serialization error");
        let token_ = TokenV4::try_from(&token_raw_).expect("Token deserialization error");
        assert!(token_ == token)
    }

    #[test]
    fn test_token_generic_raw_roundtrip() {
        let tokenv4_raw = hex::decode("6372617742a4617481a261694800ad268c4d1f5826617081a3616101617378403961366462623834376264323332626137366462306466313937323136623239643362386363313435353363643237383237666331636339343266656462346561635821038618543ffb6b8695df4ad4babcde92a34a96bdcd97dcee0d7ccf98d4721267926164695468616e6b20796f75616d75687474703a2f2f6c6f63616c686f73743a33333338617563736174").unwrap();
        let tokenv4 = Token::try_from(&tokenv4_raw).expect("Token deserialization error");
        let tokenv4_ = TokenV4::try_from(&tokenv4_raw).expect("Token deserialization error");
        let tokenv4_bytes = tokenv4.to_raw_bytes().expect("Serialization error");
        let tokenv4_bytes_ = tokenv4_.to_raw_bytes().expect("Serialization error");
        assert!(tokenv4_bytes_ == tokenv4_bytes);
    }

    #[test]
    fn test_token_with_duplicate_proofs() {
        // Create a token with duplicate proofs
        let mint_url = MintUrl::from_str("https://example.com").unwrap();
        let keyset_id = Id::from_str("009a1f293253e41e").unwrap();

        let secret = Secret::generate();
        // Create two identical proofs
        let proof1 = Proof {
            c_pq: None,
            amount: Amount::from(10),
            keyset_id,
            secret: secret.clone(),
            c: crate::nuts::DhkePoint::from_hex_any_curve(
                "02bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea",
            )
            .unwrap(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        };

        let proof2 = proof1.clone(); // Duplicate proof

        // Create a token with the duplicate proofs
        let proofs = vec![proof1.clone(), proof2].into_iter().collect();
        let token = Token::new(mint_url.clone(), proofs, None, CurrencyUnit::Sat);

        // Verify that value() returns an error
        let result = token.value();
        assert!(result.is_err());

        // Proofs with the same secret are duplicates even if another field differs.
        let proof2 = Proof {
            amount: Amount::from(10_000),
            ..proof1.clone()
        };

        let proofs = vec![proof1.clone(), proof2.clone()].into_iter().collect();
        let token = Token::new(mint_url.clone(), proofs, None, CurrencyUnit::Sat);

        let result = token.value();
        assert!(result.is_err());

        let proofs = vec![proof1.clone(), proof2].into_iter().collect();
        let token = TokenV3::new(mint_url.clone(), proofs, None, Some(CurrencyUnit::Sat))
            .expect("token should be created");

        let result = token.value();
        assert!(result.is_err());

        // Create a token with unique proofs
        let proof3 = Proof {
            c_pq: None,
            amount: Amount::from(10),
            keyset_id,
            secret: Secret::generate(),
            c: crate::nuts::DhkePoint::from_hex_any_curve(
                "03bc9097997d81afb2cc7346b5e4345a9346bd2a506eb7958598a72f0cf85163ea",
            )
            .unwrap(), // Different C value
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        };

        let proofs = vec![proof1, proof3].into_iter().collect();
        let token = Token::new(mint_url, proofs, None, CurrencyUnit::Sat);

        // Verify that value() succeeds with unique proofs
        let result = token.value();
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), Amount::from(20));
    }

    #[test]
    fn token_value_rejects_duplicate_secrets_across_keyset_versions() {
        let mint = MintUrl::from_str("https://example.com").unwrap();
        let (secret, _) = Secret::generate_v3();
        let legacy = Proof {
            c_pq: None,
            amount: Amount::from(1),
            keyset_id: Id::from_str("009a1f293253e41e").unwrap(),
            secret: secret.clone(),
            c: crate::dhke::hash_to_curve(secret.as_bytes())
                .unwrap()
                .into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        };
        for version in ["01", "02"] {
            let id = format!("{version}{}", "ab".repeat(32))
                .parse::<Id>()
                .unwrap();
            let other = Proof {
                keyset_id: id,
                c: crate::dhke::hash_secret_to_curve(&secret, id.get_version()).unwrap(),
                ..legacy.clone()
            };
            let proofs = vec![legacy.clone(), other];
            let v3 =
                TokenV3::new(mint.clone(), proofs.clone(), None, Some(CurrencyUnit::Sat)).unwrap();
            let v4 = Token::new(mint.clone(), proofs, None, CurrencyUnit::Sat);
            for value in [v3.value(), v4.value()] {
                assert!(matches!(value, Err(Error::DuplicateProofs)));
            }
        }
    }

    #[test]
    fn test_token_from_proofs_with_idv2_round_trip() {
        let mint_url = MintUrl::from_str("https://example.com").unwrap();

        let keysets_info: Vec<KeySetInfo> = (0..10)
            .map(|_| {
                let mut bytes: [u8; 33] = [0u8; 33];
                bytes[0] = 1u8;
                rand::thread_rng().fill_bytes(&mut bytes[1..]);
                let id = Id::from_bytes(&bytes).unwrap();
                KeySetInfo {
                    hybrid: None,
                    id,
                    unit: CurrencyUnit::Sat,
                    active: true,
                    input_fee_ppk: 0,
                    final_expiry: None,
                }
            })
            .collect();

        let chosen_keyset_id = keysets_info[0].id;
        // Make up a bunch of fake proofs
        let proofs = (0..5)
            .map(|_| {
                let mut c_preimage: [u8; 33] = [0u8; 33];
                c_preimage[0] = 1u8;
                rand::thread_rng().fill_bytes(&mut c_preimage[1..]);
                Proof::new(
                    Amount::from(1),
                    chosen_keyset_id,
                    Secret::generate(),
                    hash_to_curve(&c_preimage).unwrap(),
                )
            })
            .collect();

        let token = Token::new(mint_url.clone(), proofs, None, CurrencyUnit::Sat);
        let token_str = token.to_string();

        let token1 = Token::from_str(&token_str);
        assert!(token1.is_ok());

        let proofs1 = token1.unwrap().proofs(&keysets_info);
        assert!(proofs1.is_ok());

        //println!("{:?}", proofs1);
    }

    #[test]
    fn test_token_proofs_with_unknown_short_keyset_id() {
        let mint_url = MintUrl::from_str("https://example.com").unwrap();

        let keysets_info: Vec<KeySetInfo> = (0..10)
            .map(|_| {
                let mut bytes: [u8; 33] = [0u8; 33];
                bytes[0] = 1u8;
                rand::thread_rng().fill_bytes(&mut bytes[1..]);
                let id = Id::from_bytes(&bytes).unwrap();
                KeySetInfo {
                    hybrid: None,
                    id,
                    unit: CurrencyUnit::Sat,
                    active: true,
                    input_fee_ppk: 0,
                    final_expiry: None,
                }
            })
            .collect();

        let chosen_keyset_id =
            Id::from_str("01c352c0b47d42edb764bddf8c53d77b85f057157d92084d9d05e876251ecd8422")
                .unwrap();

        // Make up a bunch of fake proofs
        let proofs = (0..5)
            .map(|_| {
                let mut c_preimage: [u8; 33] = [0u8; 33];
                c_preimage[0] = 1u8;
                rand::thread_rng().fill_bytes(&mut c_preimage[1..]);
                Proof::new(
                    Amount::from(1),
                    chosen_keyset_id,
                    Secret::generate(),
                    hash_to_curve(&c_preimage).unwrap(),
                )
            })
            .collect();

        let token = Token::new(mint_url.clone(), proofs, None, CurrencyUnit::Sat);
        let token_str = token.to_string();

        let token1 = Token::from_str(&token_str);
        assert!(token1.is_ok());

        let proofs1 = token1.unwrap().proofs(&keysets_info);
        assert!(proofs1.is_err());
    }

    fn v4_proof_maps(token: &str) -> Vec<Vec<(ciborium::Value, ciborium::Value)>> {
        let bytes = general_purpose::URL_SAFE_NO_PAD
            .decode(token["cashuB".len()..].trim_end_matches('='))
            .unwrap();
        let token: ciborium::Value = ciborium::from_reader(bytes.as_slice()).unwrap();
        let entries = token
            .as_map()
            .unwrap()
            .iter()
            .find(|(key, _)| key.as_text() == Some("t"))
            .unwrap()
            .1
            .as_array()
            .unwrap();
        entries
            .iter()
            .flat_map(|entry| {
                entry
                    .as_map()
                    .unwrap()
                    .iter()
                    .find(|(key, _)| key.as_text() == Some("p"))
                    .unwrap()
                    .1
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|proof| proof.as_map().unwrap().clone())
            })
            .collect()
    }

    fn v4_token_from_proof_maps(
        token: &str,
        rewrite: impl Fn(&mut Vec<(ciborium::Value, ciborium::Value)>),
    ) -> String {
        let bytes = general_purpose::URL_SAFE_NO_PAD
            .decode(token["cashuB".len()..].trim_end_matches('='))
            .unwrap();
        let mut token: ciborium::Value = ciborium::from_reader(bytes.as_slice()).unwrap();
        for entry in token
            .as_map_mut()
            .unwrap()
            .iter_mut()
            .find(|(key, _)| key.as_text() == Some("t"))
            .unwrap()
            .1
            .as_array_mut()
            .unwrap()
        {
            for proof in entry
                .as_map_mut()
                .unwrap()
                .iter_mut()
                .find(|(key, _)| key.as_text() == Some("p"))
                .unwrap()
                .1
                .as_array_mut()
                .unwrap()
            {
                rewrite(proof.as_map_mut().unwrap());
            }
        }
        let mut bytes = Vec::new();
        ciborium::into_writer(&token, &mut bytes).unwrap();
        format!("cashuB{}", general_purpose::URL_SAFE_NO_PAD.encode(bytes))
    }

    fn token_v4_with_witness() -> (Token, crate::nuts::Witness) {
        let mint_url = MintUrl::from_str("https://example.com").unwrap();
        let keyset_id = Id::from_str("009a1f293253e41e").unwrap();
        let witness = crate::nuts::Witness::P2PKWitness(crate::nuts::nut11::P2PKWitness {
            signatures: vec!["60f3c9b766770b46caac1d27e1ae6b77c8866ebaeba0b9489fe6a15a837eaa6fcd6eaa825499c72ac342983983fd3ba3a8a41f56677cc99ffd73da68b59e1383".to_string()],
        });
        let mut proof = Proof::new(
            Amount::from(1),
            keyset_id,
            Secret::generate(),
            crate::nuts::SecretKey::generate().public_key(),
        );
        proof.witness = Some(witness.clone());
        let token = Token::new(
            mint_url,
            vec![proof].into_iter().collect(),
            None,
            CurrencyUnit::Sat,
        );
        (token, witness)
    }

    #[test]
    fn test_token_v4_witness_uses_spec_key() {
        let (token, witness) = token_v4_with_witness();
        let encoded = token.to_string();
        assert!(encoded.starts_with("cashuB"));

        let proofs = v4_proof_maps(&encoded);
        assert_eq!(proofs.len(), 1);
        let keys: Vec<_> = proofs[0].iter().filter_map(|(k, _)| k.as_text()).collect();
        assert!(keys.contains(&"w"), "keys: {keys:?}");
        assert!(!keys.contains(&"witness"), "keys: {keys:?}");

        // NUT-00 encodes the witness as a string.
        let value = &proofs[0]
            .iter()
            .find(|(k, _)| k.as_text() == Some("w"))
            .unwrap()
            .1;
        let parsed: crate::nuts::nut11::P2PKWitness =
            serde_json::from_str(value.as_text().unwrap()).unwrap();
        assert_eq!(crate::nuts::Witness::P2PKWitness(parsed), witness);

        let decoded = TokenV4::from_str(&encoded).unwrap();
        assert_eq!(decoded.token[0].proofs[0].witness, Some(witness));
    }

    #[test]
    fn test_token_v4_decodes_witness_from_spec_and_legacy_keys() {
        let (token, witness) = token_v4_with_witness();
        let encoded = token.to_string();

        for key in ["w", "witness"] {
            let rewritten = v4_token_from_proof_maps(&encoded, |fields| {
                let value = fields
                    .iter()
                    .find(|(k, _)| matches!(k.as_text(), Some("w") | Some("witness")))
                    .unwrap()
                    .1
                    .clone();
                fields.retain(|(k, _)| !matches!(k.as_text(), Some("w") | Some("witness")));
                fields.push((ciborium::Value::Text(key.to_string()), value));
            });
            let decoded = TokenV4::from_str(&rewritten).unwrap();
            assert_eq!(
                decoded.token[0].proofs[0].witness,
                Some(witness.clone()),
                "key {key}"
            );
        }
    }

    #[test]
    fn test_token_spending_condition_helpers_p2pk_htlc_v4() {
        let mint_url = MintUrl::from_str("https://example.com").unwrap();
        let keyset_id = Id::from_str("009a1f293253e41e").unwrap();

        // P2PK: base pubkey plus an extra pubkey via tags, refund key, and locktime
        let sk1 = crate::nuts::SecretKey::generate();
        let pk1 = sk1.public_key();
        let sk2 = crate::nuts::SecretKey::generate();
        let pk2 = sk2.public_key();
        let refund_sk = crate::nuts::SecretKey::generate();
        let refund_pk = refund_sk.public_key();

        let cond_p2pk = Conditions {
            locktime: Some(1_700_000_000),
            pubkeys: Some(vec![pk2]),
            refund_keys: Some(vec![refund_pk]),
            num_sigs: Some(1),
            sig_flag: SigFlag::SigInputs,
            num_sigs_refund: None,
        };

        let nut10_p2pk = crate::nuts::Nut10Secret::new(
            crate::nuts::Kind::P2PK,
            crate::nuts::SecretData::new(pk1.to_string(), Some(cond_p2pk.clone())),
        );
        let secret_p2pk: Secret = nut10_p2pk.try_into().unwrap();

        // HTLC: use a known preimage hash and its own locktime
        let preimage = b"cdk-test-preimage";
        let htlc_hash = Sha256Hash::hash(preimage);
        let cond_htlc = Conditions {
            locktime: Some(1_800_000_000),
            ..Default::default()
        };
        let nut10_htlc = crate::nuts::Nut10Secret::new(
            crate::nuts::Kind::HTLC,
            crate::nuts::SecretData::new(htlc_hash.to_string(), Some(cond_htlc.clone())),
        );
        let secret_htlc: Secret = nut10_htlc.try_into().unwrap();

        // Build two proofs (one P2PK, one HTLC)
        let proof_p2pk = Proof::new(Amount::from(1), keyset_id, secret_p2pk.clone(), pk1);
        let proof_htlc = Proof::new(Amount::from(2), keyset_id, secret_htlc.clone(), pk2);
        let token = Token::new(
            mint_url,
            vec![proof_p2pk, proof_htlc].into_iter().collect(),
            None,
            CurrencyUnit::Sat,
        );

        // token_secrets should see both
        assert_eq!(token.token_secrets().len(), 2);

        // spending_conditions should contain both kinds with their conditions
        let sc = token.spending_conditions().unwrap();
        assert!(sc.contains(&SpendingConditions::P2PKConditions {
            data: pk1,
            conditions: Some(cond_p2pk.clone())
        }));
        assert!(sc.contains(&SpendingConditions::HTLCConditions {
            data: htlc_hash,
            conditions: Some(cond_htlc.clone())
        }));

        // p2pk_pubkeys should include base pk1 and extra pk2 from tags (deduped)
        let pks = token.p2pk_pubkeys().unwrap();
        assert!(pks.contains(&pk1));
        assert!(pks.contains(&pk2));
        assert_eq!(pks.len(), 2);

        // p2pk_refund_pubkeys should include refund_pk only
        let refund = token.p2pk_refund_pubkeys().unwrap();
        assert!(refund.contains(&refund_pk));
        assert_eq!(refund.len(), 1);

        // htlc_hashes should include exactly our hash
        let hashes = token.htlc_hashes().unwrap();
        assert!(hashes.contains(&htlc_hash));
        assert_eq!(hashes.len(), 1);

        // locktimes should include both unique locktimes
        let lts = token.locktimes().unwrap();
        assert!(lts.contains(&1_700_000_000));
        assert!(lts.contains(&1_800_000_000));
        assert_eq!(lts.len(), 2);
    }

    #[test]
    fn test_token_spending_condition_helpers_dedup_and_v3() {
        let mint_url = MintUrl::from_str("https://example.org").unwrap();
        let id = Id::from_str("00ad268c4d1f5826").unwrap();

        // Same P2PK conditions duplicated across two proofs
        let sk = crate::nuts::SecretKey::generate();
        let pk = sk.public_key();

        let cond = Conditions {
            locktime: Some(1_650_000_000),
            pubkeys: Some(vec![pk]), // include itself to test dedup inside pubkeys()
            refund_keys: Some(vec![pk]), // deliberate duplicate
            num_sigs: Some(1),
            sig_flag: SigFlag::SigInputs,
            num_sigs_refund: None,
        };

        let nut10 = crate::nuts::Nut10Secret::new(
            crate::nuts::Kind::P2PK,
            crate::nuts::SecretData::new(pk.to_string(), Some(cond.clone())),
        );
        let secret: Secret = nut10.try_into().unwrap();

        let p1 = Proof::new(Amount::from(1), id, secret.clone(), pk);
        let p2 = Proof::new(Amount::from(2), id, secret.clone(), pk);

        // Build a V3 token explicitly and wrap into Token::TokenV3
        let token_v3 = TokenV3::new(
            mint_url,
            vec![p1, p2].into_iter().collect(),
            None,
            Some(CurrencyUnit::Sat),
        )
        .unwrap();
        let token = Token::TokenV3(token_v3);

        // Helpers should dedup
        let sc = token.spending_conditions().unwrap();
        assert_eq!(sc.len(), 1); // identical conditions across proofs

        let pks = token.p2pk_pubkeys().unwrap();
        assert!(pks.contains(&pk));
        assert_eq!(pks.len(), 1); // duplicates removed

        let refunds = token.p2pk_refund_pubkeys().unwrap();
        assert!(refunds.contains(&pk));
        assert_eq!(refunds.len(), 1);

        let lts = token.locktimes().unwrap();
        assert!(lts.contains(&1_650_000_000));
        assert_eq!(lts.len(), 1);

        // No HTLC here
        let hashes = token.htlc_hashes().unwrap();
        assert!(hashes.is_empty());

        // token_secrets length equals number of proofs even if conditions identical
        assert_eq!(token.token_secrets().len(), 2);
    }

    const NUT28_EXAMPLE_V4_TOKEN: &str = "cashuBo2FtdWh0dHA6Ly9sb2NhbGhvc3Q6MzMzOGF1Y3NhdGF0gaJhaUgAmh8pMlPkHmFwgqVhYRhAYXN4q1siUDJQSyIseyJub25jZSI6ImQ0YTE3YTg4ZjVkMGMwOTAwMWY3YjQ1M2M0MmMxZjlkNWE4NzM2M2IxZjY2MzdhNWE4M2ZjMzFhNmEzYjcyNjYiLCJkYXRhIjoiMDNiN2MwM2ViMDVhMGE1MzljZmM0MzhlODFiY2YzOGI2NWI3YmI4Njg1ZTg3OTBmOWI4NTNiZmUzZDc3YWQ1MzE1IiwidGFncyI6W119XWFjWCEDgYVd3MQ0qakLNWTynveOcnH4VE0AVnY7QYsA6IUlwP9hZKNhZVggI_IZCxi_0EPTpSYQPhX0qTjWRqa_k7AX4rt8heFUCzJhc1ggYXiXhFbELu6O77UIMPwxRr4nsFYZ8E40kNxZYAXwzHhhclgg0mpVqjnKUJV_2vVANrAQU7DeQgSLlqb7KhZ-A_ANCg9icGVYIQKozaTPRIv86ankbliMBuoXgPy5Tju98yd_QpldQDqLDKVhYRhAYXN5AWNbIkhUTEMiLHsibm9uY2UiOiI4YjFmMThhYTg1YTI3ODc5MDNjZmRjNzc2ZmRlMGI4NTU1YmRiMTI2ZWVhMDJiMDVjZDg0ZGUwNmE0ZjRiNTUxIiwiZGF0YSI6ImVjNDkxNmRkMjhmYzRjMTBkNzhlMjg3Y2E1ZDljYzUxZWUxYWU3M2NiZmRlMDhjNmIzNzMyNGNiZmFhYzhiYzUiLCJ0YWdzIjpbWyJwdWJrZXlzIiwiMDM1MmZiNmQ5MzM2MGI3YzI1MzhlZWRmM2M4NjFmMzJlYTU4ODNmY2VlYzlmM2U1NzNkOWQ4NDM3NzQyMGRhODM4Il0sWyJsb2NrdGltZSIsIjE2ODk0MTgzMjkiXSxbInJlZnVuZCIsIjAzNjY3MzYxY2E5MjUwNjVkY2FmZWEwYTcwNWJhNDllNzViZGQ3OTc1NzUxZmNjOTMzZTA1OTUzNDYzYzc5ZmZmMSJdXX1dYWNYIQJwq6CYySCtr6HOdazvsG2MxUHvgCcPcMx7ZjdbeJ7ZvmFko2FlWCCexbbyCVqNx9BSoA4LsFCsleYz5wJXVjDP1Dy1hZLSoWFzWCC9btB5uVQVGJjK2sOMO40zccINZ-jF8GrzzuQVKsMXtGFyWCDoNJz4jlqfAl8Acr-KLbSNOUutn3vj2AI_nukN4cGSTWJwZVghAqjNpM9Ei_zpqeRuWIwG6heA_LlOO73zJ39CmV1AOosM";

    #[test]
    fn test_nut28_example_v4_token_round_trip() {
        // NUT-28 example V4 token (cashubtc/nuts#402): the P2PK and HTLC
        // example proofs encoded as a V4 token, pinning the `pe` field
        // (ephemeral pubkey E as a 33-byte CBOR bstr) and the dleq wire
        // format (32-byte bstrs).
        let token_str = NUT28_EXAMPLE_V4_TOKEN;

        let token = TokenV4::from_str(token_str).unwrap();

        assert_eq!(
            token.mint_url,
            MintUrl::from_str("http://localhost:3338").unwrap()
        );
        assert_eq!(token.unit, CurrencyUnit::Sat);
        assert!(token.memo.is_none());
        assert_eq!(token.token.len(), 1);

        let token_entry = &token.token[0];
        assert_eq!(
            token_entry.keyset_id,
            ShortKeysetId::from(Id::from_str("009a1f293253e41e").unwrap())
        );
        assert_eq!(token_entry.proofs.len(), 2);

        // First proof: the P2PK example, receiver key blinded at slot 0.
        let p2pk = &token_entry.proofs[0];
        assert_eq!(p2pk.amount, Amount::from(64));
        assert_eq!(
            p2pk.secret,
            Secret::from_str("[\"P2PK\",{\"nonce\":\"d4a17a88f5d0c09001f7b453c42c1f9d5a87363b1f6637a5a83fc31a6a3b7266\",\"data\":\"03b7c03eb05a0a539cfc438e81bcf38b65b7bb8685e8790f9b853bfe3d77ad5315\",\"tags\":[]}]")
                .unwrap()
        );
        assert_eq!(
            p2pk.c,
            DhkePoint::from_hex_any_curve(
                "0381855ddcc434a9a90b3564f29ef78e7271f8544d0056763b418b00e88525c0ff"
            )
            .unwrap()
        );
        assert_eq!(
            p2pk.dleq,
            Some(crate::nuts::nut12::ProofDleq {
                e: crate::nuts::SecretKey::from_hex(
                    "23f2190b18bfd043d3a526103e15f4a938d646a6bf93b017e2bb7c85e1540b32"
                )
                .unwrap(),
                s: crate::nuts::SecretKey::from_hex(
                    "6178978456c42eee8eefb50830fc3146be27b05619f04e3490dc596005f0cc78"
                )
                .unwrap(),
                r: crate::nuts::BlindingFactor::from_hex(
                    "d26a55aa39ca50957fdaf54036b01053b0de42048b96a6fb2a167e03f00d0a0f"
                )
                .unwrap(),
            })
        );
        assert_eq!(
            p2pk.p2pk_e,
            Some(
                PublicKey::from_hex(
                    "02a8cda4cf448bfce9a9e46e588c06ea1780fcb94e3bbdf3277f42995d403a8b0c"
                )
                .unwrap()
            )
        );
        assert!(p2pk.witness.is_none());

        // Second proof: the HTLC example, hash lock at slot 0 unblinded,
        // `pubkeys` key blinded at slot 1, `refund` key at slot 2.
        let htlc = &token_entry.proofs[1];
        assert_eq!(htlc.amount, Amount::from(64));
        assert_eq!(
            htlc.secret,
            Secret::from_str("[\"HTLC\",{\"nonce\":\"8b1f18aa85a2787903cfdc776fde0b8555bdb126eea02b05cd84de06a4f4b551\",\"data\":\"ec4916dd28fc4c10d78e287ca5d9cc51ee1ae73cbfde08c6b37324cbfaac8bc5\",\"tags\":[[\"pubkeys\",\"0352fb6d93360b7c2538eedf3c861f32ea5883fceec9f3e573d9d84377420da838\"],[\"locktime\",\"1689418329\"],[\"refund\",\"03667361ca925065dcafea0a705ba49e75bdd7975751fcc933e05953463c79fff1\"]]}]")
                .unwrap()
        );
        assert_eq!(
            htlc.c,
            DhkePoint::from_hex_any_curve(
                "0270aba098c920adafa1ce75acefb06d8cc541ef80270f70cc7b66375b789ed9be"
            )
            .unwrap()
        );
        assert_eq!(
            htlc.dleq,
            Some(crate::nuts::nut12::ProofDleq {
                e: crate::nuts::SecretKey::from_hex(
                    "9ec5b6f2095a8dc7d052a00e0bb050ac95e633e702575630cfd43cb58592d2a1"
                )
                .unwrap(),
                s: crate::nuts::SecretKey::from_hex(
                    "bd6ed079b954151898cadac38c3b8d3371c20d67e8c5f06af3cee4152ac317b4"
                )
                .unwrap(),
                r: crate::nuts::BlindingFactor::from_hex(
                    "e8349cf88e5a9f025f0072bf8a2db48d394bad9f7be3d8023f9ee90de1c1924d"
                )
                .unwrap(),
            })
        );
        assert_eq!(
            htlc.p2pk_e,
            Some(
                PublicKey::from_hex(
                    "02a8cda4cf448bfce9a9e46e588c06ea1780fcb94e3bbdf3277f42995d403a8b0c"
                )
                .unwrap()
            )
        );
        assert!(htlc.witness.is_none());

        // Re-encodes byte-for-byte, pinning the `pe` and dleq wire format.
        assert_eq!(token.to_string(), token_str);
    }

    // Rewrite only the wire metadata, leaving the published example proofs intact.
    fn nut28_token_with_pe(pe: Option<ciborium::Value>) -> String {
        use ciborium::Value;

        let bytes = general_purpose::URL_SAFE_NO_PAD
            .decode(&NUT28_EXAMPLE_V4_TOKEN[6..])
            .unwrap();
        let mut token: Value = ciborium::from_reader(bytes.as_slice()).unwrap();
        let entries = token
            .as_map_mut()
            .unwrap()
            .iter_mut()
            .find(|(key, _)| key.as_text() == Some("t"))
            .unwrap()
            .1
            .as_array_mut()
            .unwrap();
        for entry in entries {
            let proofs = entry
                .as_map_mut()
                .unwrap()
                .iter_mut()
                .find(|(key, _)| key.as_text() == Some("p"))
                .unwrap()
                .1
                .as_array_mut()
                .unwrap();
            for proof in proofs {
                let fields = proof.as_map_mut().unwrap();
                fields.retain(|(key, _)| key.as_text() != Some("pe"));
                if let Some(pe) = &pe {
                    fields.push((Value::Text("pe".to_string()), pe.clone()));
                }
            }
        }
        let mut bytes = Vec::new();
        ciborium::into_writer(&token, &mut bytes).unwrap();
        format!("cashuB{}", general_purpose::URL_SAFE_NO_PAD.encode(bytes))
    }

    #[test]
    fn test_nut28_proof_v4_json_roundtrip() {
        let token = TokenV4::from_str(NUT28_EXAMPLE_V4_TOKEN).unwrap();
        for proof in &token.token[0].proofs {
            assert!(proof.p2pk_e.is_some());
            let json = serde_json::to_string(proof).unwrap();
            let decoded: ProofV4 = serde_json::from_str(&json).unwrap();
            assert_eq!(&decoded, proof);
        }
    }

    #[test]
    fn test_nut28_utf8_pe_bytes_roundtrip() {
        let mut bytes = [b'0'; 33];
        bytes[0] = 0x02;
        let key = PublicKey::from_slice(&bytes).unwrap();
        assert!(std::str::from_utf8(&bytes).is_ok());

        let encoded = nut28_token_with_pe(Some(ciborium::Value::Bytes(bytes.to_vec())));
        let token = TokenV4::from_str(&encoded).unwrap();
        assert!(token.token[0]
            .proofs
            .iter()
            .all(|proof| proof.p2pk_e == Some(key)));
        assert_eq!(TokenV4::from_str(&token.to_string()).unwrap(), token);
    }

    #[test]
    fn test_nut28_legacy_pe_normalizes_to_bytes() {
        let key = "02a8cda4cf448bfce9a9e46e588c06ea1780fcb94e3bbdf3277f42995d403a8b0c";
        let legacy = nut28_token_with_pe(Some(ciborium::Value::Text(key.to_string())));
        let token = TokenV4::from_str(&legacy).unwrap();
        let canonical = TokenV4::from_str(NUT28_EXAMPLE_V4_TOKEN).unwrap();

        assert_eq!(token, canonical);
        assert_eq!(token.to_string(), NUT28_EXAMPLE_V4_TOKEN);
    }

    #[test]
    fn test_nut28_missing_or_null_pe() {
        for pe in [None, Some(ciborium::Value::Null)] {
            let token = TokenV4::from_str(&nut28_token_with_pe(pe)).unwrap();
            assert!(token.token[0]
                .proofs
                .iter()
                .all(|proof| proof.p2pk_e.is_none()));
            assert_eq!(TokenV4::from_str(&token.to_string()).unwrap(), token);
        }
    }

    #[test]
    fn test_nut28_invalid_pe_is_rejected() {
        use ciborium::Value;

        for pe in [
            Value::Text("not hex".to_string()),
            Value::Text("00".repeat(33)),
            Value::Bytes(vec![0; 33]),
            Value::Bytes(vec![2; 32]),
            Value::Bool(true),
        ] {
            assert!(TokenV4::from_str(&nut28_token_with_pe(Some(pe))).is_err());
        }
    }

    #[test]
    fn token_v4_rejects_proofs_on_the_wrong_curve() {
        use crate::nuts::nut01::BlsG1PublicKey;
        use crate::nuts::DhkePoint;

        let secp: DhkePoint = crate::nuts::SecretKey::generate().public_key().into();
        let bls: DhkePoint = BlsG1PublicKey::hash_to_curve(b"signature").into();
        let legacy_id = Id::from_str("009a1f293253e41e").unwrap();
        let mut v3_id_bytes = [1u8; 33];
        v3_id_bytes[0] = KeySetVersion::Version02.to_byte();
        let v3_id = Id::from_bytes(&v3_id_bytes).unwrap();

        let roundtrip = |keyset_id: Id, c: DhkePoint| {
            let proof = Proof::new(Amount::from(1), keyset_id, Secret::generate(), c);
            let token = TokenV4Token::new(keyset_id, vec![proof]);
            let mut cbor = Vec::new();
            ciborium::into_writer(&token, &mut cbor).expect("encode");
            ciborium::from_reader::<TokenV4Token, _>(cbor.as_slice())
        };

        roundtrip(legacy_id, secp).expect("secp256k1 point on a legacy keyset");
        roundtrip(v3_id, bls).expect("BLS point on a v3 keyset");
        assert!(roundtrip(legacy_id, bls).is_err());
        assert!(roundtrip(v3_id, secp).is_err());
    }

    #[test]
    fn token_v4_rejects_uncompressed_secp256k1_signatures() {
        use ciborium::Value;

        let key = crate::nuts::SecretKey::generate().public_key();
        let keyset_id = Id::from_str("009a1f293253e41e").unwrap();
        let token_with_c = |c: Vec<u8>| {
            let token = Value::Map(vec![
                (
                    Value::Text("i".to_string()),
                    Value::Bytes(keyset_id.to_bytes()),
                ),
                (
                    Value::Text("p".to_string()),
                    Value::Array(vec![Value::Map(vec![
                        (Value::Text("a".to_string()), Value::Integer(1.into())),
                        (
                            Value::Text("s".to_string()),
                            Value::Text(Secret::generate().to_string()),
                        ),
                        (Value::Text("c".to_string()), Value::Bytes(c)),
                    ])]),
                ),
            ]);
            let mut cbor = Vec::new();
            ciborium::into_writer(&token, &mut cbor).expect("encode");
            ciborium::from_reader::<TokenV4Token, _>(cbor.as_slice())
        };

        let decoded = token_with_c(key.to_bytes().to_vec()).expect("compressed signature");
        assert_eq!(decoded.proofs[0].c, key.into());
        assert!(token_with_c(key.to_uncompressed_bytes().to_vec()).is_err());
    }

    /// tests/00-tests.md "V4 tokens with spend info": each shape decodes to
    /// its spend info and re-encodes to the same string
    #[test]
    fn spend_info_token_vectors() {
        use crate::nuts::nut00::SpendInfo;

        let keyset =
            Id::from_str("022546ab0a2dee9f79510f4e20a4e3d9e894a97361047c594902573a7e64f9d701")
                .unwrap();
        let keysets = [KeySetInfo {
            hybrid: None,
            id: keyset,
            unit: CurrencyUnit::Sat,
            active: true,
            input_fee_ppk: 0,
            final_expiry: None,
        }];
        let leaf = "00020200010104002102e493dbf1c10d80f3581e4904930b1404cc6c13900ee0758474fa94abe8c4cd1306000468a3be80";
        let e = "022f8bde4d1a07209355b4a7250a5c5128e88b84bddc619ab7cba8d569b240efe4";
        let vectors = [
            (
                "0240c186f3e19f6f8cd00db81c5266d5c74ddca48ff848efd0e3e125b2846f30d9",
                serde_json::json!({"k": "930c88ad9dc8531c147862d4ef9c0981200ff1f510c0a9e1c024db725a1d56c6"}),
                "cashuBo2FtcWh0dHBzOi8vbWludC50ZXN0YXVjc2F0YXSBomFpSAIlRqsKLe6fYXCBpGFhCGFzeEIwMjQwYzE4NmYzZTE5ZjZmOGNkMDBkYjgxYzUyNjZkNWM3NGRkY2E0OGZmODQ4ZWZkMGUzZTEyNWIyODQ2ZjMwZDlhY1gwoz3U3ibqlQBgrlxFvcQI1yqvUbqfTM3u5KBA3wZ8qHx5mkBv7IjCoyi3WykOJ_e2YnNpoWFrWCCTDIitnchTHBR4YtTvnAmBIA_x9RDAqeHAJNtyWh1Wxg",
            ),
            (
                "03a3e12cc077e5605f36441046f50c114fcc883b079a34028bed66732e3a419e51",
                serde_json::json!({"E": e}),
                "cashuBo2FtcWh0dHBzOi8vbWludC50ZXN0YXVjc2F0YXSBomFpSAIlRqsKLe6fYXCBpGFhCGFzeEIwM2EzZTEyY2MwNzdlNTYwNWYzNjQ0MTA0NmY1MGMxMTRmY2M4ODNiMDc5YTM0MDI4YmVkNjY3MzJlM2E0MTllNTFhY1gwjrtGJEBKPqUq4u7SdMKZetbGmFBcrPIBHlIckVxZaQmBw2waLLhFPjfefUzliyM2YnNpoWFlWCECL4veTRoHIJNVtKclClxRKOiLhL3cYZq3y6jVabJA7-Q",
            ),
            (
                "02d310a4d661e3158e7d360617e739d6bacbf015431b24a43168db0ab99ef8f828",
                serde_json::json!({"E": e, "tree": [leaf]}),
                "cashuBo2FtcWh0dHBzOi8vbWludC50ZXN0YXVjc2F0YXSBomFpSAIlRqsKLe6fYXCBpGFhCGFzeEIwMmQzMTBhNGQ2NjFlMzE1OGU3ZDM2MDYxN2U3MzlkNmJhY2JmMDE1NDMxYjI0YTQzMTY4ZGIwYWI5OWVmOGY4MjhhY1gwhNoQKw8TlXu-pKkmZcMb_2Sox6XACGfD9U2uFXmtfGQbqHw13lTbCGiTSguWbj1MYnNpomFlWCECL4veTRoHIJNVtKclClxRKOiLhL3cYZq3y6jVabJA7-RhdIFYMQACAgABAQQAIQLkk9vxwQ2A81geSQSTCxQEzGwTkA7gdYR0-pSr6MTNEwYABGijvoA",
            ),
            (
                "02d310a4d661e3158e7d360617e739d6bacbf015431b24a43168db0ab99ef8f828",
                serde_json::json!({"K": "03a3e12cc077e5605f36441046f50c114fcc883b079a34028bed66732e3a419e51", "tree": [leaf]}),
                "cashuBo2FtcWh0dHBzOi8vbWludC50ZXN0YXVjc2F0YXSBomFpSAIlRqsKLe6fYXCBpGFhCGFzeEIwMmQzMTBhNGQ2NjFlMzE1OGU3ZDM2MDYxN2U3MzlkNmJhY2JmMDE1NDMxYjI0YTQzMTY4ZGIwYWI5OWVmOGY4MjhhY1gwhNoQKw8TlXu-pKkmZcMb_2Sox6XACGfD9U2uFXmtfGQbqHw13lTbCGiTSguWbj1MYnNpomFpWCEDo-EswHflYF82RBBG9QwRT8yIOweaNAKL7WZzLjpBnlFhdIFYMQACAgABAQQAIQLkk9vxwQ2A81geSQSTCxQEzGwTkA7gdYR0-pSr6MTNEwYABGijvoA",
            ),
            (
                "035f02db4e3b429de04669e8fba1e786719de8336cedeff3048e944ebcfaf08e23",
                serde_json::json!({
                    "K": "031ed5e2846820073c39cca136f69aa3509b88b8f7f0e9f30159dea1178fa725f5",
                    "u": "c4b697b346799e55a80ba7a0b6f7670a7f62a985c97de685dc693e87dc6d137a",
                    "tree": [leaf],
                }),
                "cashuBo2FtcWh0dHBzOi8vbWludC50ZXN0YXVjc2F0YXSBomFpSAIlRqsKLe6fYXCBpGFhCGFzeEIwMzVmMDJkYjRlM2I0MjlkZTA0NjY5ZThmYmExZTc4NjcxOWRlODMzNmNlZGVmZjMwNDhlOTQ0ZWJjZmFmMDhlMjNhY1gwlqAOdfsAbh676uhg4KCVPJ2hrvRrpGFmEcmRkaMalu3yqAnPNl3kpP68JkE8uRTPYnNpo2FpWCEDHtXihGggBzw5zKE29pqjUJuIuPfw6fMBWd6hF4-nJfVhdVggxLaXs0Z5nlWoC6egtvdnCn9iqYXJfeaF3Gk-h9xtE3phdIFYMQACAgABAQQAIQLkk9vxwQ2A81geSQSTCxQEzGwTkA7gdYR0-pSr6MTNEwYABGijvoA",
            ),
        ];
        // Each shape's signature and the nutshell encoding of the same
        // token: full keyset id, top-level map ordered t, m, u.
        let nutshell = [
            (
                "a33dd4de26ea950060ae5c45bdc408d72aaf51ba9f4ccdeee4a040df067ca87c799a406fec88c2a328b75b290e27f7b6",
                "cashuBo2F0gaJhaVghAiVGqwot7p95UQ9OIKTj2eiUqXNhBHxZSQJXOn5k-dcBYXCBpGFhCGFzeEIwMjQwYzE4NmYzZTE5ZjZmOGNkMDBkYjgxYzUyNjZkNWM3NGRkY2E0OGZmODQ4ZWZkMGUzZTEyNWIyODQ2ZjMwZDlhY1gwoz3U3ibqlQBgrlxFvcQI1yqvUbqfTM3u5KBA3wZ8qHx5mkBv7IjCoyi3WykOJ_e2YnNpoWFrWCCTDIitnchTHBR4YtTvnAmBIA_x9RDAqeHAJNtyWh1WxmFtcWh0dHBzOi8vbWludC50ZXN0YXVjc2F0",
            ),
            (
                "8ebb4624404a3ea52ae2eed274c2997ad6c698505cacf2011e521c915c59690981c36c1a2cb8453e37de7d4ce58b2336",
                "cashuBo2F0gaJhaVghAiVGqwot7p95UQ9OIKTj2eiUqXNhBHxZSQJXOn5k-dcBYXCBpGFhCGFzeEIwM2EzZTEyY2MwNzdlNTYwNWYzNjQ0MTA0NmY1MGMxMTRmY2M4ODNiMDc5YTM0MDI4YmVkNjY3MzJlM2E0MTllNTFhY1gwjrtGJEBKPqUq4u7SdMKZetbGmFBcrPIBHlIckVxZaQmBw2waLLhFPjfefUzliyM2YnNpoWFlWCECL4veTRoHIJNVtKclClxRKOiLhL3cYZq3y6jVabJA7-RhbXFodHRwczovL21pbnQudGVzdGF1Y3NhdA",
            ),
            (
                "84da102b0f13957bbea4a92665c31bff64a8c7a5c00867c3f54dae1579ad7c641ba87c35de54db0868934a0b966e3d4c",
                "cashuBo2F0gaJhaVghAiVGqwot7p95UQ9OIKTj2eiUqXNhBHxZSQJXOn5k-dcBYXCBpGFhCGFzeEIwMmQzMTBhNGQ2NjFlMzE1OGU3ZDM2MDYxN2U3MzlkNmJhY2JmMDE1NDMxYjI0YTQzMTY4ZGIwYWI5OWVmOGY4MjhhY1gwhNoQKw8TlXu-pKkmZcMb_2Sox6XACGfD9U2uFXmtfGQbqHw13lTbCGiTSguWbj1MYnNpomFlWCECL4veTRoHIJNVtKclClxRKOiLhL3cYZq3y6jVabJA7-RhdIFYMQACAgABAQQAIQLkk9vxwQ2A81geSQSTCxQEzGwTkA7gdYR0-pSr6MTNEwYABGijvoBhbXFodHRwczovL21pbnQudGVzdGF1Y3NhdA",
            ),
            (
                "84da102b0f13957bbea4a92665c31bff64a8c7a5c00867c3f54dae1579ad7c641ba87c35de54db0868934a0b966e3d4c",
                "cashuBo2F0gaJhaVghAiVGqwot7p95UQ9OIKTj2eiUqXNhBHxZSQJXOn5k-dcBYXCBpGFhCGFzeEIwMmQzMTBhNGQ2NjFlMzE1OGU3ZDM2MDYxN2U3MzlkNmJhY2JmMDE1NDMxYjI0YTQzMTY4ZGIwYWI5OWVmOGY4MjhhY1gwhNoQKw8TlXu-pKkmZcMb_2Sox6XACGfD9U2uFXmtfGQbqHw13lTbCGiTSguWbj1MYnNpomFpWCEDo-EswHflYF82RBBG9QwRT8yIOweaNAKL7WZzLjpBnlFhdIFYMQACAgABAQQAIQLkk9vxwQ2A81geSQSTCxQEzGwTkA7gdYR0-pSr6MTNEwYABGijvoBhbXFodHRwczovL21pbnQudGVzdGF1Y3NhdA",
            ),
            (
                "96a00e75fb006e1ebbeae860e0a0953c9da1aef46ba4616611c99191a31a96edf2a809cf365de4a4febc26413cb914cf",
                "cashuBo2F0gaJhaVghAiVGqwot7p95UQ9OIKTj2eiUqXNhBHxZSQJXOn5k-dcBYXCBpGFhCGFzeEIwMzVmMDJkYjRlM2I0MjlkZTA0NjY5ZThmYmExZTc4NjcxOWRlODMzNmNlZGVmZjMwNDhlOTQ0ZWJjZmFmMDhlMjNhY1gwlqAOdfsAbh676uhg4KCVPJ2hrvRrpGFmEcmRkaMalu3yqAnPNl3kpP68JkE8uRTPYnNpo2FpWCEDHtXihGggBzw5zKE29pqjUJuIuPfw6fMBWd6hF4-nJfVhdVggxLaXs0Z5nlWoC6egtvdnCn9iqYXJfeaF3Gk-h9xtE3phdIFYMQACAgABAQQAIQLkk9vxwQ2A81geSQSTCxQEzGwTkA7gdYR0-pSr6MTNEwYABGijvoBhbXFodHRwczovL21pbnQudGVzdGF1Y3NhdA",
            ),
        ];
        for ((secret, spend_info, token), (c, nutshell)) in vectors.into_iter().zip(nutshell) {
            let decoded = TokenV4::from_str(token).unwrap();
            let proofs = decoded.proofs(&keysets).unwrap();
            assert_eq!(proofs.len(), 1);
            assert_eq!(proofs[0].secret.to_string(), secret);
            assert_eq!(proofs[0].c.to_hex(), c);
            let expected: SpendInfo = serde_json::from_value(spend_info).unwrap();
            assert_eq!(proofs[0].spend_info.as_ref(), Some(&expected));
            // The nutshell string decodes to the same proof.
            let other = TokenV4::from_str(nutshell).unwrap();
            assert_eq!(other.proofs(&keysets).unwrap(), proofs);
            // Re-encoding gives the same string, from the decoded token and
            // from its proofs. CDK pads base64 and the vectors do not; NUT-00
            // makes padding optional, so compare without it.
            assert_eq!(decoded.to_string().trim_end_matches('='), token);
            let rebuilt = TokenV4 {
                pq: None,
                mint_url: decoded.mint_url.clone(),
                unit: decoded.unit.clone(),
                memo: None,
                token: vec![TokenV4Token::new(keyset, proofs)],
            };
            assert_eq!(rebuilt.to_string().trim_end_matches('='), token);
        }
    }

    /// v3 proofs drop a witness on encode and on decode; unknown spend
    /// info fields survive a V4 round trip
    #[test]
    fn v3_token_witness_and_unknown_spend_info() {
        use crate::nuts::nut00::Witness;
        use crate::nuts::nut10::nutroot::NutrootWitness;

        let keyset =
            Id::from_str("022546ab0a2dee9f79510f4e20a4e3d9e894a97361047c594902573a7e64f9d701")
                .unwrap();
        let mut proof: Proof = serde_json::from_value(serde_json::json!({
            "amount": 8,
            "id": "022546ab0a2dee9f79510f4e20a4e3d9e894a97361047c594902573a7e64f9d701",
            "secret": "0240c186f3e19f6f8cd00db81c5266d5c74ddca48ff848efd0e3e125b2846f30d9",
            "C": "a33dd4de26ea950060ae5c45bdc408d72aaf51ba9f4ccdeee4a040df067ca87c799a406fec88c2a328b75b290e27f7b6",
        }))
        .unwrap();
        proof.witness = Some(Witness::from(
            NutrootWitness::from_str(r#"{"signatures":["3c2ce5dc36aea01a9b9f44287ef12e67a7fb0e0113720c3a000b5942835426e6635b09c087dbd30bde77ddf03b43b87858b3d2bf29d4b3ca7895f73e4839d3c2"]}"#).unwrap(),
        ));
        let token = TokenV4Token::new(keyset, vec![proof.clone()]);
        assert!(token.proofs[0].witness.is_none());
        let v3: ProofV3 = proof.into();
        assert!(v3.witness.is_none());

        // A V4 entry carrying a witness and an unknown si field.
        let mut entry = ciborium::Value::Map(vec![
            (ciborium::Value::Text("a".into()), ciborium::Value::Integer(8.into())),
            (
                ciborium::Value::Text("s".into()),
                ciborium::Value::Text(
                    "0240c186f3e19f6f8cd00db81c5266d5c74ddca48ff848efd0e3e125b2846f30d9".into(),
                ),
            ),
            (
                ciborium::Value::Text("c".into()),
                ciborium::Value::Bytes(hex::decode("a33dd4de26ea950060ae5c45bdc408d72aaf51ba9f4ccdeee4a040df067ca87c799a406fec88c2a328b75b290e27f7b6").unwrap()),
            ),
            (
                ciborium::Value::Text("w".into()),
                ciborium::Value::Text(
                    r#"{"leaf":"00020200010104002102e493dbf1c10d80f3581e4904930b1404cc6c13900ee0758474fa94abe8c4cd1306000468a3be80","control":{"K":"03a3e12cc077e5605f36441046f50c114fcc883b079a34028bed66732e3a419e51","path":[]},"signatures":["8e78d060669184b2aad25d26dc7b332c3c75c4f669d3cfcb39c203e84ebaa8db61e8b28e161b2009b524c3bd8f554aaa498e7bf583b2870948b2c17bbca0dc7e"]}"#
                        .into(),
                ),
            ),
            (
                ciborium::Value::Text("si".into()),
                ciborium::Value::Map(vec![
                    (
                        ciborium::Value::Text("k".into()),
                        ciborium::Value::Bytes(hex::decode("930c88ad9dc8531c147862d4ef9c0981200ff1f510c0a9e1c024db725a1d56c6").unwrap()),
                    ),
                    (
                        ciborium::Value::Text("zz".into()),
                        ciborium::Value::Integer(1.into()),
                    ),
                ]),
            ),
        ]);
        let token = ciborium::Value::Map(vec![
            (
                ciborium::Value::Text("m".into()),
                ciborium::Value::Text("https://mint.test".into()),
            ),
            (
                ciborium::Value::Text("u".into()),
                ciborium::Value::Text("sat".into()),
            ),
            (
                ciborium::Value::Text("t".into()),
                ciborium::Value::Array(vec![ciborium::Value::Map(vec![
                    (
                        ciborium::Value::Text("i".into()),
                        ciborium::Value::Bytes(hex::decode("022546ab0a2dee9f").unwrap()),
                    ),
                    (
                        ciborium::Value::Text("p".into()),
                        ciborium::Value::Array(vec![std::mem::replace(
                            &mut entry,
                            ciborium::Value::Null,
                        )]),
                    ),
                ])]),
            ),
        ]);
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(&token, &mut bytes).unwrap();
        let decoded: TokenV4 = ciborium::de::from_reader(bytes.as_slice()).unwrap();
        let proof = &decoded.token[0].proofs[0];
        assert!(proof.witness.is_none());
        let spend_info = proof.spend_info.as_ref().unwrap();
        assert!(spend_info.has_unknown_fields());
        let mut again = Vec::new();
        ciborium::ser::into_writer(&decoded, &mut again).unwrap();
        let reparsed: TokenV4 = ciborium::de::from_reader(again.as_slice()).unwrap();
        assert_eq!(
            reparsed.token[0].proofs[0].spend_info.as_ref(),
            Some(spend_info)
        );
    }

    /// TokenV4 <-> TokenV3 conversions drop the witness of a v3 proof, as
    /// every other token path does, and keep it on pre-v3 proofs
    #[test]
    fn v3_token_conversions_drop_witness() {
        use crate::nuts::nut00::Witness;
        use crate::nuts::nut10::nutroot::NutrootWitness;

        let witness = Witness::from(
            NutrootWitness::from_str(r#"{"signatures":["3c2ce5dc36aea01a9b9f44287ef12e67a7fb0e0113720c3a000b5942835426e6635b09c087dbd30bde77ddf03b43b87858b3d2bf29d4b3ca7895f73e4839d3c2"]}"#).unwrap(),
        );
        let v3_proof = ProofV4 {
            c_pq: None,
            amount: Amount::from(8),
            secret: Secret::from_str(
                "0240c186f3e19f6f8cd00db81c5266d5c74ddca48ff848efd0e3e125b2846f30d9",
            )
            .unwrap(),
            c: DhkePoint::from_hex_for_version(
                "a33dd4de26ea950060ae5c45bdc408d72aaf51ba9f4ccdeee4a040df067ca87c799a406fec88c2a328b75b290e27f7b6",
                KeySetVersion::Version02,
            )
            .unwrap(),
            witness: Some(witness.clone()),
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        };
        let v3_id = ShortKeysetId::from_str("022546ab0a2dee9f").unwrap();
        let token = TokenV4 {
            pq: None,
            mint_url: MintUrl::from_str("https://mint.test").unwrap(),
            unit: CurrencyUnit::Sat,
            memo: None,
            token: vec![TokenV4Token {
                keyset_id: v3_id.clone(),
                proofs: vec![v3_proof],
            }],
        };
        let v3_token = TokenV3::try_from(token).unwrap();
        assert!(v3_token.token[0].proofs[0].witness.is_none());

        // A hand-built v3 ProofV3 with a witness loses it on the way to V4.
        let mut hand_built = v3_token;
        hand_built.token[0].proofs[0].witness = Some(witness);
        let back = TokenV4::try_from(hand_built).unwrap();
        assert!(back.token[0].proofs[0].witness.is_none());

        // Pre-v3 proofs keep their witness through both conversions.
        let (legacy, legacy_witness) = token_v4_with_witness();
        let Token::TokenV4(legacy) = legacy else {
            panic!("expected a V4 token");
        };
        let legacy_v3 = TokenV3::try_from(legacy).unwrap();
        assert_eq!(
            legacy_v3.token[0].proofs[0].witness,
            Some(legacy_witness.clone())
        );
        let legacy_v4 = TokenV4::try_from(legacy_v3).unwrap();
        assert_eq!(legacy_v4.token[0].proofs[0].witness, Some(legacy_witness));
    }

    #[test]
    fn v4_token_interprets_si_after_keyset_version() {
        use ciborium::Value;

        let legacy_id = ShortKeysetId::from_str("009a1f293253e41e").unwrap();
        let legacy_c = crate::dhke::hash_to_curve(b"legacy-secret")
            .unwrap()
            .to_bytes()
            .to_vec();
        let v3_id = ShortKeysetId::from_str("022546ab0a2dee9f").unwrap();
        let (v3_secret, v3_key) = Secret::generate_v3();
        let v3_c = crate::dhke::hash_secret_to_curve(&v3_secret, KeySetVersion::Version02)
            .unwrap()
            .to_bytes();

        let encode_token = |id: &ShortKeysetId, secret: &str, c: &[u8], si: Value| {
            let proof = Value::Map(vec![
                (Value::Text("a".to_owned()), Value::Integer(1.into())),
                (Value::Text("s".to_owned()), Value::Text(secret.to_owned())),
                (Value::Text("c".to_owned()), Value::Bytes(c.to_vec())),
                (Value::Text("si".to_owned()), si),
            ]);
            let entry = Value::Map(vec![
                (Value::Text("i".to_owned()), Value::Bytes(id.to_bytes())),
                (Value::Text("p".to_owned()), Value::Array(vec![proof])),
            ]);
            let root = Value::Map(vec![
                (
                    Value::Text("m".to_owned()),
                    Value::Text("https://mint.test".to_owned()),
                ),
                (Value::Text("u".to_owned()), Value::Text("sat".to_owned())),
                (Value::Text("t".to_owned()), Value::Array(vec![entry])),
            ]);
            let mut bytes = Vec::new();
            ciborium::into_writer(&root, &mut bytes).unwrap();
            bytes
        };

        // Pre-v3 V4 tokens must ignore unknown `si` extensions regardless of type.
        let legacy_bytes = encode_token(
            &legacy_id,
            "legacy-secret",
            &legacy_c,
            Value::Integer(42.into()),
        );
        let decoded_legacy: TokenV4 = ciborium::from_reader(&legacy_bytes[..]).unwrap();
        assert!(decoded_legacy.token[0].proofs[0].spend_info.is_none());

        // v3 V4 tokens interpret `si` as nutroot spend info and reject non-map values.
        let v3_bad_bytes = encode_token(
            &v3_id,
            &v3_secret.to_string(),
            &v3_c,
            Value::Integer(42.into()),
        );
        let err = ciborium::from_reader::<TokenV4, _>(&v3_bad_bytes[..])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("spend info must be a map"),
            "unexpected error: {err}"
        );

        // v3 V4 tokens decode a valid `si` map normally.
        let valid_si = Value::Map(vec![(
            Value::Text("k".to_owned()),
            Value::Bytes(v3_key.to_secret_bytes().to_vec()),
        )]);
        let v3_good_bytes = encode_token(&v3_id, &v3_secret.to_string(), &v3_c, valid_si);
        let decoded_v3: TokenV4 = ciborium::from_reader(&v3_good_bytes[..]).unwrap();
        assert_eq!(
            decoded_v3.token[0].proofs[0].spend_info,
            Some(SpendInfo::bearer(v3_key))
        );

        // JSON Proof / ProofV3 also ignore non-object `spend_info` on pre-v3 keysets.
        let legacy_json = serde_json::json!({
            "amount": 1,
            "id": "009a1f293253e41e",
            "secret": "legacy-secret",
            "C": crate::util::hex::encode(&legacy_c),
            "spend_info": 42
        });
        let legacy_proof: Proof = serde_json::from_value(legacy_json.clone()).unwrap();
        assert!(legacy_proof.spend_info.is_none());
        let legacy_proof_v3: ProofV3 = serde_json::from_value(legacy_json).unwrap();
        assert!(legacy_proof_v3.spend_info.is_none());

        // JSON v3 proofs still reject malformed `spend_info`.
        let v3_bad_json = serde_json::json!({
            "amount": 1,
            "id": format!("02{}", "ab".repeat(32)),
            "secret": v3_secret.to_string(),
            "C": crate::util::hex::encode(&v3_c),
            "spend_info": 42
        });
        assert!(serde_json::from_value::<Proof>(v3_bad_json).is_err());
    }
}
