//! Explicit recovery of locked mint quotes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroU64;
use std::ops::Range;

use cdk_common::mint_quote::MintQuoteResponse;
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub use tokio_util::sync::CancellationToken;
use tracing::instrument;

use super::issue::{apply_accounting_mint_quote_update, mint_quote_response_amount};
use super::{MintQuote, Wallet};
use crate::nuts::nut00::KnownMethod;
use crate::nuts::nutxx::{self, PostMintQuotesByPubkeyRequest, PostMintQuotesByPubkeyResponse};
use crate::nuts::{CurrencyUnit, PaymentMethod, PublicKey, SecretKey};
use crate::{Amount, Error};

const MAX_KEYS: usize = 50;
const MAX_PAGE: u64 = 100;
const MAX_PAGES_PER_BATCH: usize = 1024;
const MAX_SCAN: u64 = 100_000;
pub(crate) const MAX_LOOKUP_PAGE_BYTES: usize = 2 * 1024 * 1024;

/// Method-specific quote lookup response.
pub type QuoteLookupPage = PostMintQuotesByPubkeyResponse<MintQuoteResponse<String>>;

/// Seed derivation to search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuoteKeyDerivation {
    /// CDK's BIP32 quote locking path.
    Nut20,
    /// NUT-13 type 0x04 under the identity used to derive the quote key.
    Nut13(PublicKey),
}

/// One explicit quote recovery scan.
#[derive(Debug, Clone)]
pub struct QuoteRecoveryRequest {
    /// Payment method to query.
    pub method: PaymentMethod,
    /// Half-open range of candidate counters.
    pub counters: Range<u64>,
    /// Derivation and historical identity, if applicable.
    pub derivation: QuoteKeyDerivation,
    /// Optional cap on grouped keys. Use one to query keys individually.
    pub batch_size: Option<NonZeroU64>,
    /// Requested number of quotes per page, clamped to the mint's limit.
    pub page_size: Option<NonZeroU64>,
    /// Select only quotes with paid value still available to issue.
    pub only_mintable: bool,
    /// Import verified quotes into the wallet store.
    pub import: bool,
    /// Optional cancellation signal. A stopped scan reports its first incomplete counter.
    pub cancellation: Option<CancellationToken>,
}

/// Recovered quote details safe to return to callers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveredMintQuote {
    /// Verified ID.
    pub id: String,
    /// Counter of the matching lock key.
    pub counter: u64,
    /// Paid amount in this wallet's unit.
    pub amount_paid: Amount,
    /// Issued amount in this wallet's unit.
    pub amount_issued: Amount,
    /// Timestamp of the reported accounting.
    pub updated_at: u64,
    /// The quote is stored locally with its signing key.
    pub imported: bool,
}

/// Result of inspecting or importing an explicit range.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuoteRecoveryReport {
    /// Inclusive starting counter of this scan.
    pub from_counter: u64,
    /// First counter whose full page traversal is incomplete.
    pub next_counter: u64,
    /// Exclusive requested end counter.
    pub to_counter: u64,
    /// Scope actually used for NUT-13 keys, when selected.
    pub derivation_identity: Option<PublicKey>,
    /// Verified matching quotes in the wallet's unit.
    pub quotes: Vec<RecoveredMintQuote>,
    /// Cause of incomplete traversal. Resume at `next_counter`.
    pub stopped: Option<String>,
}

