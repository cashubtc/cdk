//! Issue (Mint) module for the wallet.
//!
//! This module provides functionality for minting new proofs via Bolt11, Bolt12, and Custom methods.

use std::collections::HashMap;

pub(crate) mod saga;

#[cfg(test)]
mod status_tests;

use cdk_common::nut00::KnownMethod;
use cdk_common::nut04::MintMethodOptions;
use cdk_common::{MintQuoteRequest, MintQuoteResponse, PaymentMethod};
pub(crate) use saga::MintSaga;
use tracing::instrument;

use crate::amount::SplitTarget;
use crate::nuts::{
    BatchCheckMintQuoteRequest, MintInfo, Proofs, PublicKey, SecretKey, SpendingConditions,
};
use crate::util::unix_time;
use crate::wallet::recovery::RecoveryAction;
use crate::wallet::{DerivationCounterNamespace, MintQuote, MintQuoteState};
use crate::{Amount, Error, Wallet};

/// Keep automatic batches bounded when a mint advertises NUT-29 without a
/// `max_batch_size`.
const DEFAULT_BATCH_SIZE: usize = 100;

/// Exclusive counter range searched for NUT-13 type `0x04` quote lock keys.
///
/// Unlike BIP32 non-hardened derivation, type `0x04` encodes the full `u32`
/// counter without a 31-bit cap.
fn v3_quote_lock_search_range(key_search_limit: u32) -> std::ops::Range<u32> {
    0..key_search_limit
}

/// Exclusive counter range searched for legacy NUT-20 BIP32 quote lock keys.
fn bip32_quote_lock_search_range(key_search_limit: u32) -> std::ops::Range<u32> {
    0..key_search_limit.min(1 << 31)
}

fn automatic_batch_size(
    settings: &cdk_common::nut29::Settings,
    payment_method: &PaymentMethod,
) -> Option<usize> {
    if settings.is_empty() {
        return None;
    }

    if let Some(methods) = &settings.methods {
        if !methods
            .iter()
            .any(|method| method == payment_method.as_str())
        {
            return None;
        }
    }

    let max_batch_size = settings
        .max_batch_size
        .and_then(|size| usize::try_from(size).ok())
        .unwrap_or(DEFAULT_BATCH_SIZE);

    (max_batch_size >= 2).then_some(max_batch_size)
}

fn validate_mint_quote_response_id(
    quote_id: &str,
    response: &MintQuoteResponse<String>,
) -> Result<(), Error> {
    if response.quote() != quote_id {
        return Err(Error::InvalidMintResponse(format!(
            "Quote ID mismatch: expected {quote_id}, received {}",
            response.quote()
        )));
    }
    Ok(())
}

pub(crate) fn apply_mint_quote_response(
    quote: &mut MintQuote,
    response: &MintQuoteResponse<String>,
) -> bool {
    match response {
        MintQuoteResponse::Bolt11(response) => {
            let state =
                if response.amount_paid > Amount::ZERO || response.amount_issued > Amount::ZERO {
                    match cdk_common::mint_quote::quote_state_from_amounts(
                        response.amount_paid,
                        response.amount_issued,
                    ) {
                        Ok(state) => state,
                        Err(err) => {
                            tracing::debug!("Ignoring invalid mint quote accounting: {}", err);
                            return false;
                        }
                    }
                } else {
                    response.state
                };
            let (amount_paid, amount_issued) = match state {
                MintQuoteState::Paid => {
                    let amount_paid = if response.amount_paid > Amount::ZERO {
                        response.amount_paid
                    } else {
                        response.amount.unwrap_or_default()
                    };
                    (amount_paid, response.amount_issued)
                }
                MintQuoteState::Issued => {
                    let amount = response.amount.unwrap_or_default();
                    let amount_paid = if response.amount_paid > Amount::ZERO {
                        response.amount_paid
                    } else {
                        amount
                    };
                    let amount_issued = if response.amount_issued > Amount::ZERO {
                        response.amount_issued
                    } else {
                        amount
                    };
                    (amount_paid, amount_issued)
                }
                MintQuoteState::Unpaid => (response.amount_paid, response.amount_issued),
            };

            if is_stale_mint_quote_update(quote, response.updated_at, amount_paid, amount_issued) {
                return false;
            }

            quote.state = state;
            quote.amount_paid = amount_paid;
            quote.amount_issued = amount_issued;
            quote.updated_at = quote.updated_at.max(response.updated_at);
            true
        }
        MintQuoteResponse::Bolt12(response) => apply_accounting_mint_quote_update(
            quote,
            response.amount_paid,
            response.amount_issued,
            response.updated_at,
        ),
        MintQuoteResponse::Onchain(response) => apply_accounting_mint_quote_update(
            quote,
            response.amount_paid,
            response.amount_issued,
            response.updated_at,
        ),
        MintQuoteResponse::Custom { response, .. } => apply_accounting_mint_quote_update(
            quote,
            response.amount_paid,
            response.amount_issued,
            response.updated_at,
        ),
    }
}

pub(crate) fn apply_accounting_mint_quote_update(
    quote: &mut MintQuote,
    amount_paid: Amount,
    amount_issued: Amount,
    updated_at: u64,
) -> bool {
    if amount_issued > amount_paid {
        tracing::debug!(
            "Ignoring invalid mint quote accounting: amount_issued {} exceeds amount_paid {}",
            amount_issued,
            amount_paid
        );
        return false;
    }

    if is_stale_mint_quote_update(quote, updated_at, amount_paid, amount_issued) {
        return false;
    }

    quote.amount_paid = amount_paid;
    quote.amount_issued = amount_issued;
    quote.updated_at = quote.updated_at.max(updated_at);
    quote.update_state_from_amounts();
    true
}

fn is_stale_mint_quote_update(
    quote: &MintQuote,
    updated_at: u64,
    amount_paid: Amount,
    amount_issued: Amount,
) -> bool {
    updated_at < quote.updated_at
        || amount_paid < quote.amount_paid
        || amount_issued < quote.amount_issued
}

fn local_mint_quote_amount(method: &PaymentMethod, amount: Option<Amount>) -> Option<Amount> {
    match method {
        PaymentMethod::Known(KnownMethod::Onchain) => None,
        _ => amount,
    }
}

fn mint_quote_response_amount(response: &MintQuoteResponse<String>) -> Option<Amount> {
    match response {
        MintQuoteResponse::Bolt11(r) => r.amount,
        MintQuoteResponse::Bolt12(r) => r.amount,
        MintQuoteResponse::Custom { response: r, .. } => r.amount,
        MintQuoteResponse::Onchain(_) => None,
    }
}

impl Wallet {
    /// Derive the lock key for a new mint quote
    ///
    /// CDK uses NUT-13 type `0x04` with a per-identity quote counter when
    /// the mint publishes a NUT-06 pubkey. Otherwise it uses NUT-20 BIP32.
    ///
    /// Takes the mint info the caller already loaded, so a failed metadata
    /// lookup can never be mistaken for a mint without a pubkey.
    async fn next_mint_quote_signing_key(&self, mint_info: &MintInfo) -> Result<SecretKey, Error> {
        match mint_info.pubkey {
            Some(mint_pubkey) => {
                let counter = self
                    .reserve_derivation_index(DerivationCounterNamespace::QuoteLock(mint_pubkey), 0)
                    .await?;
                Ok(crate::nuts::nut13::derive_v3_quote_lock_key(
                    &self.seed,
                    &mint_pubkey,
                    counter,
                )?)
            }
            None => {
                let counter = self
                    .reserve_derivation_index(DerivationCounterNamespace::Nut20Quote, 0)
                    .await?;
                Ok(crate::nuts::nut20::derive_quote_locking_key(
                    &self.seed, counter,
                )?)
            }
        }
    }

    /// Resolve the NUT-20 signing key for a mint quote
    ///
    /// Re-derives the key for explicitly marked NpubCash quotes. For all other
    /// quotes, returns the stored key without modifying wallet state.
    pub(crate) async fn mint_quote_signing_key(
        &self,
        quote: &MintQuote,
    ) -> Result<Option<SecretKey>, Error> {
        #[cfg(feature = "npubcash")]
        if let Some(key) = self.npubcash_quote_key(&quote.id).await? {
            return Ok(Some(self.npubcash_quote_secret_key(key)?));
        }

        Ok(quote.secret_key.clone())
    }

    /// Create a mint quote for the given payment method and amount
    #[instrument(skip(self, method, extra))]
    pub async fn mint_quote(
        &self,
        method: PaymentMethod,
        amount: Option<Amount>,
        description: Option<String>,
        extra: Option<String>,
    ) -> Result<MintQuote, Error> {
        let quote = self
            .request_mint_quote(method, amount, description, extra)
            .await?;

        self.localstore.add_mint_quote(quote.clone()).await?;

        Ok(quote)
    }

