//! NUT-XX: Mint quote lookup by public key.

use std::collections::HashSet;
use std::num::NonZeroU64;

use bitcoin::hashes::{sha256, Hash};
use bitcoin::secp256k1::{schnorr::Signature, Message};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use thiserror::Error;

use super::nut00::tlv;
use super::nut10::nutroot::sign_digest;
use super::{PaymentMethod, PublicKey, SecretKey};
use crate::util::{hex, tagged_hash::tagged_hash};
use crate::SECP256K1;

const LOOKUP_TAG: &str = "Cashu_MintQuoteLookup";
const TIMESTAMP_WINDOW: u64 = 300;
const COMPRESSED_KEY_LEN: usize = 33;
// Five field headers, the mint key, a u64 timestamp, and the filter byte.
const FIXED_TLV_LEN: usize = 5 * 3 + COMPRESSED_KEY_LEN + 8 + 1;

/// Mint quote lookup request validation errors.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum Error {
    /// A required field is absent or a request field has the wrong shape.
    #[error("Invalid mint quote lookup request")]
    InvalidRequest,
    /// The request has no timestamp.
    #[error("Missing mint quote lookup timestamp")]
    MissingTimestamp,
    /// The timestamp is not a nonnegative integer.
    #[error("Invalid mint quote lookup timestamp")]
    InvalidTimestamp,
    /// The timestamp is too far from the mint's clock.
    #[error("Mint quote lookup timestamp outside the 300-second window")]
    TimestampOutsideWindow,
    /// The key array exceeds the advertised limit.
    #[error("Maximum batch size exceeded: {actual} provided, max {max}")]
    BatchSizeExceeded {
        /// Number of keys in the request.
        actual: usize,
        /// Maximum allowed number of keys.
        max: usize,
    },
    /// A claimed quote lock is not a valid compressed key.
    #[error("Invalid mint quote lookup public key")]
    InvalidPubkey,
    /// More than one entry has the same compressed key.
    #[error("Duplicate mint quote lookup public key")]
    DuplicatePubkey,
    /// A signature is not a valid BIP-340 signature for this request.
    #[error("Invalid mint quote lookup signature")]
    InvalidSignature,
    /// A lookup record exceeds the TLV format's length limits.
    #[error(transparent)]
    Transcript(#[from] tlv::Error),
}

/// NUT-06 capability and page limits for mint quote lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Settings {
    /// Whether the mint serves the lookup endpoint.
    pub supported: bool,
    /// Maximum number of keys in a request.
    pub max_pubkeys: u16,
    /// Maximum total number of quotes in a page.
    pub max_page_size: u64,
}

impl Settings {
    /// Choose supported limits for the mint's methods and optional NUT-06 array limit.
    ///
    /// Returns `None` if there are no methods or either effective limit is zero.
    pub fn for_methods(
        max_pubkeys: u16,
        max_page_size: u64,
        max_array_length: Option<u64>,
        methods: &[PaymentMethod],
    ) -> Option<Self> {
        let longest = methods.iter().map(|method| method.as_str().len()).max()?;
        let tlv_max =
            tlv::MAX_RECORD_VALUE_LEN.saturating_sub(FIXED_TLV_LEN + longest) / COMPRESSED_KEY_LEN;
        let max_pubkeys = max_pubkeys.min(tlv_max as u16);
        let max_pubkeys = match max_array_length {
            Some(max) if max < u64::from(max_pubkeys) => max as u16,
            _ => max_pubkeys,
        };
        (max_pubkeys > 0 && max_page_size > 0).then_some(Self {
            supported: true,
            max_pubkeys,
            max_page_size,
        })
    }