pub(crate) fn decode_lookup_page(
    method: &PaymentMethod,
    body: &[u8],
    limit: usize,
) -> Result<QuoteLookupPage, Error> {
    let mut body: Value =
        serde_json::from_slice(body).map_err(|_| Error::InvalidMintQuoteLookupPage)?;
    let next_cursor = serde_json::from_value(
        body.get_mut("next_cursor")
            .ok_or(Error::InvalidMintQuoteLookupPage)?
            .take(),
    )
    .map_err(|_| Error::InvalidMintQuoteLookupPage)?;
    let quotes = body
        .get_mut("quotes")
        .and_then(Value::as_array_mut)
        .ok_or(Error::InvalidMintQuoteLookupPage)?;
    if quotes.len() > limit {
        return Err(Error::InvalidMintQuoteLookupPage);
    }
    let quotes = quotes
        .iter_mut()
        .map(|quote| {
            let fields = quote
                .as_object_mut()
                .ok_or(Error::InvalidMintQuoteLookupPage)?;
            if ["pubkey", "amount_paid", "amount_issued", "updated_at"]
                .iter()
                .any(|field| fields.get(*field).is_none_or(Value::is_null))
                || fields
                    .get("method")
                    .is_some_and(|value| value.as_str() != Some(method.as_str()))
            {
                return Err(Error::InvalidMintQuoteLookupPage);
            }
            let quote = match method {
                PaymentMethod::Known(KnownMethod::Bolt11) => {
                    serde_json::from_value(quote.take()).map(MintQuoteResponse::Bolt11)
                }
                PaymentMethod::Known(KnownMethod::Bolt12) => {
                    serde_json::from_value(quote.take()).map(MintQuoteResponse::Bolt12)
                }
                PaymentMethod::Known(KnownMethod::Onchain) => {
                    serde_json::from_value(quote.take()).map(MintQuoteResponse::Onchain)
                }
                PaymentMethod::Custom(_) => {
                    fields
                        .entry("method")
                        .or_insert_with(|| Value::String(method.to_string()));
                    serde_json::from_value(quote.take()).map(|response| MintQuoteResponse::Custom {
                        method: method.clone(),
                        response,
                    })
                }
            };
            quote.map_err(|_| Error::InvalidMintQuoteLookupPage)
        })
        .collect::<Result<_, _>>()?;
    Ok(PostMintQuotesByPubkeyResponse {
        quotes,
        next_cursor,
    })
}

type QuoteKeys = HashMap<PublicKey, (u64, SecretKey)>;

fn lock_and_accounting(
    response: &MintQuoteResponse<String>,
) -> (Option<PublicKey>, Option<CurrencyUnit>, Amount, Amount, u64) {
    match response {
        MintQuoteResponse::Bolt11(r) => (
            r.pubkey,
            r.unit.clone(),
            r.amount_paid,
            r.amount_issued,
            r.updated_at,
        ),
        MintQuoteResponse::Bolt12(r) => (
            Some(r.pubkey),
            Some(r.unit.clone()),
            r.amount_paid,
            r.amount_issued,
            r.updated_at,
        ),
        MintQuoteResponse::Onchain(r) => (
            Some(r.pubkey),
            Some(r.unit.clone()),
            r.amount_paid,
            r.amount_issued,
            r.updated_at,
        ),
        MintQuoteResponse::Custom { response: r, .. } => (
            r.pubkey,
            r.unit.clone(),
            r.amount_paid,
            r.amount_issued,
            r.updated_at,
        ),
    }
}