    /// Request a mint quote without persisting it to the wallet database.
    pub(crate) async fn request_mint_quote(
        &self,
        method: PaymentMethod,
        amount: Option<Amount>,
        description: Option<String>,
        extra: Option<String>,
    ) -> Result<MintQuote, Error> {
        let mint_info = self.load_mint_info().await?;
        let mint_url = self.mint_url.clone();
        let unit = self.unit.clone();

        // Check settings and description support
        if description.is_some() {
            let settings = mint_info
                .nuts
                .nut04
                .get_settings(&unit, &method)
                .ok_or(Error::UnsupportedUnit)?;

            let description_supported = match (&method, settings.options) {
                (
                    PaymentMethod::Known(KnownMethod::Bolt11),
                    Some(MintMethodOptions::Bolt11 { description }),
                )
                | (
                    PaymentMethod::Known(KnownMethod::Bolt12),
                    Some(MintMethodOptions::Bolt12 { description }),
                ) => description,
                _ => false,
            };

            if !description_supported {
                return Err(Error::InvoiceDescriptionUnsupported);
            }
        }

        self.keysets(Default::default()).await?;

        let secret_key = self.next_mint_quote_signing_key(&mint_info).await?;

        let request = match &method {
            PaymentMethod::Known(KnownMethod::Bolt11) => {
                let amount = amount.ok_or(Error::AmountUndefined)?;
                MintQuoteRequest::Bolt11(cdk_common::nut23::MintQuoteBolt11Request {
                    amount,
                    unit: unit.clone(),
                    description,
                    pubkey: Some(secret_key.public_key()),
                })
            }
            PaymentMethod::Known(KnownMethod::Bolt12) => {
                MintQuoteRequest::Bolt12(cdk_common::nut25::MintQuoteBolt12Request {
                    amount,
                    unit: unit.clone(),
                    description,
                    pubkey: secret_key.public_key(),
                })
            }
            PaymentMethod::Custom(_) => {
                let amount = amount.ok_or(Error::AmountUndefined)?;
                MintQuoteRequest::Custom {
                    method: method.clone(),
                    request: cdk_common::nuts::MintQuoteCustomRequest {
                        amount: Some(amount),
                        unit: unit.clone(),
                        description,
                        pubkey: Some(secret_key.public_key()),
                        extra: serde_json::from_str(extra.as_deref().unwrap_or("{}"))?,
                    },
                }
            }
            PaymentMethod::Known(KnownMethod::Onchain) => {
                MintQuoteRequest::Onchain(cdk_common::nuts::nut30::MintQuoteOnchainRequest {
                    unit: unit.clone(),
                    pubkey: secret_key.public_key(),
                })
            }
        };

        let response: MintQuoteResponse<String> = self.client.post_mint_quote(request).await?;
        let quote_id = response.quote().to_string();
        let request_str = response.request().to_string();
        let expiry = response.expiry();

        let mut quote = MintQuote::new(
            quote_id,
            mint_url,
            method.clone(),
            local_mint_quote_amount(&method, amount),
            unit,
            request_str,
            expiry.unwrap_or(0),
            Some(secret_key),
        );
        quote.lock_key_mint_pubkey = mint_info.pubkey;
        apply_mint_quote_response(&mut quote, &response);

        Ok(quote)
    }

    /// Checks the state of a mint quote with the mint
    async fn check_state(&self, mint_quote: &mut MintQuote) -> Result<(), Error> {
        let mint_quote_response: MintQuoteResponse<String> = self
            .client
            .get_mint_quote_status(mint_quote.payment_method.clone(), &mint_quote.id)
            .await?;
        validate_mint_quote_response_id(&mint_quote.id, &mint_quote_response)?;
        apply_mint_quote_response(mint_quote, &mint_quote_response);

        Ok(())
    }

    /// This method:
    /// 1. Fetches the current quote state from the mint
    /// 2. If there's an in-progress saga for this quote, attempts to complete it
    /// 3. Persists the current accounting without overwriting recovery changes
    /// 4. Returns the persisted quote
    #[instrument(skip_all)]
    async fn inner_check_mint_quote_status(
        &self,
        mut mint_quote: MintQuote,
    ) -> Result<MintQuote, Error> {
        let quote_id = mint_quote.id.clone();
        // Validate the response before recovery can change local state. Apply it
        // below to the latest snapshot so recovery accounting is not overwritten.
        let response = self
            .client
            .get_mint_quote_status(mint_quote.payment_method.clone(), &quote_id)
            .await?;
        validate_mint_quote_response_id(&quote_id, &response)?;

        // Reload after the network await so concurrent status checks or
        // reservations do not cause stale-version writes.
        mint_quote = self
            .localstore
            .get_mint_quote(&quote_id)
            .await?
            .ok_or(Error::UnknownQuote)?;

        // Check if there's an in-progress saga for this quote
        if let Some(ref operation_id_str) = mint_quote.used_by_operation {
            if let Ok(operation_id) = uuid::Uuid::parse_str(operation_id_str) {
                match self.localstore.get_saga(&operation_id).await {
                    Ok(Some(saga)) => {
                        // Saga exists - try to complete it (like recovery does)
                        tracing::info!(
                            "Mint quote {} has in-progress saga {}, attempting to complete",
                            quote_id,
                            operation_id
                        );

                        let recovery_action = self.resume_issue_saga(&saga).await?;

                        // Compensation makes the quote available for a later mint.
                        if recovery_action == RecoveryAction::Compensated {
                            tracing::info!(
                                "Saga {} was compensated for quote {}",
                                operation_id,
                                quote_id
                            );
                        }
                    }
                    Ok(None) => {
                        // Orphaned reservation - release it
                        tracing::warn!(
                            "Mint quote {} has orphaned reservation for operation {}, releasing",
                            quote_id,
                            operation_id
                        );
                        if let Err(e) = self.localstore.release_mint_quote(&operation_id).await {
                            tracing::warn!("Failed to release orphaned mint quote: {}", e);
                        }
                    }
                    Err(e) => {
                        tracing::warn!("Failed to check saga for mint quote {}: {}", quote_id, e);
                        return Err(Error::Database(e));
                    }
                }
                // Recovery and reservation release may change accounting, version,
                // or ownership. Never write the pre-recovery snapshot back.
                mint_quote = self
                    .localstore
                    .get_mint_quote(&quote_id)
                    .await?
                    .ok_or(Error::UnknownQuote)?;
            }
        }

        apply_mint_quote_response(&mut mint_quote, &response);
        self.localstore.add_mint_quote(mint_quote).await?;
        self.localstore
            .get_mint_quote(&quote_id)
            .await?
            .ok_or(Error::UnknownQuote)
    }

    /// Refresh the accounting of a mint quote reserved by `operation_id`
    ///
    /// Applies the mint's current quote state without resuming sagas or
    /// releasing reservations, so a saga can refresh a quote it reserved
    /// before the saga itself is persisted. Fails if the quote is no longer
    /// reserved by `operation_id`.
    #[instrument(skip_all)]
    pub(crate) async fn refresh_reserved_mint_quote_accounting(
        &self,
        quote_id: &str,
        operation_id: &uuid::Uuid,
    ) -> Result<MintQuote, Error> {
        let operation = operation_id.to_string();
        let payment_method = self
            .localstore
            .get_mint_quote(quote_id)
            .await?
            .ok_or(Error::UnknownQuote)?
            .payment_method;
        let response = self
            .client
            .get_mint_quote_status(payment_method, quote_id)
            .await?;
        validate_mint_quote_response_id(quote_id, &response)?;
        // Reload after the network await so we validate ownership against the
        // latest persisted snapshot and carry its current optimistic-lock version.
        let mut mint_quote = self
            .localstore
            .get_mint_quote(quote_id)
            .await?
            .ok_or(Error::UnknownQuote)?;
        if mint_quote.used_by_operation.as_deref() != Some(operation.as_str()) {
            return Err(Error::ConcurrentUpdate);
        }

        apply_mint_quote_response(&mut mint_quote, &response);
        self.localstore.add_mint_quote(mint_quote).await?;
        let mint_quote = self
            .localstore
            .get_mint_quote(quote_id)
            .await?
            .ok_or(Error::UnknownQuote)?;
        match mint_quote.used_by_operation.as_deref() == Some(operation.as_str()) {
            true => Ok(mint_quote),
            false => Err(Error::ConcurrentUpdate),
        }
    }

    /// Check the status of a single mint quote from the mint.
    ///
    /// Calls `GET /v1/mint/quote/{method}/{quote_id}` per NUT-04.
    /// Updates local store with current state from mint.
    /// Returns the persisted quote, including its database version and ownership.
    /// Rejects a mismatched response quote ID before changing local state.
    /// If there was a crashed mid-mint (pending saga), attempts to complete it.
    /// Does NOT mint tokens directly - use mint() for that.
    ///
    /// **Note:** The mint quote must be known to the wallet (stored locally) for this
    /// function to work. If the quote is not stored locally, use `fetch_mint_quote`
    /// instead.
    #[instrument(skip(self, quote_id))]
    pub async fn check_mint_quote_status(&self, quote_id: &str) -> Result<MintQuote, Error> {
        let mint_quote = self
            .localstore
            .get_mint_quote(quote_id)
            .await?
            .ok_or(Error::UnknownQuote)?;

        let mint_quote = self.inner_check_mint_quote_status(mint_quote).await?;

        Ok(mint_quote)
    }

    /// Check a mint quote status (alias for `check_mint_quote_status`)
    #[instrument(skip(self, quote_id))]
    pub async fn check_mint_quote(&self, quote_id: &str) -> Result<MintQuote, Error> {
        self.check_mint_quote_status(quote_id).await
    }

    /// Check all unissued mint quote states from the mint.
    ///
    /// Calls `GET /v1/mint/quote/{method}/{quote_id}` per NUT-04 for each quote.
    /// Updates local store with current state from mint for each quote.
    /// If there was a crashed mid-mint (pending saga), attempts to complete it.
    /// Does NOT mint tokens directly - use mint() or mint_unissued_quotes() for that.
    #[instrument(skip(self))]
    pub async fn check_all_mint_quotes(&self) -> Result<Vec<MintQuote>, Error> {
        let mint_quotes = self.localstore.get_unissued_mint_quotes().await?;
        let mut updated_quotes = Vec::new();

        for mint_quote in mint_quotes {
            if mint_quote.mint_url != self.mint_url || mint_quote.unit != self.unit {
                continue;
            }

            match self.inner_check_mint_quote_status(mint_quote).await {
                Ok(q) => updated_quotes.push(q),
                Err(err) => {
                    tracing::warn!("Could not check quote state: {}", err);
                    continue;
                }
            }
        }
        Ok(updated_quotes)
    }

