use std::num::NonZeroUsize;

use bitcoin::base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use bitcoin::hashes::{sha256, Hash, HashEngine};
use cdk_common::database::DynMintDatabase;
use cdk_common::nuts::nutxx::{PostMintQuotesByPubkeyResponse, Settings, VerifiedLookup};
use cdk_common::{MintInfo, PaymentMethod};
use ring::hmac;
use serde_json::Value;
use tokio::sync::Semaphore;
use tracing::instrument;

use super::{Admission, Mint, MintQuoteResponse, QuoteId, CDK_MINT_PRIMARY_NAMESPACE};
use crate::Error;

const MAX_PUBKEYS: u16 = 50;
const MAX_PAGE_SIZE: u64 = 100;
const CURSOR_TTL: u64 = 600;
const CURSOR_NAMESPACE: &str = "quote_lookup";
const CURSOR_KEY: &str = "cursor_key";
const CURSOR_VERSION: u8 = 1;
const HEADER_LEN: usize = 1 + 8 + 32;
const TAG_LEN: usize = 32;
const MAX_ID_LEN: usize = 1024;
const MAX_CURSOR_LEN: usize = (HEADER_LEN + MAX_ID_LEN + TAG_LEN).div_ceil(3) * 4;

pub(super) struct MintQuoteLookup {
    cursor_key: hmac::Key,
    slots: Semaphore,
}

impl MintQuoteLookup {
    pub(super) async fn load(store: &DynMintDatabase) -> Result<Option<Self>, Error> {
        if !store.supports_mint_quote_lookup() {
            return Ok(None);
        }

        let read_key = || store.kv_read(CDK_MINT_PRIMARY_NAMESPACE, CURSOR_NAMESPACE, CURSOR_KEY);
        let key = if let Some(key) = read_key().await? {
            key.try_into().map_err(|_| Error::Internal)?
        } else {
            let mut key = [0u8; 32];
            getrandom::fill(&mut key).map_err(|_| Error::Internal)?;
            let mut tx = store.begin_transaction().await?;
            let inserted = tx
                .kv_write_if_absent(
                    CDK_MINT_PRIMARY_NAMESPACE,
                    CURSOR_NAMESPACE,
                    CURSOR_KEY,
                    &key,
                )
                .await?;
            tx.commit().await?;
            if inserted {
                key
            } else {
                read_key()
                    .await?
                    .ok_or(Error::Internal)?
                    .try_into()
                    .map_err(|_| Error::Internal)?
            }
        };
        Ok(Some(Self::new(&key)))
    }

    fn new(key: &[u8; 32]) -> Self {
        Self {
            cursor_key: hmac::Key::new(hmac::HMAC_SHA256, key),
            slots: Semaphore::new(2),
        }
    }

    pub(super) fn settings(info: &MintInfo) -> Option<Settings> {
        info.pubkey?;
        let methods = info
            .nuts
            .nut04
            .methods
            .iter()
            .map(|rail| rail.method.clone())
            .collect::<Vec<_>>();
        Settings::for_methods(MAX_PUBKEYS, MAX_PAGE_SIZE, info.max_array_length, &methods)
    }

    fn encode(&self, scope: &[u8; 32], id: &str, now: u64) -> Result<String, Error> {
        if id.len() > MAX_ID_LEN {
            return Err(Error::Internal);
        }
        let mut payload = Vec::with_capacity(HEADER_LEN + id.len() + TAG_LEN);
        payload.push(CURSOR_VERSION);
        payload.extend_from_slice(&now.saturating_add(CURSOR_TTL).to_be_bytes());
        payload.extend_from_slice(scope);
        payload.extend_from_slice(id.as_bytes());
        let tag = hmac::sign(&self.cursor_key, &payload);
        payload.extend_from_slice(tag.as_ref());
        Ok(URL_SAFE_NO_PAD.encode(payload))
    }

    fn decode(&self, scope: &[u8; 32], cursor: &str, now: u64) -> Result<String, Error> {
        let invalid = Error::InvalidMintQuoteLookupCursor;
        if cursor.len() > MAX_CURSOR_LEN {
            return Err(invalid);
        }
        let bytes = URL_SAFE_NO_PAD
            .decode(cursor)
            .map_err(|_| Error::InvalidMintQuoteLookupCursor)?;
        if !(HEADER_LEN + TAG_LEN + 1..=HEADER_LEN + TAG_LEN + MAX_ID_LEN).contains(&bytes.len()) {
            return Err(invalid);
        }
        let (payload, tag) = bytes.split_at(bytes.len() - TAG_LEN);
        hmac::verify(&self.cursor_key, payload, tag)
            .map_err(|_| Error::InvalidMintQuoteLookupCursor)?;
        let expiry = u64::from_be_bytes(payload[1..9].try_into()?);
        if payload[0] != CURSOR_VERSION || &payload[9..HEADER_LEN] != scope || now >= expiry {
            return Err(invalid);
        }
        String::from_utf8(payload[HEADER_LEN..].to_vec())
            .map_err(|_| Error::InvalidMintQuoteLookupCursor)
    }
}

fn scope(method: &PaymentMethod, request: &VerifiedLookup) -> [u8; 32] {
    let mut engine = sha256::Hash::engine();
    engine.input(method.as_str().as_bytes());
    engine.input(&[0, u8::from(request.only_mintable)]);
    for key in &request.pubkeys {
        engine.input(&key.to_bytes());
    }
    sha256::Hash::from_engine(engine).to_byte_array()
}

impl Mint {
    /// Verify a quote lookup and return a page of stored quotes for one payment method.
    ///
    /// `received_at` is the mint's Unix time in seconds when it received the request.
    #[instrument(skip_all)]
    pub async fn lookup_mint_quotes(
        &self,
        method: &PaymentMethod,
        payload: Value,
        received_at: u64,
    ) -> Result<PostMintQuotesByPubkeyResponse<MintQuoteResponse<QuoteId>>, Error> {
        let lookup = self
            .quote_lookup
            .as_ref()
            .ok_or(Error::UnsupportedPaymentMethod)?;
        let _slot = lookup.slots.try_acquire().map_err(|_| Error::Busy)?;
        let info = self.mint_info().await?;
        let settings = info.nuts.nutxx.ok_or(Error::UnsupportedPaymentMethod)?;
        let mint_pubkey = info.pubkey.ok_or(Error::PubkeyRequired)?;
        if !info
            .nuts
            .nut04
            .methods
            .iter()
            .any(|rail| &rail.method == method)
        {
            return Err(Error::UnsupportedPaymentMethod);
        }
        let requested_method = method.clone();
        let request = self
            .work_pool
            .run(Admission::Bounded, move || {
                settings.verify_request(payload, &requested_method, &mint_pubkey, received_at)
            })
            .await??;
        let scope = scope(method, &request);
        let after = request
            .cursor
            .as_deref()
            .map(|cursor| lookup.decode(&scope, cursor, received_at))
            .transpose()?;
        let page_size = usize::try_from(request.limit)
            .ok()
            .and_then(NonZeroUsize::new)
            .ok_or(Error::Internal)?;
        let page = self
            .localstore
            .lookup_mint_quotes(
                method,
                &request.pubkeys,
                request.only_mintable,
                after.as_deref(),
                page_size,
            )
            .await?;
        let next_cursor = page
            .next_id
            .as_deref()
            .map(|id| lookup.encode(&scope, id, received_at))
            .transpose()?;
        Ok(PostMintQuotesByPubkeyResponse {
            quotes: page.quotes,
            next_cursor,
        })
    }
}

#[cfg(test)]
mod tests;