impl Wallet {
    /// Inspect or import quotes matching an explicit seed range in this wallet's mint and unit.
    /// An interrupted scan can resume at the returned `next_counter` using the same scope.
    #[instrument(skip_all)]
    pub async fn recover_mint_quotes(
        &self,
        mut request: QuoteRecoveryRequest,
    ) -> Result<QuoteRecoveryReport, Error> {
        let start = request.counters.start;
        let end = request.counters.end;
        if start > end
            || end - start > MAX_SCAN
            || matches!(request.derivation, QuoteKeyDerivation::Nut20) && end > 1 << 31
        {
            return Err(Error::Custom(
                "Invalid quote recovery counter range".to_owned(),
            ));
        }
        request.method = PaymentMethod::from(request.method.as_str());
        if !request.method.is_valid_method_name() {
            return Err(Error::InvalidPaymentMethod);
        }
        let cancellation = request
            .cancellation
            .get_or_insert_with(CancellationToken::new)
            .clone();
        let mut report = QuoteRecoveryReport {
            from_counter: start,
            next_counter: start,
            to_counter: end,
            derivation_identity: match request.derivation {
                QuoteKeyDerivation::Nut20 => None,
                QuoteKeyDerivation::Nut13(identity) => Some(identity),
            },
            quotes: Vec::new(),
            stopped: None,
        };
        let info = tokio::select! {
            biased;
            () = cancellation.cancelled() => {
                report.stopped = Some("Quote recovery cancelled".to_owned());
                return Ok(report);
            }
            info = self.fetch_mint_info() => info?.ok_or(Error::MintQuoteLookupUnsupported)?,
        };
        let identity = info.pubkey.ok_or(Error::MintQuoteLookupUnsupported)?;
        let policy = info
            .nuts
            .nutxx
            .filter(|settings| settings.supported)
            .ok_or(Error::MintQuoteLookupUnsupported)?;
        let batch_size = u64::from(policy.max_pubkeys)
            .min(info.max_array_length.unwrap_or(u64::MAX))
            .min(request.batch_size.map_or(MAX_KEYS as u64, NonZeroU64::get))
            .min(MAX_KEYS as u64);
        let page_size = NonZeroU64::new(
            policy
                .max_page_size
                .min(request.page_size.map_or(MAX_PAGE, NonZeroU64::get))
                .min(MAX_PAGE),
        )
        .ok_or(Error::MintQuoteLookupUnsupported)?;
        if batch_size == 0 {
            return Err(Error::MintQuoteLookupUnsupported);
        }
        let mut recovered = BTreeMap::new();
        while report.next_counter < end {
            let from = report.next_counter;
            let to = from.saturating_add(batch_size).min(end);
            let keys = match request.derivation {
                QuoteKeyDerivation::Nut20 => crate::nuts::nut20::derive_quote_locking_keys(
                    &self.seed,
                    from as u32..to as u32,
                )
                .and_then(Iterator::collect)
                .map_err(Error::from),
                QuoteKeyDerivation::Nut13(scope) => (from..to)
                    .map(|counter| {
                        crate::nuts::nut13::derive_v3_quote_lock_key(&self.seed, &scope, counter)
                    })
                    .collect::<Result<_, _>>()
                    .map_err(Error::from),
            };
            let keys = match keys {
                Ok(keys) => keys,
                Err(error) => {
                    report.stopped = Some(error.to_string());
                    break;
                }
            };
            if let Err(error) = self
                .recover_quote_batch(&request, identity, page_size, from, keys, &mut recovered)
                .await
            {
                report.stopped = Some(error.to_string());
                break;
            }
            report.next_counter = to;
        }
        report.quotes = recovered.into_values().collect();
        Ok(report)
    }