    /// Refresh states and mint all unissued quotes that have mintable amounts.
    /// Uses NUT-29 batch quote checks and batch minting automatically when the
    /// mint advertises support for the quotes' payment method.
    /// Returns the total amount minted across all quotes.
    ///
    /// # Privacy
    ///
    /// This method retrieves all unissued mint quotes from the local store and
    /// checks their state with the mint. This has a negative privacy effect of
    /// linking all these quotes to a single wallet session.
    #[instrument(skip(self))]
    pub async fn mint_unissued_quotes(&self) -> Result<Amount, Error> {
        let mint_quotes = self.get_unissued_mint_quotes().await?;
        self.mint_given_unissued_quotes(mint_quotes).await
    }

    /// Mint the mintable quotes among a pre-filtered set of unissued quotes.
    ///
    /// Refreshes each quote's state with the mint and mints whatever is
    /// mintable, using NUT-29 batch quote checks and batch minting when the
    /// mint advertises support for the quotes' payment method. Returns the
    /// total amount minted across the given quotes.
    ///
    /// The caller is responsible for the selection of quotes; this is used by
    /// flows that must only touch a known subset of quotes (e.g. claiming
    /// NpubCash quotes without sweeping unrelated deposits).
    #[instrument(skip(self, mint_quotes))]
    pub(crate) async fn mint_given_unissued_quotes(
        &self,
        mint_quotes: Vec<MintQuote>,
    ) -> Result<Amount, Error> {
        let mut total_amount = Amount::ZERO;
        let batch_settings = self
            .load_mint_info()
            .await
            .map(|info| info.nuts.nut29)
            .inspect_err(|err| {
                tracing::warn!(
                    "Could not load mint info for automatic batch minting; using individual requests: {}",
                    err
                );
            })
            .ok();
        let mut batch_groups: HashMap<PaymentMethod, Vec<MintQuote>> = HashMap::new();

        for mint_quote in mint_quotes {
            // A reservation indicates an interrupted operation. Keep it on the
            // individual path so inner_check_mint_quote_status can resume its
            // existing saga rather than placing the quote in a new batch.
            let batch_size = batch_settings
                .as_ref()
                .and_then(|settings| automatic_batch_size(settings, &mint_quote.payment_method));
            if mint_quote.used_by_operation.is_none() && batch_size.is_some() {
                batch_groups
                    .entry(mint_quote.payment_method.clone())
                    .or_default()
                    .push(mint_quote);
            } else {
                total_amount = total_amount
                    .checked_add(self.refresh_and_mint_quote(mint_quote).await?)
                    .ok_or(Error::AmountOverflow)?;
            }
        }

        for (payment_method, quotes) in batch_groups {
            let batch_size = batch_settings
                .as_ref()
                .and_then(|settings| automatic_batch_size(settings, &payment_method))
                .unwrap_or(1);

            for chunk in quotes.chunks(batch_size) {
                if chunk.len() < 2 {
                    total_amount = total_amount
                        .checked_add(self.refresh_and_mint_quote(chunk[0].clone()).await?)
                        .ok_or(Error::AmountOverflow)?;
                    continue;
                }

                let quote_ids = chunk
                    .iter()
                    .map(|quote| quote.id.as_str())
                    .collect::<Vec<_>>();
                let refreshed = match self.batch_check_mint_quote_status(&quote_ids).await {
                    Ok(quotes) => quotes,
                    Err(err) => {
                        // Status checks are read-only, so falling back to
                        // individual requests is safe.
                        tracing::warn!(
                            "Could not batch check {} mint quotes: {}; using individual requests",
                            chunk.len(),
                            err
                        );
                        for quote in chunk {
                            total_amount = total_amount
                                .checked_add(self.refresh_and_mint_quote(quote.clone()).await?)
                                .ok_or(Error::AmountOverflow)?;
                        }
                        continue;
                    }
                };

                let mintable = refreshed
                    .into_iter()
                    .filter(|quote| quote.amount_mintable() > Amount::ZERO)
                    .collect::<Vec<_>>();

                if mintable.len() < 2 {
                    for quote in mintable {
                        total_amount = total_amount
                            .checked_add(self.mint_refreshed_quote(quote).await?)
                            .ok_or(Error::AmountOverflow)?;
                    }
                    continue;
                }

                let previous_amounts = mintable
                    .iter()
                    .map(|quote| (quote.id.clone(), quote.amount_issued))
                    .collect::<HashMap<_, _>>();
                let mintable_ids = mintable
                    .iter()
                    .map(|quote| quote.id.as_str())
                    .collect::<Vec<_>>();

                if let Err(err) = self
                    .batch_mint(&mintable_ids, SplitTarget::default(), None, None)
                    .await
                {
                    if matches!(err, Error::BatchSizeExceeded { .. }) {
                        // The mint rejected the request while validating it,
                        // so nothing was written — e.g. it enforces a smaller
                        // batch limit than its NUT-29 settings advertise.
                        // Retrying as individual mint requests is safe.
                        tracing::warn!(
                            "Batch mint of {} quotes rejected ({}); using individual requests",
                            mintable.len(),
                            err
                        );
                        for quote in mintable {
                            total_amount = total_amount
                                .checked_add(self.mint_refreshed_quote(quote).await?)
                                .ok_or(Error::AmountOverflow)?;
                        }
                        continue;
                    }

                    // Do not retry an ambiguous write as individual mint
                    // requests. The persisted batch saga owns recovery.
                    tracing::warn!("Could not batch mint quotes: {}", err);
                    continue;
                }

                for quote in mintable {
                    let Some(updated_quote) = self.localstore.get_mint_quote(&quote.id).await?
                    else {
                        continue;
                    };
                    let previous = previous_amounts.get(&quote.id).copied().unwrap_or_default();
                    total_amount = total_amount
                        .checked_add(
                            updated_quote
                                .amount_issued
                                .checked_sub(previous)
                                .unwrap_or_default(),
                        )
                        .ok_or(Error::AmountOverflow)?;
                }
            }
        }

        Ok(total_amount)
    }

    async fn refresh_and_mint_quote(&self, mint_quote: MintQuote) -> Result<Amount, Error> {
        let mint_quote = match self.inner_check_mint_quote_status(mint_quote).await {
            Ok(quote) => quote,
            Err(err) => {
                tracing::warn!("Could not check quote state: {}", err);
                return Ok(Amount::ZERO);
            }
        };

        self.mint_refreshed_quote(mint_quote).await
    }

    async fn mint_refreshed_quote(&self, mint_quote: MintQuote) -> Result<Amount, Error> {
        let current_amount_issued = mint_quote.amount_issued;

        if mint_quote.amount_mintable() > Amount::ZERO {
            if let Err(err) = self
                .mint(&mint_quote.id, SplitTarget::default(), None)
                .await
            {
                tracing::warn!("Could not mint quote {}: {}", mint_quote.id, err);
                return Ok(Amount::ZERO);
            }
        }

        let Some(updated_quote) = self.localstore.get_mint_quote(&mint_quote.id).await? else {
            return Ok(Amount::ZERO);
        };

        Ok(updated_quote
            .amount_issued
            .checked_sub(current_amount_issued)
            .unwrap_or_default())
    }

    /// Get active mint quotes
    /// Returns mint quotes that are not expired and not yet issued.
    #[instrument(skip(self))]
    pub async fn get_active_mint_quotes(&self) -> Result<Vec<MintQuote>, Error> {
        let mut mint_quotes = self.localstore.get_mint_quotes().await?;
        let unix_time = unix_time();
        mint_quotes.retain(|quote| {
            quote.mint_url == self.mint_url
                && quote.unit == self.unit
                && quote.state != MintQuoteState::Issued
                && quote.expiry > unix_time
        });
        Ok(mint_quotes)
    }

    /// Get unissued mint quotes
    /// Returns bolt11 quotes where nothing has been issued yet (amount_issued = 0) and all quotes
    /// of other payment methods (bolt12, onchain, custom), which can be paid more than once.
    /// Includes unpaid bolt11 quotes to allow checking with the mint if they've been paid (wallet state may be outdated).
    /// Filters out quotes from other mints and units. Does not filter by expiry time to allow
    /// checking with the mint if expired quotes can still be minted.
    #[instrument(skip(self))]
    pub async fn get_unissued_mint_quotes(&self) -> Result<Vec<MintQuote>, Error> {
        let mut pending_quotes = self.localstore.get_unissued_mint_quotes().await?;
        pending_quotes.retain(|quote| quote.mint_url == self.mint_url && quote.unit == self.unit);
        Ok(pending_quotes)
    }

    /// Mint
    #[instrument(skip(self))]
    pub async fn mint(
        &self,
        quote_id: &str,
        amount_split_target: SplitTarget,
        spending_conditions: Option<SpendingConditions>,
    ) -> Result<Proofs, Error> {
        self.retry_on_inactive_keyset(|| async {
            let saga = MintSaga::new(self);
            let saga = saga
                .prepare(
                    quote_id,
                    amount_split_target.clone(),
                    spending_conditions.clone(),
                )
                .await?;
            let saga = saga.execute().await?;
            Ok(saga.into_proofs())
        })
        .await
    }