    /// Validate the request and verify all signatures before handing it to quote lookup.
    ///
    /// The method is the validated payment method from the path. The timestamp is
    /// compared with the mint's time at receipt.
    pub fn verify_request(
        &self,
        body: Value,
        method: &PaymentMethod,
        mint_pubkey: &PublicKey,
        now: u64,
    ) -> Result<VerifiedLookup, Error> {
        let pubkeys = body
            .get("pubkeys")
            .and_then(Value::as_array)
            .ok_or(Error::InvalidRequest)?;
        let max = usize::from(self.max_pubkeys);
        if pubkeys.len() > max {
            return Err(Error::BatchSizeExceeded {
                actual: pubkeys.len(),
                max,
            });
        }

        let timestamp = body
            .get("timestamp")
            .ok_or(Error::MissingTimestamp)?
            .as_u64()
            .ok_or(Error::InvalidTimestamp)?;
        if now.abs_diff(timestamp) > TIMESTAMP_WINDOW {
            return Err(Error::TimestampOutsideWindow);
        }

        let request: PostMintQuotesByPubkeyRequest =
            serde_json::from_value(body).map_err(|_| Error::InvalidRequest)?;
        if request.pubkeys.is_empty() || request.pubkeys.len() != request.pubkey_signatures.len() {
            return Err(Error::InvalidRequest);
        }

        let mut seen = HashSet::with_capacity(request.pubkeys.len());
        let pubkeys = request
            .pubkeys
            .iter()
            .map(|key| {
                let key = PublicKey::from_hex(key).map_err(|_| Error::InvalidPubkey)?;
                if !seen.insert(key.to_bytes()) {
                    return Err(Error::DuplicatePubkey);
                }
                Ok(key)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let signatures = request
            .pubkey_signatures
            .iter()
            .map(|signature| {
                let mut bytes = [0; 64];
                hex::decode_to_slice(signature, &mut bytes).map_err(|_| Error::InvalidSignature)?;
                Signature::from_slice(&bytes).map_err(|_| Error::InvalidSignature)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let record = lookup_record(
            method,
            mint_pubkey,
            timestamp,
            &pubkeys,
            request.only_mintable,
        )?;
        let message = Message::from_digest(lookup_digest(&record));
        for (key, signature) in pubkeys.iter().zip(&signatures) {
            SECP256K1
                .verify_schnorr(signature, &message, &key.x_only_public_key())
                .map_err(|_| Error::InvalidSignature)?;
        }

        Ok(VerifiedLookup {
            pubkeys,
            only_mintable: request.only_mintable,
            limit: request.limit.map_or(self.max_page_size, |limit| {
                limit.get().min(self.max_page_size)
            }),
            cursor: request.cursor,
        })
    }
}

/// Signed request for a page of locked mint quotes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostMintQuotesByPubkeyRequest {
    /// Hex-encoded compressed quote lock keys in signing order.
    pub pubkeys: Vec<String>,
    /// Hex-encoded BIP-340 signatures in the same order as the keys.
    pub pubkey_signatures: Vec<String>,
    /// Unix time in whole seconds.
    pub timestamp: u64,
    /// Restrict results to quotes with an unissued paid amount.
    #[serde(default)]
    pub only_mintable: bool,
    /// Optional positive page size.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_limit"
    )]
    pub limit: Option<NonZeroU64>,
    /// Optional opaque continuation from the mint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

impl PostMintQuotesByPubkeyRequest {
    /// Sign a lookup using the supplied lock keys in order.
    ///
    /// The page limit and cursor may be set after signing.
    pub fn sign(
        method: &PaymentMethod,
        mint_pubkey: &PublicKey,
        timestamp: u64,
        only_mintable: bool,
        signing_keys: &[SecretKey],
    ) -> Result<Self, Error> {
        let pubkeys = signing_keys
            .iter()
            .map(SecretKey::public_key)
            .collect::<Vec<_>>();
        let record = lookup_record(method, mint_pubkey, timestamp, &pubkeys, only_mintable)?;
        let digest = lookup_digest(&record);
        Ok(Self {
            pubkeys: pubkeys.iter().map(ToString::to_string).collect(),
            pubkey_signatures: signing_keys
                .iter()
                .map(|key| sign_digest(key, &digest).to_string())
                .collect(),
            timestamp,
            only_mintable,
            limit: None,
            cursor: None,
        })
    }
}

fn deserialize_limit<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<NonZeroU64>, D::Error> {
    NonZeroU64::deserialize(deserializer).map(Some)
}

/// Page selector produced after the complete lookup request has been verified.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct VerifiedLookup {
    /// Authenticated compressed quote lock keys in request order.
    pub pubkeys: Vec<PublicKey>,
    /// Whether to return only quotes with an unissued paid amount.
    pub only_mintable: bool,
    /// Effective page size after applying the mint's limit.
    pub limit: u64,
    /// Opaque continuation supplied by the wallet, if any.
    pub cursor: Option<String>,
}

/// A page of method-specific mint quote responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostMintQuotesByPubkeyResponse<Q> {
    /// Quotes for the requested method and lock keys.
    pub quotes: Vec<Q>,
    /// The next continuation, or null if the scan is complete.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub next_cursor: Option<String>,
}

fn lookup_record(
    method: &PaymentMethod,
    mint_pubkey: &PublicKey,
    timestamp: u64,
    pubkeys: &[PublicKey],
    only_mintable: bool,
) -> Result<Vec<u8>, tlv::Error> {
    let key_bytes = pubkeys
        .iter()
        .flat_map(PublicKey::to_bytes)
        .collect::<Vec<_>>();
    let mut fields = Vec::new();
    tlv::write_record(&mut fields, 0x01, method.as_str().as_bytes())?;
    tlv::write_record(&mut fields, 0x02, &mint_pubkey.to_bytes())?;
    tlv::write_record(&mut fields, 0x03, &tlv::encode_uint(timestamp))?;
    tlv::write_record(&mut fields, 0x04, &key_bytes)?;
    tlv::write_record(&mut fields, 0x05, &[u8::from(only_mintable)])?;
    let mut record = Vec::new();
    tlv::write_record(&mut record, 0xF2, &fields)?;
    Ok(record)
}

fn lookup_digest(record: &[u8]) -> [u8; 32] {
    tagged_hash(LOOKUP_TAG, sha256::Hash::hash(record).as_ref())
}

#[cfg(test)]
mod tests;