    async fn recover_quote_batch(
        &self,
        options: &QuoteRecoveryRequest,
        identity: PublicKey,
        limit: NonZeroU64,
        from: u64,
        keys: Vec<SecretKey>,
        recovered: &mut BTreeMap<String, RecoveredMintQuote>,
    ) -> Result<(), Error> {
        let cancellation = options.cancellation.clone().unwrap_or_default();
        let by_lock: QuoteKeys = (from..)
            .zip(keys.iter())
            .map(|(counter, key)| (key.public_key(), (counter, key.clone())))
            .collect();
        let mut cursor = None;
        let mut cursors = HashSet::new();
        let mut seen = HashSet::new();
        let mut retries = 2;
        for _ in 0..MAX_PAGES_PER_BATCH {
            let mut request = PostMintQuotesByPubkeyRequest::sign(
                &options.method,
                &identity,
                crate::util::unix_time(),
                options.only_mintable,
                &keys,
            )?;
            request.limit = Some(limit);
            request.cursor = cursor.clone();
            let result = tokio::select! {
                biased;
                () = cancellation.cancelled() => {
                    return Err(Error::Custom("Quote recovery cancelled".to_owned()));
                }
                result = tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    self.client.post_mint_quotes_by_pubkey(&options.method, &request),
                ) => result.unwrap_or(Err(Error::Timeout)),
            };
            let page = match result {
                Ok(page) => page,
                Err(error) if retries > 0 => {
                    match error {
                        Error::InvalidMintQuoteLookupCursor if cursor.is_some() => {
                            cursor = None;
                            cursors.clear();
                            seen.clear();
                        }
                        Error::QuoteLookup(nutxx::Error::TimestampOutsideWindow)
                        | Error::Timeout => {}
                        error => return Err(error),
                    }
                    retries -= 1;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if page.quotes.len() > limit.get() as usize
                || page.next_cursor.as_ref().is_some_and(|next| {
                    page.quotes.is_empty()
                        || next.is_empty()
                        || next.len() > 4096
                        || !cursors.insert(next.clone())
                })
            {
                return Err(Error::InvalidMintQuoteLookupPage);
            }
            // Validate the entire page before any quote or counter writes.
            let candidates = page
                .quotes
                .iter()
                .map(|response| {
                    let id = response.quote();
                    let (lock, unit, paid, issued, updated) = lock_and_accounting(response);
                    let (counter, key) = lock
                        .and_then(|lock| by_lock.get(&lock))
                        .ok_or(Error::InvalidMintQuoteLookupPage)?;
                    if response.method() != options.method
                        || paid < issued
                        || options.only_mintable && paid == issued
                        || response.request().is_empty()
                        || id.is_empty()
                        || id.len() > 1024
                        || matches!(id.as_str(), "." | "..")
                        || !id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_.~+=".contains(&b))
                        || !seen.insert(id.clone())
                        || recovered
                            .get(id)
                            .is_some_and(|previous| previous.counter != *counter)
                    {
                        return Err(Error::InvalidMintQuoteLookupPage);
                    }

                    let mut quote = MintQuote::new(
                        id.clone(),
                        self.mint_url.clone(),
                        options.method.clone(),
                        mint_quote_response_amount(response),
                        unit.ok_or(Error::InvalidMintQuoteLookupPage)?,
                        response.request().to_owned(),
                        response.expiry().unwrap_or_default(),
                        Some(key.clone()),
                    );
                    apply_accounting_mint_quote_update(&mut quote, paid, issued, updated);
                    Ok((*counter, quote))
                })
                .collect::<Result<Vec<_>, Error>>()?;

            for (counter, mut quote) in candidates {
                if cancellation.is_cancelled() {
                    return Err(Error::Custom("Quote recovery cancelled".to_owned()));
                }
                if quote.unit != self.unit {
                    continue;
                }
                if options.import {
                    if options.derivation == QuoteKeyDerivation::Nut20 {
                        let namespace = super::DerivationCounterNamespace::Nut20Quote.as_str();
                        let current = self
                            .localstore
                            .increment_derivation_counter(namespace, 0)
                            .await?;
                        let next = counter as u32 + 1;
                        if next > current {
                            self.localstore
                                .reserve_derivation_index(namespace, next - 1)
                                .await?;
                        }
                    }
                    quote = self.save_recovered_quote(quote).await?;
                }
                let summary = RecoveredMintQuote {
                    id: quote.id.clone(),
                    counter,
                    amount_paid: quote.amount_paid,
                    amount_issued: quote.amount_issued,
                    updated_at: quote.updated_at,
                    imported: options.import,
                };
                if !recovered.get(&quote.id).is_some_and(|previous| {
                    previous.updated_at > summary.updated_at
                        || previous.amount_paid > summary.amount_paid
                        || previous.amount_issued > summary.amount_issued
                }) {
                    recovered.insert(quote.id, summary);
                }
            }

            cursor = page.next_cursor;
            if cursor.is_none() {
                return Ok(());
            }
        }
        Err(Error::InvalidMintQuoteLookupPage)
    }

    async fn save_recovered_quote(&self, candidate: MintQuote) -> Result<MintQuote, Error> {
        for _ in 0..3 {
            let snapshot = self.localstore.get_mint_quote(&candidate.id).await?;
            let mut quote = candidate.clone();
            if let Some(existing) = &snapshot {
                if existing.mint_url != candidate.mint_url
                    || existing.unit != candidate.unit
                    || existing.payment_method != candidate.payment_method
                    || existing.request != candidate.request
                    || existing
                        .secret_key
                        .as_ref()
                        .is_some_and(|key| Some(key) != candidate.secret_key.as_ref())
                {
                    return Err(Error::InvalidMintQuoteLookupPage);
                }
                quote = existing.clone();
                quote.secret_key.clone_from(&candidate.secret_key);
                apply_accounting_mint_quote_update(
                    &mut quote,
                    candidate.amount_paid,
                    candidate.amount_issued,
                    candidate.updated_at,
                );
                if &quote == existing {
                    return Ok(quote);
                }
                if existing.used_by_operation.is_some() {
                    return Err(Error::ConcurrentUpdate);
                }
            }
            if self
                .localstore
                .save_recovered_mint_quote(quote.clone(), snapshot.is_some())
                .await?
            {
                return Ok(quote);
            }
        }
        Err(Error::ConcurrentUpdate)
    }
}

#[cfg(test)]
mod tests;