    /// Mint tokens for a quote (alias for `mint`)
    #[instrument(skip(self))]
    pub async fn mint_unified(
        &self,
        quote_id: &str,
        amount_split_target: SplitTarget,
        spending_conditions: Option<SpendingConditions>,
    ) -> Result<Proofs, Error> {
        self.mint(quote_id, amount_split_target, spending_conditions)
            .await
    }

    /// Fetch a mint quote from the mint and store it locally
    ///
    /// This method contacts the mint to get the current state of a quote,
    /// creates or updates the quote in local storage, and returns the stored quote.
    ///
    /// Works with all payment methods (Bolt11, Bolt12, and custom payment methods).
    ///
    /// A quote not created by this wallet instance, such as one fetched after
    /// restoring from seed, is stored without its NUT-20 signing key. Use
    /// [`Self::fetch_mint_quote_with_key_search`] to recover that key.
    ///
    /// # Arguments
    /// * `quote_id` - The ID of the quote to fetch
    /// * `payment_method` - The payment method for the quote. Required if the quote
    ///   is not already stored locally. If the quote exists locally, the stored
    ///   payment method will be used and this parameter is ignored.
    ///
    /// # Errors
    /// Returns `Error::PaymentMethodRequired` if the quote is not found locally
    /// and no payment method is provided.
    /// Returns `Error::InvalidMintResponse` if the response quote ID does not match.
    #[instrument(skip(self, quote_id))]
    pub async fn fetch_mint_quote(
        &self,
        quote_id: &str,
        payment_method: Option<PaymentMethod>,
    ) -> Result<MintQuote, Error> {
        self.fetch_mint_quote_with_key_search(quote_id, payment_method, 0)
            .await
    }

    /// Fetch a mint quote and try to recover its locking signing key from the seed.
    ///
    /// Use this after restoring a wallet from seed to claim a quote whose ID is
    /// known but whose signing key was lost with the old database. Plain
    /// [`Self::fetch_mint_quote`] never searches.
    ///
    /// The mint reports the public key the quote is locked to. This method
    /// derives NUT-13 type `0x04` candidates at counters `0..key_search_limit`
    /// (for the stored quote derivation identity, if any, and the mint's
    /// published NUT-06 identity), then falls back to NUT-20 BIP32 at counters
    /// `0..key_search_limit.min(1 << 31)`. A match stores the key and advances
    /// its counter namespace past that index.
    ///
    /// Recovering a type `0x04` key requires the original mint identity. If the
    /// mint rotated or stopped publishing its NUT-06 identity, call
    /// [`Self::fetch_mint_quote_with_key_search_and_mint_pubkey`] and pass the
    /// original mint pubkey.
    ///
    /// Returns `Ok` even if no key matched or if mint metadata could not be
    /// loaded (in which case the BIP32 fallback still runs and the quote is
    /// still stored). Check `quote.secret_key.is_some()` on the result: if set,
    /// call [`Self::mint`]; if not, retry with a larger limit or supply the
    /// original mint identity. The quote stays stored either way.
    ///
    /// The search is skipped when the quote already has a key, is not locked, is
    /// an NpubCash quote (its key comes from the NpubCash identity), or
    /// `key_search_limit` is zero. Keys that were generated randomly rather than
    /// derived from the seed cannot be recovered.
    ///
    /// See `crates/cdk/examples/restore-mint-quote.rs` for a complete example.
    ///
    /// # Arguments
    /// * `quote_id` - The ID of the quote to recover
    /// * `payment_method` - As for [`Self::fetch_mint_quote`]
    /// * `key_search_limit` - Exclusive upper bound on counters to try. It must
    ///   exceed the index the original wallet used for this quote, which is below
    ///   the number of locked quotes it created in that counter namespace. Type
    ///   `0x04` searches the full `0..key_search_limit` `u32` range; the NUT-20
    ///   BIP32 fallback is capped at the non-hardened index boundary (`2^31`).
    ///
    /// # Errors
    /// Same as [`Self::fetch_mint_quote`], plus key derivation or database errors.
    #[instrument(skip_all)]
    pub async fn fetch_mint_quote_with_key_search(
        &self,
        quote_id: &str,
        payment_method: Option<PaymentMethod>,
        key_search_limit: u32,
    ) -> Result<MintQuote, Error> {
        self.fetch_mint_quote_with_key_search_and_mint_pubkey(
            quote_id,
            payment_method,
            key_search_limit,
            None,
        )
        .await
    }

    /// Fetch a mint quote and try to recover its locking signing key from the
    /// seed, optionally supplying a historical NUT-06 mint identity public key.
    ///
    /// Behaves like [`Self::fetch_mint_quote_with_key_search`], trying
    /// `mint_pubkey` first for NUT-13 type `0x04` derivation before any stored
    /// quote identity, the mint's currently published NUT-06 identity, and the
    /// NUT-20 BIP32 fallback.
    #[instrument(skip_all)]
    pub async fn fetch_mint_quote_with_key_search_and_mint_pubkey(
        &self,
        quote_id: &str,
        payment_method: Option<PaymentMethod>,
        key_search_limit: u32,
        mint_pubkey: Option<PublicKey>,
    ) -> Result<MintQuote, Error> {
        // Check if we already have this quote stored locally
        let existing_quote = self.localstore.get_mint_quote(quote_id).await?;

        // Determine the payment method to use
        let method = match (&existing_quote, &payment_method) {
            (Some(q), _) => q.payment_method.clone(),
            (None, Some(m)) => m.clone(),
            (None, None) => return Err(Error::PaymentMethodRequired),
        };

        // Fetch the quote status from the mint using unified method
        let response: MintQuoteResponse<String> = self
            .client
            .get_mint_quote_status(method.clone(), quote_id)
            .await?;
        validate_mint_quote_response_id(quote_id, &response)?;

        let mut quote = match existing_quote {
            Some(mut existing) => {
                apply_mint_quote_response(&mut existing, &response);
                existing
            }
            None => {
                // Create a new quote from the response
                let amount = mint_quote_response_amount(&response);
                let unit = match &response {
                    MintQuoteResponse::Bolt11(r) => r.unit.clone(),
                    MintQuoteResponse::Bolt12(r) => Some(r.unit.clone()),
                    MintQuoteResponse::Custom { response: r, .. } => r.unit.clone(),
                    MintQuoteResponse::Onchain(r) => Some(r.unit.clone()),
                };
                let mut quote = MintQuote::new(
                    quote_id.to_string(),
                    self.mint_url.clone(),
                    method,
                    amount,
                    unit.unwrap_or(self.unit.clone()),
                    response.request().to_string(),
                    response.expiry().unwrap_or(0),
                    None,
                );
                apply_mint_quote_response(&mut quote, &response);
                quote
            }
        };

        #[cfg(feature = "npubcash")]
        let key_search_limit = match self.npubcash_quote_key(quote_id).await? {
            Some(_) => 0,
            None => key_search_limit,
        };

        if quote.secret_key.is_none() && key_search_limit > 0 {
            let pubkey = match &response {
                MintQuoteResponse::Bolt11(r) => r.pubkey,
                MintQuoteResponse::Bolt12(r) => Some(r.pubkey),
                MintQuoteResponse::Onchain(r) => Some(r.pubkey),
                MintQuoteResponse::Custom { response: r, .. } => r.pubkey,
            };

            if let Some(pubkey) = pubkey {
                // Try caller-supplied identity, stored quote identity, then the
                // mint's current NUT-06 identity. If mint info cannot be loaded,
                // keep the seed-only BIP32 scan and still persist the quote.
                let mut candidate_identities = Vec::new();
                if let Some(pk) = mint_pubkey {
                    candidate_identities.push(pk);
                }
                if let Some(pk) = quote.lock_key_mint_pubkey {
                    if !candidate_identities.contains(&pk) {
                        candidate_identities.push(pk);
                    }
                }
                match self.load_mint_info().await {
                    Ok(info) => {
                        if let Some(pk) = info.pubkey {
                            if !candidate_identities.contains(&pk) {
                                candidate_identities.push(pk);
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Could not load mint info for key search, skipping current-identity NUT-13 type 0x04 candidates: {}",
                            e
                        );
                    }
                }

                // NUT-13 type 0x04 encodes the full u32 counter range.
                let v3_range = v3_quote_lock_search_range(key_search_limit);
                for candidate_mint_pubkey in candidate_identities {
                    if let Some((counter, key)) = self
                        .search_v3_quote_lock_key_in_range(
                            &candidate_mint_pubkey,
                            &pubkey,
                            v3_range.clone(),
                        )
                        .await?
                    {
                        let namespace =
                            DerivationCounterNamespace::QuoteLock(candidate_mint_pubkey).as_str();
                        self.advance_quote_lock_counter(&namespace, counter).await?;
                        quote.secret_key = Some(key);
                        quote.lock_key_mint_pubkey = Some(candidate_mint_pubkey);
                        break;
                    }
                }

                if quote.secret_key.is_none() {
                    let counters = bip32_quote_lock_search_range(key_search_limit);
                    let keys = crate::nuts::nut20::derive_quote_locking_keys(
                        &self.seed,
                        counters.clone(),
                    )?;
                    for (counter, key) in counters.zip(keys) {
                        let key = key?;
                        if key.public_key() == pubkey {
                            let namespace = DerivationCounterNamespace::Nut20Quote.as_str();
                            self.advance_quote_lock_counter(&namespace, counter).await?;
                            quote.secret_key = Some(key);
                            break;
                        }
                        // Keep long recovery scans cooperative, including on WASM.
                        if counter % 100 == 99 {
                            tokio::task::yield_now().await;
                        }
                    }
                    if quote.secret_key.is_none() {
                        tracing::warn!(
                            key_search_limit,
                            "Quote signing key not recovered; try a larger key search limit, supply the mint's original NUT-06 identity pubkey if it changed, or restore the original key backup"
                        );
                    }
                }
            }
        }

        // Return the authoritative version assigned by the database.
        self.localstore.add_mint_quote(quote).await?;
        self.localstore
            .get_mint_quote(quote_id)
            .await?
            .ok_or(Error::UnknownQuote)
    }

    async fn search_v3_quote_lock_key_in_range(
        &self,
        mint_pubkey: &PublicKey,
        target: &PublicKey,
        counters: std::ops::Range<u32>,
    ) -> Result<Option<(u32, SecretKey)>, Error> {
        for counter in counters {
            let key =
                crate::nuts::nut13::derive_v3_quote_lock_key(&self.seed, mint_pubkey, counter)?;
            if key.public_key() == *target {
                return Ok(Some((counter, key)));
            }
            if counter % 100 == 99 {
                tokio::task::yield_now().await;
            }
        }
        Ok(None)
    }

    async fn advance_quote_lock_counter(
        &self,
        namespace: &str,
        matched_counter: u32,
    ) -> Result<(), Error> {
        let current = self
            .localstore
            .increment_derivation_counter(namespace, 0)
            .await?;
        self.localstore
            .increment_derivation_counter(
                namespace,
                matched_counter.saturating_add(1).saturating_sub(current),
            )
            .await?;
        Ok(())
    }

    /// Batch check status of multiple mint quotes from the mint.
    ///
    /// Calls `POST /v1/mint/quote/{method}/check` per NUT-29.
    /// All quotes must share the same payment method.
    /// Updates local store with current state from mint for each quote.
    /// Rejects mismatched response counts or quote IDs before updating any quote.
    #[instrument(skip(self, quote_ids))]
    pub async fn batch_check_mint_quote_status(
        &self,
        quote_ids: &[&str],
    ) -> Result<Vec<MintQuote>, Error> {
        if quote_ids.is_empty() {
            return Err(Error::UnknownQuote);
        }

        // Load all quotes and determine payment method
        let mut quotes: Vec<MintQuote> = Vec::new();
        for quote_id in quote_ids {
            let quote = self
                .localstore
                .get_mint_quote(quote_id)
                .await?
                .ok_or(Error::UnknownQuote)?;
            quotes.push(quote);
        }

        // All quotes must share the same payment method
        let payment_method = quotes[0].payment_method.clone();
        for quote in &quotes {
            if quote.payment_method != payment_method {
                return Err(Error::InvalidPaymentMethod);
            }
        }

        // Call batch check endpoint
        let request = BatchCheckMintQuoteRequest {
            quotes: quote_ids.iter().map(|s| s.to_string()).collect(),
        };

        let responses = self
            .client
            .post_batch_check_mint_quote_status(&payment_method, request)
            .await?;

        // NUT-29 requires one response per requested quote, in request order.
        // Validate the entire batch before writing any local updates.
        if responses.len() != quote_ids.len() {
            return Err(Error::InvalidMintResponse(format!(
                "Quote response count mismatch: expected {}, received {}",
                quote_ids.len(),
                responses.len()
            )));
        }
        for (quote_id, response) in quote_ids.iter().zip(&responses) {
            validate_mint_quote_response_id(quote_id, response)?;
        }

        // Update local quotes with response data
        for (quote, response) in quotes.iter_mut().zip(responses.iter()) {
            apply_mint_quote_response(quote, response);
            self.localstore.add_mint_quote(quote.clone()).await?;
            *quote = self
                .localstore
                .get_mint_quote(&quote.id)
                .await?
                .ok_or(Error::UnknownQuote)?;
        }

        Ok(quotes)
    }

    /// Mint tokens for multiple quotes in a single batch operation.
    ///
    /// Calls `POST /v1/mint/{method}/batch` per NUT-29.
    /// All quotes must share the same payment method and unit.
    /// Uses the saga pattern for crash recovery.
    ///
    /// # Arguments
    /// * `quote_ids` - Array of unique quote IDs to mint
    /// * `amount_split_target` - How to split the minted amount into proofs
    /// * `spending_conditions` - Optional conditions to attach to the proofs
    /// * `external_keys` - Optional signing keys for quotes not in local store
    #[instrument(skip(self, quote_ids, spending_conditions, external_keys))]
    pub async fn batch_mint(
        &self,
        quote_ids: &[&str],
        amount_split_target: SplitTarget,
        spending_conditions: Option<SpendingConditions>,
        external_keys: Option<std::collections::HashMap<String, SecretKey>>,
    ) -> Result<Proofs, Error> {
        // Create saga and prepare batch
        let saga = MintSaga::new(self);

        let prepared = saga
            .prepare_batch(
                quote_ids,
                amount_split_target,
                spending_conditions,
                external_keys.as_ref(),
            )
            .await?;

        // Execute the mint
        let finalized = prepared.execute().await?;

        Ok(finalized.into_proofs())
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::sync::Arc;

    use bip39::Mnemonic;
    use cdk_common::mint_url::MintUrl;
    use cdk_common::nuts::CurrencyUnit;

    use super::*;

    #[tokio::test]
    async fn quote_status_returns_persisted_onchain_quote() {
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, test_mint_quote, test_mint_url,
            MockMintConnector,
        };

        let db = create_test_db().await;
        let client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db.clone(), client.clone()).await;
        let mut quote = test_mint_quote(test_mint_url());
        quote.payment_method = PaymentMethod::Known(KnownMethod::Onchain);
        quote.amount = None;
        db.add_mint_quote(quote.clone()).await.unwrap();
        client.set_mint_quote_status_response(
            &quote.id,
            MintQuoteResponse::Onchain(cdk_common::nuts::nut30::MintQuoteOnchainResponse {
                quote: quote.id.clone(),
                request: quote.request.clone(),
                unit: quote.unit.clone(),
                method: quote.payment_method.clone(),
                expiry: Some(quote.expiry),
                pubkey: SecretKey::generate().public_key(),
                amount_paid: Amount::from(1_000),
                amount_issued: Amount::ZERO,
                updated_at: 1,
            }),
        );

        // All entry points must return the current SQLite version, including
        // repeated checks with an unchanged mint response.
        for expected_version in 1..=4 {
            let returned = match expected_version {
                1 => wallet.check_mint_quote_status(&quote.id).await.unwrap(),
                2 => wallet.check_mint_quote(&quote.id).await.unwrap(),
                3 => wallet.check_all_mint_quotes().await.unwrap().remove(0),
                _ => wallet.fetch_mint_quote(&quote.id, None).await.unwrap(),
            };
            let stored = db.get_mint_quote(&quote.id).await.unwrap().unwrap();
            assert_eq!(stored.version, expected_version);
            assert_eq!(returned, stored);
            assert_eq!(returned.amount_paid, Amount::from(1_000));
            assert_eq!(returned.amount_issued, Amount::ZERO);
            assert_eq!(returned.state, MintQuoteState::Paid);
            assert_eq!(returned.used_by_operation, None);
        }
    }

    #[tokio::test]
    async fn fetch_quote_recovers_onchain_key_and_advances_counter() {
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock_seed, MockMintConnector,
        };

        let seed = [42; 64];
        let key = crate::nuts::nut20::derive_quote_locking_key(&seed, 3).unwrap();
        let db = create_test_db().await;
        let client = Arc::new(MockMintConnector::new());
        client.enable_mint_signing();
        let wallet = create_test_wallet_with_mock_seed(db.clone(), client.clone(), seed).await;
        client.set_mint_quote_status_response(
            "lost-quote",
            MintQuoteResponse::Onchain(cdk_common::nuts::nut30::MintQuoteOnchainResponse {
                quote: "lost-quote".to_string(),
                request: "onchain-address".to_string(),
                unit: CurrencyUnit::Sat,
                method: PaymentMethod::Known(KnownMethod::Onchain),
                expiry: None,
                pubkey: key.public_key(),
                amount_paid: Amount::from(250_366),
                amount_issued: Amount::ZERO,
                updated_at: 1,
            }),
        );

        // The upper bound is exclusive; a failed search can be retried on the
        // now-local quote without losing its current payment state.
        let quote = wallet
            .fetch_mint_quote_with_key_search(
                "lost-quote",
                Some(PaymentMethod::Known(KnownMethod::Onchain)),
                3,
            )
            .await
            .unwrap();
        assert!(quote.secret_key.is_none());
        assert_eq!(
            db.increment_derivation_counter("nut20_quote", 0)
                .await
                .unwrap(),
            0
        );
        let quote = wallet
            .fetch_mint_quote_with_key_search("lost-quote", None, 4)
            .await
            .unwrap();
        assert_eq!(quote.secret_key, Some(key.clone()));
        assert_eq!(quote.amount_paid, Amount::from(250_366));
        assert_eq!(quote.amount_issued, Amount::ZERO);
        assert_eq!(quote.state, MintQuoteState::Paid);
        assert_eq!(quote.amount, None);
        assert_eq!(db.get_mint_quote("lost-quote").await.unwrap(), Some(quote));
        // The recovered BIP32 key advanced its counter past index 3.
        assert_eq!(
            db.increment_derivation_counter("nut20_quote", 0)
                .await
                .unwrap(),
            4
        );
        // Recovering a BIP32 key leaves the per-identity counter untouched.
        let mint_info = wallet.load_mint_info().await.unwrap();
        let next_key = wallet
            .next_mint_quote_signing_key(&mint_info)
            .await
            .unwrap();
        let expected = match mint_info.pubkey {
            Some(mint_pubkey) => {
                crate::nuts::nut13::derive_v3_quote_lock_key(&seed, &mint_pubkey, 0).unwrap()
            }
            None => crate::nuts::nut20::derive_quote_locking_key(&seed, 4).unwrap(),
        };
        assert_eq!(next_key, expected);

        // Existing keys survive even with recovery disabled, and fetching does
        // not consume another derivation index.
        let quote = wallet
            .fetch_mint_quote_with_key_search("lost-quote", None, 0)
            .await
            .unwrap();
        assert_eq!(quote.secret_key, Some(key));
        assert_eq!(
            db.increment_derivation_counter("nut20_quote", 0)
                .await
                .unwrap(),
            4
        );

        // Claiming uses the recovered key to sign the mint request.
        use crate::nuts::nut00::ProofsMethods;
        let proofs = wallet
            .mint("lost-quote", SplitTarget::default(), None)
            .await
            .unwrap();
        assert_eq!(proofs.total_amount().unwrap(), Amount::from(250_366));
        let requests = client.post_mint_requests();
        assert_eq!(requests.len(), 1);
        requests[0]
            .1
            .verify_signature(
                crate::nuts::nut20::derive_quote_locking_key(&seed, 3)
                    .unwrap()
                    .public_key(),
            )
            .unwrap();
    }

    #[tokio::test]
    async fn fetch_quote_key_search_handles_unlocked_unrelated_and_existing_keys() {
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock_seed, test_mint_quote, test_mint_url,
            MockMintConnector,
        };

        let seed = [42; 64];
        let db = create_test_db().await;
        let client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock_seed(db.clone(), client.clone(), seed).await;
        let key = crate::nuts::nut20::derive_quote_locking_key(&seed, 0).unwrap();
        let unrelated_key = crate::nuts::nut20::derive_quote_locking_key(&[43; 64], 0).unwrap();
        // A higher existing counter must never be rewound by recovery.
        db.increment_derivation_counter("nut20_quote", 10)
            .await
            .unwrap();
        for (id, pubkey, expected_key, limit) in [
            ("unlocked", None, None, 1),
            ("unrelated", Some(unrelated_key.public_key()), None, 1),
            ("disabled", Some(key.public_key()), None, 0),
            ("recover", Some(key.public_key()), Some(key.clone()), 1),
            (
                "preserve",
                Some(unrelated_key.public_key()),
                Some(unrelated_key.clone()),
                0,
            ),
        ] {
            let mut quote = test_mint_quote(test_mint_url());
            quote.id = id.to_string();
            quote.secret_key = None;
            if id == "preserve" {
                quote.secret_key = Some(unrelated_key.clone());
                db.add_mint_quote(quote.clone()).await.unwrap();
            }
            let mut response = paid_bolt11_quote_response(&quote);
            if let MintQuoteResponse::Bolt11(r) = &mut response {
                r.pubkey = pubkey;
            }
            client.set_mint_quote_status_response(id, response);
            let fetched = wallet
                .fetch_mint_quote_with_key_search(id, Some(PaymentMethod::BOLT11), limit)
                .await
                .unwrap();
            assert_eq!(fetched.secret_key, expected_key);
            assert_eq!(db.get_mint_quote(id).await.unwrap(), Some(fetched));
            assert_eq!(
                db.increment_derivation_counter("nut20_quote", 0)
                    .await
                    .unwrap(),
                10
            );
        }

        // Plain fetches never search, for new or already stored quotes.
        let mut quote = test_mint_quote(test_mint_url());
        quote.id = "plain".to_string();
        let mut response = paid_bolt11_quote_response(&quote);
        if let MintQuoteResponse::Bolt11(r) = &mut response {
            r.pubkey = Some(key.public_key());
        }
        client.set_mint_quote_status_response("plain", response);
        for id in ["plain", "disabled"] {
            let fetched = wallet
                .fetch_mint_quote(id, Some(PaymentMethod::BOLT11))
                .await
                .unwrap();
            assert_eq!(fetched.secret_key, None);
        }
        assert_eq!(
            db.increment_derivation_counter("nut20_quote", 0)
                .await
                .unwrap(),
            10
        );
    }

    #[tokio::test]
    async fn mint_quote_signing_key_uses_the_given_mint_identity() {
        let seed = [7; 64];
        let db = crate::wallet::test_utils::create_test_db().await;
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            db.clone(),
            seed,
            None,
        )
        .expect("wallet should build");
        let mint_pubkey = SecretKey::generate().public_key();
        let mint_info = MintInfo {
            pubkey: Some(mint_pubkey),
            ..Default::default()
        };

        // The mint itself is unreachable; the given identity decides the path.
        let key = wallet
            .next_mint_quote_signing_key(&mint_info)
            .await
            .expect("key should derive");
        assert_eq!(
            key,
            crate::nuts::nut13::derive_v3_quote_lock_key(&seed, &mint_pubkey, 0).unwrap()
        );
        assert_eq!(
            db.increment_derivation_counter("nut20_quote", 0)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn mint_quote_signing_keys_follow_nut20_counter_across_wallet_instances() {
        let mnemonic = Mnemonic::from_str(
            "half depart obvious quality work element tank gorilla view sugar picture humble",
        )
        .expect("valid mnemonic");
        let seed = mnemonic.to_seed_normalized("");
        let db = crate::wallet::test_utils::create_test_db().await;
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            db.clone(),
            seed,
            None,
        )
        .expect("wallet should build");
        // A mint without an identity pubkey keeps the BIP32 NUT-20 keys.
        let legacy_mint_info = MintInfo::default();

        let first = wallet
            .next_mint_quote_signing_key(&legacy_mint_info)
            .await
            .expect("first key should derive");
        let second = wallet
            .next_mint_quote_signing_key(&legacy_mint_info)
            .await
            .expect("second key should derive");

        let restarted_wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            db,
            seed,
            None,
        )
        .expect("wallet should rebuild");
        let third = restarted_wallet
            .next_mint_quote_signing_key(&legacy_mint_info)
            .await
            .expect("third key should derive");

        assert_eq!(
            first.public_key().to_hex(),
            "03062837166e56114b59a4d1fd3a5a812bf7aadc1dde758428cf943d80acd41539"
        );
        assert_eq!(
            second.public_key().to_hex(),
            "02b47d9d41725f5ce6f08c874835cef25376cb1e95f6cb073fef52ca8fd986cf15"
        );
        assert_eq!(
            third.public_key().to_hex(),
            "029acbd3a46fd75bc05ba0226d0b4d909b2fb6e96c80544a094a1a3567737e44d3"
        );
    }

    #[test]
    fn automatic_batching_honors_nut29_method_and_limit() {
        let settings = cdk_common::nut29::Settings::new(Some(25), Some(vec!["bolt11".to_string()]));

        assert_eq!(
            automatic_batch_size(&settings, &PaymentMethod::BOLT11),
            Some(25)
        );
        assert_eq!(
            automatic_batch_size(&settings, &PaymentMethod::BOLT12),
            None
        );
    }

    #[test]
    fn automatic_batching_uses_bounded_default() {
        let settings = cdk_common::nut29::Settings::new(None, Some(vec!["bolt11".to_string()]));

        assert_eq!(
            automatic_batch_size(&settings, &PaymentMethod::BOLT11),
            Some(DEFAULT_BATCH_SIZE)
        );
    }

    #[test]
    fn automatic_batching_rejects_absent_or_single_quote_batches() {
        assert_eq!(
            automatic_batch_size(
                &cdk_common::nut29::Settings::default(),
                &PaymentMethod::BOLT11
            ),
            None
        );
        assert_eq!(
            automatic_batch_size(
                &cdk_common::nut29::Settings::new(Some(1), None),
                &PaymentMethod::BOLT11
            ),
            None
        );
    }

    #[test]
    fn local_onchain_mint_quote_amount_is_not_stored() {
        let amount = Some(Amount::from(1_000));

        assert_eq!(
            local_mint_quote_amount(&PaymentMethod::Known(KnownMethod::Onchain), amount),
            None
        );
    }

    #[test]
    fn fetched_onchain_mint_quote_does_not_use_amount_paid_as_amount() {
        let response =
            MintQuoteResponse::Onchain(cdk_common::nuts::nut30::MintQuoteOnchainResponse {
                quote: "quote-id".to_string(),
                request: "bc1qexample".to_string(),
                unit: CurrencyUnit::Sat,
                method: PaymentMethod::Known(KnownMethod::Onchain),
                expiry: Some(1_700_000_000),
                pubkey: SecretKey::generate().public_key(),
                amount_paid: Amount::from(1_000),
                amount_issued: Amount::from(250),
                updated_at: 0,
            });

        assert_eq!(mint_quote_response_amount(&response), None);
    }

    #[test]
    fn stale_mint_quote_response_does_not_decrease_accounting() {
        let mut quote = MintQuote::new(
            "quote-id".to_string(),
            MintUrl::from_str("https://mint.example.com").expect("valid mint url"),
            PaymentMethod::Custom("custom".to_string()),
            Some(Amount::from(200)),
            CurrencyUnit::Sat,
            "custom-request".to_string(),
            1_700_000_000,
            None,
        );
        quote.amount_paid = Amount::from(100);
        quote.amount_issued = Amount::from(20);
        quote.updated_at = 10;
        quote.update_state_from_amounts();

        let stale_response = custom_mint_quote_response(Amount::from(200), Amount::from(20), 9);
        assert!(!apply_mint_quote_response(&mut quote, &stale_response));

        assert_eq!(quote.amount_paid, Amount::from(100));
        assert_eq!(quote.amount_issued, Amount::from(20));
        assert_eq!(quote.updated_at, 10);

        let decreasing_response =
            custom_mint_quote_response(Amount::from(90), Amount::from(20), 11);
        assert!(!apply_mint_quote_response(&mut quote, &decreasing_response));

        assert_eq!(quote.amount_paid, Amount::from(100));
        assert_eq!(quote.amount_issued, Amount::from(20));
        assert_eq!(quote.updated_at, 10);

        let fresh_response = custom_mint_quote_response(Amount::from(150), Amount::from(30), 12);
        assert!(apply_mint_quote_response(&mut quote, &fresh_response));

        assert_eq!(quote.amount_paid, Amount::from(150));
        assert_eq!(quote.amount_issued, Amount::from(30));
        assert_eq!(quote.updated_at, 12);
    }

    #[test]
    fn invalid_mint_quote_response_does_not_apply_accounting() {
        let mut quote = MintQuote::new(
            "quote-id".to_string(),
            MintUrl::from_str("https://mint.example.com").expect("valid mint url"),
            PaymentMethod::Custom("custom".to_string()),
            Some(Amount::from(200)),
            CurrencyUnit::Sat,
            "custom-request".to_string(),
            1_700_000_000,
            None,
        );
        quote.amount_paid = Amount::from(100);
        quote.amount_issued = Amount::from(20);
        quote.updated_at = 10;
        quote.update_state_from_amounts();

        let invalid_response = custom_mint_quote_response(Amount::from(120), Amount::from(150), 11);
        assert!(!apply_mint_quote_response(&mut quote, &invalid_response));

        assert_eq!(quote.amount_paid, Amount::from(100));
        assert_eq!(quote.amount_issued, Amount::from(20));
        assert_eq!(quote.updated_at, 10);
        assert_eq!(quote.state, MintQuoteState::Paid);
    }

    fn custom_mint_quote_response(
        amount_paid: Amount,
        amount_issued: Amount,
        updated_at: u64,
    ) -> MintQuoteResponse<String> {
        MintQuoteResponse::Custom {
            method: PaymentMethod::Custom("custom".to_string()),
            response: cdk_common::nut04::MintQuoteCustomResponse {
                quote: "quote-id".to_string(),
                request: "custom-request".to_string(),
                method: PaymentMethod::Custom("custom".to_string()),
                amount: Some(Amount::from(200)),
                amount_paid,
                amount_issued,
                updated_at,
                unit: Some(CurrencyUnit::Sat),
                expiry: Some(1_700_000_000),
                pubkey: None,
                extra: serde_json::Value::Null,
            },
        }
    }

    fn paid_bolt11_quote_response(quote: &MintQuote) -> MintQuoteResponse<String> {
        MintQuoteResponse::Bolt11(crate::nuts::MintQuoteBolt11Response {
            quote: quote.id.clone(),
            request: quote.request.clone(),
            amount: quote.amount,
            unit: Some(quote.unit.clone()),
            method: quote.payment_method.clone(),
            amount_paid: quote.amount.unwrap_or_default(),
            amount_issued: Amount::ZERO,
            updated_at: 1,
            state: crate::nuts::MintQuoteState::Paid,
            expiry: Some(quote.expiry),
            pubkey: None,
        })
    }

    /// Stage a wallet whose mock mint advertises NUT-29 batching and holds
    /// `quote_count` paid, unissued bolt11 quotes.
    async fn batch_claim_wallet(
        quote_count: usize,
    ) -> (
        Wallet,
        Arc<crate::wallet::test_utils::MockMintConnector>,
        Vec<MintQuote>,
    ) {
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, test_mint_quote, MockMintConnector,
        };

        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        let mut mint_info = crate::wallet::test_utils::test_mint_info();
        mint_info.nuts.nut29 = cdk_common::nut29::Settings::new(Some(100), None);
        mock_client.set_active_keyset(crate::wallet::test_utils::test_keyset());
        mock_client.set_mint_info_response(Ok(mint_info));
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;

        let mut quotes = Vec::new();
        for _ in 0..quote_count {
            let mut quote = test_mint_quote(wallet.mint_url.clone());
            quote.state = crate::nuts::MintQuoteState::Paid;
            quote.amount_paid = quote.amount.unwrap_or_default();
            db.add_mint_quote(quote.clone())
                .await
                .expect("add mint quote");
            quotes.push(quote);
        }

        (wallet, mock_client, quotes)
    }

    #[tokio::test]
    async fn batch_quote_status_rejects_inconsistent_responses_without_updates() {
        // Include a valid first response in several cases to verify that the
        // entire batch is validated before any quote is persisted.
        for indices in [
            vec![],
            vec![0],
            vec![0, 1, 2],
            vec![1, 0],
            vec![0, 0],
            vec![0, 2],
        ] {
            let (wallet, mock_client, quotes) = batch_claim_wallet(3).await;
            let responses = indices
                .iter()
                .map(|&index| issued_bolt11_quote_response(&quotes[index]))
                .collect();
            mock_client.push_post_batch_check_mint_quote_status_response(Ok(responses));

            let result = wallet
                .batch_check_mint_quote_status(&[&quotes[0].id, &quotes[1].id])
                .await;

            assert!(matches!(result, Err(Error::InvalidMintResponse(_))));
            for quote in &quotes {
                assert_eq!(
                    wallet.localstore.get_mint_quote(&quote.id).await.unwrap(),
                    Some(quote.clone()),
                    "invalid batch {indices:?} must leave all quotes unchanged"
                );
            }
        }
    }

    #[tokio::test]
    async fn batch_quote_status_applies_matching_responses() {
        let (wallet, mock_client, quotes) = batch_claim_wallet(2).await;
        mock_client.push_post_batch_check_mint_quote_status_response(Ok(vec![
            issued_bolt11_quote_response(&quotes[0]),
            paid_bolt11_quote_response(&quotes[1]),
        ]));

        let refreshed = wallet
            .batch_check_mint_quote_status(&[&quotes[0].id, &quotes[1].id])
            .await
            .unwrap();

        assert_eq!(refreshed.len(), 2);
        assert_eq!(refreshed[0].state, MintQuoteState::Issued);
        assert_eq!(refreshed[0].amount_issued, quotes[0].amount_paid);
        assert_eq!(refreshed[1].state, MintQuoteState::Paid);
        assert_eq!(refreshed[1].amount_issued, Amount::ZERO);
        for (original, refreshed) in quotes.iter().zip(refreshed) {
            assert_eq!(refreshed.id, original.id);
            let stored = wallet
                .localstore
                .get_mint_quote(&original.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored.state, refreshed.state);
            assert_eq!(stored.amount_paid, refreshed.amount_paid);
            assert_eq!(stored.amount_issued, refreshed.amount_issued);
            assert_eq!(stored.updated_at, refreshed.updated_at);
            assert_eq!(stored, refreshed);
        }
    }

    #[tokio::test]
    async fn single_quote_status_rejects_mismatched_id_without_updates() {
        let (wallet, mock_client, quotes) = batch_claim_wallet(2).await;
        mock_client.set_mint_quote_status_response(
            &quotes[0].id,
            issued_bolt11_quote_response(&quotes[1]),
        );

        let result = wallet.check_mint_quote_status(&quotes[0].id).await;
        assert!(matches!(result, Err(Error::InvalidMintResponse(_))));
        for quote in &quotes {
            assert_eq!(
                wallet.localstore.get_mint_quote(&quote.id).await.unwrap(),
                Some(quote.clone())
            );
        }

        mock_client.set_mint_quote_status_response(
            &quotes[0].id,
            issued_bolt11_quote_response(&quotes[0]),
        );
        let refreshed = wallet.check_mint_quote_status(&quotes[0].id).await.unwrap();
        assert_eq!(refreshed.state, MintQuoteState::Issued);
        assert_eq!(refreshed.amount_issued, quotes[0].amount_paid);
    }

    #[tokio::test]
    async fn fetch_quote_rejects_mismatched_id_without_storing_response() {
        let (wallet, mock_client, quotes) = batch_claim_wallet(2).await;
        for quote_id in [quotes[0].id.as_str(), "unknown-quote"] {
            mock_client
                .set_mint_quote_status_response(quote_id, issued_bolt11_quote_response(&quotes[1]));
            let result = wallet
                .fetch_mint_quote(quote_id, Some(PaymentMethod::BOLT11))
                .await;
            assert!(matches!(result, Err(Error::InvalidMintResponse(_))));
        }

        for quote in &quotes {
            assert_eq!(
                wallet.localstore.get_mint_quote(&quote.id).await.unwrap(),
                Some(quote.clone())
            );
        }
        assert!(wallet
            .localstore
            .get_mint_quote("unknown-quote")
            .await
            .unwrap()
            .is_none());
    }

    fn issued_bolt11_quote_response(quote: &MintQuote) -> MintQuoteResponse<String> {
        let mut response = paid_bolt11_quote_response(quote);
        if let MintQuoteResponse::Bolt11(response) = &mut response {
            response.state = MintQuoteState::Issued;
            response.amount_issued = response.amount_paid;
        }
        response
    }

    #[tokio::test]
    async fn batch_size_rejection_falls_back_to_individual_minting() {
        let (wallet, mock_client, quotes) = batch_claim_wallet(2).await;

        let refreshed = quotes.iter().map(paid_bolt11_quote_response).collect();
        mock_client.push_post_batch_check_mint_quote_status_response(Ok(refreshed));
        // The mint enforces a smaller batch limit than it advertises and
        // rejects the request during validation — nothing was written.
        mock_client
            .push_post_batch_mint_response(Err(Error::BatchSizeExceeded { actual: 2, max: 1 }));
        // The individual retries fail as well (no signatures staged); the
        // fallback only needs to attempt one request per quote.
        mock_client.push_post_mint_response(Err(Error::Custom("staged".to_string())));
        mock_client.push_post_mint_response(Err(Error::Custom("staged".to_string())));

        let minted = wallet
            .mint_unissued_quotes()
            .await
            .expect("claim should complete");

        assert_eq!(minted, Amount::ZERO);
        assert_eq!(mock_client.post_batch_mint_requests().len(), 1);
        assert_eq!(
            mock_client.post_mint_requests().len(),
            2,
            "a definitive batch-size rejection must retry each quote individually"
        );
    }

    #[tokio::test]
    async fn ambiguous_batch_mint_error_is_left_to_saga_recovery() {
        let (wallet, mock_client, quotes) = batch_claim_wallet(2).await;

        let refreshed = quotes.iter().map(paid_bolt11_quote_response).collect();
        mock_client.push_post_batch_check_mint_quote_status_response(Ok(refreshed));
        // A transport-style failure is an ambiguous write: the batch saga
        // owns recovery, no individual retry may be attempted.
        mock_client
            .push_post_batch_mint_response(Err(Error::Custom("connection reset".to_string())));

        let minted = wallet
            .mint_unissued_quotes()
            .await
            .expect("claim should complete");

        assert_eq!(minted, Amount::ZERO);
        assert_eq!(mock_client.post_batch_mint_requests().len(), 1);
        assert_eq!(
            mock_client.post_mint_requests().len(),
            0,
            "ambiguous writes must not be retried as individual mints"
        );
    }

    #[tokio::test]
    async fn fetch_quote_recovers_v3_key_after_mint_identity_rotation() {
        use cdk_common::nuts::MintQuoteBolt11Response;

        use crate::wallet::test_utils::{
            create_test_db, test_mint_info, test_mint_url, MockMintConnector,
        };

        let seed = [11; 64];
        let original_identity = SecretKey::generate().public_key();
        let rotated_identity = SecretKey::generate().public_key();
        let derived_key =
            crate::nuts::nut13::derive_v3_quote_lock_key(&seed, &original_identity, 2).unwrap();

        let quote_response = MintQuoteResponse::Bolt11(MintQuoteBolt11Response {
            quote: "rotated-id-quote".to_owned(),
            request: "lnbc1test".to_owned(),
            state: MintQuoteState::Paid,
            expiry: Some(1_900_000_000),
            pubkey: Some(derived_key.public_key()),
            amount: Some(Amount::from(100)),
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::BOLT11,
            amount_paid: Amount::from(100),
            amount_issued: Amount::ZERO,
            updated_at: 1,
        });

        let mut rotated_info = test_mint_info();
        rotated_info.pubkey = Some(rotated_identity);

        // 1. Fresh restore on empty storage where mint now reports rotated identity P':
        //    passing the original identity P recovers the key and persists the scope.
        let db = create_test_db().await;
        let mock = MockMintConnector::new();
        mock.set_mint_info_response(Ok(rotated_info.clone()));
        mock.set_mint_quote_status_response("rotated-id-quote", quote_response.clone());
        let wallet = crate::wallet::WalletBuilder::new()
            .mint_url(test_mint_url())
            .unit(CurrencyUnit::Sat)
            .localstore(db.clone())
            .seed(seed)
            .client(mock)
            .build()
            .unwrap();

        let unrecovered = wallet
            .fetch_mint_quote_with_key_search("rotated-id-quote", Some(PaymentMethod::BOLT11), 5)
            .await
            .unwrap();
        assert!(unrecovered.secret_key.is_none());

        let recovered = wallet
            .fetch_mint_quote_with_key_search_and_mint_pubkey(
                "rotated-id-quote",
                Some(PaymentMethod::BOLT11),
                5,
                Some(original_identity),
            )
            .await
            .unwrap();
        assert_eq!(recovered.secret_key, Some(derived_key.clone()));
        assert_eq!(recovered.lock_key_mint_pubkey, Some(original_identity));

        // 2. Stored quote with persisted `lock_key_mint_pubkey = Some(P)` recovers
        //    automatically even when the mint now advertises P' and caller passes None.
        let db2 = create_test_db().await;
        let mut stored_quote = MintQuote::new(
            "rotated-id-quote".to_owned(),
            test_mint_url(),
            PaymentMethod::BOLT11,
            Some(Amount::from(100)),
            CurrencyUnit::Sat,
            "lnbc1test".to_owned(),
            1_900_000_000,
            None,
        );
        stored_quote.lock_key_mint_pubkey = Some(original_identity);
        db2.add_mint_quote(stored_quote).await.unwrap();

        let mock2 = MockMintConnector::new();
        mock2.set_mint_info_response(Ok(rotated_info));
        mock2.set_mint_quote_status_response("rotated-id-quote", quote_response);
        let wallet2 = crate::wallet::WalletBuilder::new()
            .mint_url(test_mint_url())
            .unit(CurrencyUnit::Sat)
            .localstore(db2)
            .seed(seed)
            .client(mock2)
            .build()
            .unwrap();

        let recovered_from_stored = wallet2
            .fetch_mint_quote_with_key_search("rotated-id-quote", None, 5)
            .await
            .unwrap();
        assert_eq!(recovered_from_stored.secret_key, Some(derived_key));
        assert_eq!(
            recovered_from_stored.lock_key_mint_pubkey,
            Some(original_identity)
        );
    }

    #[tokio::test]
    async fn fetch_quote_key_search_falls_back_to_bip32_and_stores_quote_when_mint_info_fails() {
        use cdk_common::nuts::MintQuoteBolt11Response;

        use crate::wallet::test_utils::{create_test_db, test_mint_url, MockMintConnector};

        let seed = [12; 64];
        let bip32_key = crate::nuts::nut20::derive_quote_locking_key(&seed, 3).unwrap();
        let db = create_test_db().await;
        let mock = MockMintConnector::new();
        // Simulate degraded /v1/info while quote-status still responds.
        mock.set_mint_info_response(Err(Error::Custom("mint info unavailable".to_owned())));
        mock.set_mint_quote_status_response(
            "bip32-degraded-info",
            MintQuoteResponse::Bolt11(MintQuoteBolt11Response {
                quote: "bip32-degraded-info".to_owned(),
                request: "lnbc1bip32".to_owned(),
                state: MintQuoteState::Paid,
                expiry: Some(1_900_000_000),
                pubkey: Some(bip32_key.public_key()),
                amount: Some(Amount::from(50)),
                unit: Some(CurrencyUnit::Sat),
                method: PaymentMethod::BOLT11,
                amount_paid: Amount::from(50),
                amount_issued: Amount::ZERO,
                updated_at: 1,
            }),
        );

        let wallet = crate::wallet::WalletBuilder::new()
            .mint_url(test_mint_url())
            .unit(CurrencyUnit::Sat)
            .localstore(db.clone())
            .seed(seed)
            .client(mock)
            .build()
            .unwrap();

        let recovered = wallet
            .fetch_mint_quote_with_key_search("bip32-degraded-info", Some(PaymentMethod::BOLT11), 5)
            .await
            .expect("mint info failure must not abort BIP32 fallback or drop the quote");
        assert_eq!(recovered.secret_key, Some(bip32_key));
        assert_eq!(
            db.get_mint_quote("bip32-degraded-info").await.unwrap(),
            Some(recovered)
        );
    }

    #[tokio::test]
    async fn v3_quote_lock_recovery_supports_counters_at_and_above_2_to_31() {
        use crate::wallet::test_utils::{create_test_db, test_mint_url};

        let seed = [13; 64];
        let mint_pubkey = SecretKey::generate().public_key();
        let boundary: u32 = 1 << 31; // 0x8000_0000

        // Verify range bounds: type 0x04 includes >= 0x8000_0000, BIP32 caps at 2^31.
        assert_eq!(v3_quote_lock_search_range(boundary + 1), 0..(boundary + 1));
        assert_eq!(bip32_quote_lock_search_range(boundary + 1), 0..boundary);

        let db = create_test_db().await;
        let namespace = DerivationCounterNamespace::QuoteLock(mint_pubkey).as_str();
        db.increment_derivation_counter(&namespace, boundary)
            .await
            .unwrap();

        let mint_url = test_mint_url().to_string();
        let wallet = Wallet::new(&mint_url, CurrencyUnit::Sat, db.clone(), seed, None).unwrap();
        let mint_info = MintInfo {
            pubkey: Some(mint_pubkey),
            ..Default::default()
        };
        let created_key = wallet
            .next_mint_quote_signing_key(&mint_info)
            .await
            .unwrap();
        let expected_key =
            crate::nuts::nut13::derive_v3_quote_lock_key(&seed, &mint_pubkey, boundary).unwrap();
        assert_eq!(created_key, expected_key);

        // Fresh wallet recovers the boundary key without scanning 2^31 indices.
        let restore_db = create_test_db().await;
        let restore_wallet =
            Wallet::new(&mint_url, CurrencyUnit::Sat, restore_db.clone(), seed, None).unwrap();
        let found = restore_wallet
            .search_v3_quote_lock_key_in_range(
                &mint_pubkey,
                &created_key.public_key(),
                boundary..(boundary + 2),
            )
            .await
            .unwrap();
        assert_eq!(found, Some((boundary, expected_key)));

        restore_wallet
            .advance_quote_lock_counter(&namespace, boundary)
            .await
            .unwrap();
        assert_eq!(
            restore_db
                .increment_derivation_counter(&namespace, 0)
                .await
                .unwrap(),
            boundary + 1
        );
    }
}
