use cdk_common::database::mint::Acquired;
use cdk_common::mint::{MintQuote, Operation};
use cdk_common::nut00::transaction::{MintQuoteState as QuoteInputState, Transaction};
use cdk_common::nuts::nut02::KeySetVersion;
use cdk_common::nuts::nut10::nutroot::verify_quote_input;
use cdk_common::payment::{
    Bolt11IncomingPaymentOptions, Bolt12IncomingPaymentOptions, CustomIncomingPaymentOptions,
    IncomingPaymentOptions, OnchainIncomingPaymentOptions, WaitPaymentResponse,
};
use cdk_common::quote_id::QuoteId;
use cdk_common::util::unix_time;
use cdk_common::{
    database, ensure_cdk, Amount, BatchMintRequest, BlindedMessage, CurrencyUnit, DhkePoint, Error,
    MintQuoteBolt11Response, MintQuoteBolt12Response, MintQuoteOnchainResponse, MintQuoteState,
    MintRequest, MintResponse, NotificationPayload, PaymentMethod,
};
use tracing::instrument;

use crate::mint::verification::{validate_custom_payment_method, MAX_REQUEST_FIELD_LEN};
use crate::mint::Admission;
use crate::Mint;

mod auth;

use cdk_common::mint_quote::{MintQuoteRequest, MintQuoteResponse};

/// Input enum to handle both single and batch mint formats (internal to CDK, not spec)
#[derive(Debug, Clone)]
pub enum MintInput {
    /// Single quote (legacy NUT-04)
    Single(MintRequest<QuoteId>),
    /// Multiple quotes sharing outputs (NUT-29)
    Batch(BatchMintRequest<QuoteId>),
}

/// Internal representation for unified processing of both single and batch mints
#[derive(Debug, Clone)]
struct QuoteEntry {
    quote_id: QuoteId,
    signature: Option<String>,
    expected_amount: Option<u64>,
}

impl MintInput {
    /// Validates the structure of the mint input
    ///
    /// For single requests, this is a no-op. For batch requests, checks that:
    /// - The quotes list is non-empty
    /// - There are no duplicate quote IDs
    /// - The `quote_amounts` array (if present) has the same length as `quotes`
    /// - The `signatures` array (if present) has the same length as `quotes`
    pub fn validate(&self) -> Result<(), Error> {
        match self {
            MintInput::Single(_) => Ok(()),
            MintInput::Batch(batch) => {
                if batch.quotes.is_empty() {
                    return Err(Error::UnknownQuote);
                }

                let unique_ids: std::collections::HashSet<_> = batch.quotes.iter().collect();
                if unique_ids.len() != batch.quotes.len() {
                    return Err(Error::DuplicateQuoteIds);
                }

                if let Some(ref amounts) = batch.quote_amounts {
                    if amounts.len() != batch.quotes.len() {
                        return Err(Error::TransactionUnbalanced(0, 0, 0));
                    }
                }

                if let Some(ref sigs) = batch.signatures {
                    if sigs.len() != batch.quotes.len() {
                        return Err(Error::SignatureMissingOrInvalid);
                    }
                }

                Ok(())
            }
        }
    }

    fn quote_entries(&self) -> Vec<QuoteEntry> {
        match self {
            MintInput::Single(req) => {
                vec![QuoteEntry {
                    quote_id: req.quote.clone(),
                    signature: req.signature.clone(),
                    expected_amount: None,
                }]
            }
            MintInput::Batch(batch) => batch
                .quotes
                .iter()
                .enumerate()
                .map(|(i, quote_id)| QuoteEntry {
                    quote_id: quote_id.clone(),
                    signature: batch
                        .signatures
                        .as_ref()
                        .and_then(|sigs| sigs.get(i).cloned())
                        .flatten(),
                    expected_amount: batch
                        .quote_amounts
                        .as_ref()
                        .and_then(|a| a.get(i).map(|amt| u64::from(*amt))),
                })
                .collect(),
        }
    }

    /// Returns the list of quote IDs referenced by this mint input
    pub fn quote_ids(&self) -> Vec<QuoteId> {
        match self {
            MintInput::Single(req) => vec![req.quote.clone()],
            MintInput::Batch(batch) => batch.quotes.clone(),
        }
    }

    /// Returns a reference to the blinded messages (outputs) to be signed
    pub fn outputs(&self) -> &[BlindedMessage] {
        match self {
            MintInput::Single(req) => &req.outputs,
            MintInput::Batch(batch) => &batch.outputs,
        }
    }

    /// Returns `true` if this is a batch mint request (NUT-29)
    pub fn is_batch(&self) -> bool {
        matches!(self, MintInput::Batch(_))
    }
}

/// Whether a mint request's outputs are v3; all must share one version
fn v3_output_request(outputs: &[BlindedMessage]) -> Result<bool, Error> {
    let mut versions = outputs
        .iter()
        .map(|output| output.keyset_id.get_version() == KeySetVersion::Version02);
    let Some(first) = versions.next() else {
        return Ok(false);
    };
    if versions.any(|v3| v3 != first) {
        return Err(Error::MixedOutputVersions);
    }
    Ok(first)
}

/// What each quote binds in a v3 mint transcript: its lock key and
/// `amount_issued`. `quotes` are in request order.
fn v3_quote_input_states<'a, I>(quotes: I) -> Result<Vec<QuoteInputState>, Error>
where
    I: IntoIterator<Item = Option<&'a MintQuote>>,
{
    quotes
        .into_iter()
        .map(|quote| {
            let quote = quote.ok_or(Error::UnknownQuote)?;
            Ok(QuoteInputState {
                lock_key: quote.pubkey.ok_or(Error::PubkeyRequired)?,
                issued: quote.amount_issued().into(),
            })
        })
        .collect()
}

/// Check every quote witness against [`MAX_V3_WITNESS_LEN`] before parsing.
fn check_v3_quote_witness_lens(entries: &[QuoteEntry]) -> Result<(), Error> {
    for entry in entries {
        if let Some(sig) = entry.signature.as_deref() {
            if sig.len() > crate::mint::nutroot::MAX_V3_WITNESS_LEN {
                tracing::warn!(
                    "v3 mint quote {} witness exceeds max length: {} > {}",
                    entry.quote_id,
                    sig.len(),
                    crate::mint::nutroot::MAX_V3_WITNESS_LEN
                );
                return Err(Error::ProofContentTooLarge {
                    actual: sig.len(),
                    max: crate::mint::nutroot::MAX_V3_WITNESS_LEN,
                });
            }
        }
    }
    Ok(())
}

/// Verify each quote input of a v3 mint transaction: the transcript binds
/// every quote's `states` entry, and each quote's witness signs its input
/// digest.
fn verify_v3_quote_inputs(transaction: &Transaction, entries: &[QuoteEntry]) -> Result<(), Error> {
    check_v3_quote_witness_lens(entries)?;
    let now = unix_time();
    for (index, entry) in entries.iter().enumerate() {
        verify_quote_input(transaction, index, entry.signature.as_deref(), now).map_err(|err| {
            tracing::debug!(
                "v3 mint quote {} failed the signing rule: {err}",
                entry.quote_id
            );
            Error::SignatureMissingOrInvalid
        })?;
    }
    Ok(())
}

/// NUT-29 batch bounds for a list of quote ids.
///
/// Ordered empty, over-size, duplicate to match the order the HTTP routes have
/// always rejected in, so consolidating the check does not change which error a
/// request that violates two bounds at once gets back.
fn check_batch_ids(quote_ids: &[QuoteId], max_batch_size: Option<u64>) -> Result<(), Error> {
    if quote_ids.is_empty() {
        return Err(Error::UnknownQuote);
    }

    if let Some(max_batch_size) = max_batch_size {
        let max = usize::try_from(max_batch_size).unwrap_or(usize::MAX);
        if quote_ids.len() > max {
            return Err(Error::BatchSizeExceeded {
                actual: quote_ids.len(),
                max,
            });
        }
    }

    let unique_ids: std::collections::HashSet<_> = quote_ids.iter().collect();
    if unique_ids.len() != quote_ids.len() {
        return Err(Error::DuplicateQuoteIds);
    }

    Ok(())
}

impl Mint {
    /// Validates that a mint request meets all requirements
    ///
    /// Checks that:
    /// - Minting is enabled for the requested payment method
    /// - A quote includes a lock key when the unit only has active v3 keysets
    /// - The currency unit is supported
    /// - The amount (if provided) is within the allowed range for the payment method
    ///
    /// # Returns
    /// * `Ok(())` if the request is acceptable
    /// * `Error` if any validation fails
    pub async fn check_mint_request_acceptable(
        &self,
        mint_quote_request: &MintQuoteRequest,
    ) -> Result<(), Error> {
        let mint_info = self.mint_info().await?;

        let unit = mint_quote_request.unit();
        let amount = mint_quote_request.amount();
        let payment_method = mint_quote_request.payment_method();

        let nut04 = &mint_info.nuts.nut04;
        ensure_cdk!(!nut04.disabled, Error::MintingDisabled);

        let settings = nut04
            .get_settings(&unit, &payment_method)
            .ok_or(Error::UnsupportedUnit)?;

        let min_amount = settings.min_amount;
        let max_amount = settings.max_amount;

        // Check amount limits if an amount is provided
        if let Some(amount) = amount {
            let is_above_max = max_amount.is_some_and(|max_amount| amount > max_amount);
            let is_below_min = min_amount.is_some_and(|min_amount| amount < min_amount);
            let is_out_of_range = is_above_max || is_below_min;

            ensure_cdk!(
                !is_out_of_range,
                Error::AmountOutofLimitRange(
                    min_amount.unwrap_or_default(),
                    max_amount.unwrap_or_default(),
                    amount,
                )
            );
        }

        if mint_quote_request.pubkey().is_none() && self.unit_only_active_v3(&unit) {
            return Err(Error::PubkeyRequired);
        }

        Ok(())
    }

    /// Creates a new mint quote for the specified payment request
    ///
    /// Handles both Bolt11 and Bolt12 payment requests by:
    /// 1. Validating the request parameters
    /// 2. Creating an appropriate payment request via the payment processor
    /// 3. Storing the quote in the database
    /// 4. Broadcasting a notification about the new quote
    ///
    /// # Arguments
    /// * `mint_quote_request` - The request containing payment details
    ///
    /// # Returns
    /// * `MintQuoteResponse<QuoteId>` - Response with payment details if successful
    /// * `Error` - If the request is invalid or payment creation fails
    #[instrument(skip_all)]
    pub async fn get_mint_quote(
        &self,
        mint_quote_request: MintQuoteRequest,
    ) -> Result<MintQuoteResponse<QuoteId>, Error> {
        #[cfg(feature = "prometheus")]
        let metrics = super::MintMetricGuard::new("get_mint_quote");

        let result = async {
            // Use the new getters for cleaner code
            let unit = mint_quote_request.unit();
            #[cfg(not(target_arch = "wasm32"))]
            self.check_reserve_authority(&unit).await?;
            let amount = mint_quote_request.amount();
            let payment_method = mint_quote_request.payment_method();

            validate_custom_payment_method(&payment_method)?;

            // Validate the request before processing
            self.check_mint_request_acceptable(&mint_quote_request)
                .await?;

            // Extract pubkey using the getter
            let pubkey = mint_quote_request.pubkey();

            let payment_backend =
                self.get_payment_processor(unit.clone(), payment_method.clone())?;

            let quote_id = QuoteId::new();

            let payment_options = match mint_quote_request {
                MintQuoteRequest::Bolt11(bolt11_request) => {
                    if let Some(ref desc) = bolt11_request.description {
                        if desc.len() > MAX_REQUEST_FIELD_LEN {
                            return Err(Error::RequestFieldTooLarge {
                                field: "description".to_string(),
                                actual: desc.len(),
                                max: MAX_REQUEST_FIELD_LEN,
                            });
                        }
                    }

                    let mint_ttl = self.quote_ttl().await?.mint_ttl;

                    let quote_expiry = unix_time() + mint_ttl;

                    let settings = payment_backend.get_settings().await?;

                    let description = bolt11_request.description;

                    if let Some(ref bolt11_settings) = settings.bolt11 {
                        if description.is_some() && !bolt11_settings.invoice_description {
                            tracing::error!("Backend does not support invoice description");
                            return Err(Error::InvoiceDescriptionUnsupported);
                        }
                    }

                    let bolt11_options = Bolt11IncomingPaymentOptions {
                        description,
                        amount: bolt11_request.amount.with_unit(unit.clone()),
                        unix_expiry: Some(quote_expiry),
                    };

                    IncomingPaymentOptions::Bolt11(bolt11_options)
                }
                MintQuoteRequest::Bolt12(bolt12_request) => {
                    if let Some(ref desc) = bolt12_request.description {
                        if desc.len() > MAX_REQUEST_FIELD_LEN {
                            return Err(Error::RequestFieldTooLarge {
                                field: "description".to_string(),
                                actual: desc.len(),
                                max: MAX_REQUEST_FIELD_LEN,
                            });
                        }
                    }

                    let description = bolt12_request.description;

                    let mint_ttl = self.quote_ttl().await?.mint_ttl;
                    let quote_expiry = unix_time() + mint_ttl;

                    // Check that the backend supports offer descriptions
                    let settings = payment_backend.get_settings().await?;

                    if let Some(ref bolt12_settings) = settings.bolt12 {
                        if description.is_some() && !bolt12_settings.invoice_description {
                            tracing::error!("Backend does not support invoice description");
                            return Err(Error::InvoiceDescriptionUnsupported);
                        }
                    }

                    let bolt12_options = Bolt12IncomingPaymentOptions {
                        description,
                        amount: amount.map(|a| a.with_unit(unit.clone())),
                        unix_expiry: Some(quote_expiry),
                    };

                    IncomingPaymentOptions::Bolt12(Box::new(bolt12_options))
                }
                MintQuoteRequest::Custom { request, .. } => {
                    if let Some(ref desc) = request.description {
                        if desc.len() > MAX_REQUEST_FIELD_LEN {
                            return Err(Error::RequestFieldTooLarge {
                                field: "description".to_string(),
                                actual: desc.len(),
                                max: MAX_REQUEST_FIELD_LEN,
                            });
                        }
                    }

                    if !request.extra.is_null() {
                        let extra_str = request.extra.to_string();
                        if extra_str.len() > MAX_REQUEST_FIELD_LEN {
                            return Err(Error::RequestFieldTooLarge {
                                field: "extra".to_string(),
                                actual: extra_str.len(),
                                max: MAX_REQUEST_FIELD_LEN,
                            });
                        }
                    }

                    let mint_ttl = self.quote_ttl().await?.mint_ttl;
                    let quote_expiry = unix_time() + mint_ttl;

                    // Convert extra serde_json::Value to JSON string if not null
                    let extra_json = if request.extra.is_null() {
                        None
                    } else {
                        Some(request.extra.to_string())
                    };

                    let custom_options = CustomIncomingPaymentOptions {
                        method: payment_method.to_string(),
                        description: request.description,
                        amount: request.amount.map(|a| a.with_unit(unit.clone())),
                        unix_expiry: Some(quote_expiry),
                        extra_json,
                        quote_id: quote_id.clone(),
                        pubkey,
                    };

                    IncomingPaymentOptions::Custom(Box::new(custom_options))
                }
                MintQuoteRequest::Onchain(_) => {
                    IncomingPaymentOptions::Onchain(OnchainIncomingPaymentOptions {
                        quote_id: quote_id.clone(),
                    })
                }
            };

            let create_invoice_response = payment_backend
                .create_incoming_payment_request(payment_options)
                .await
                .map_err(|err| {
                    tracing::error!("Could not create invoice: {}", err);
                    Error::InvalidPaymentRequest
                })?;

            let now = unix_time();
            let quote = MintQuote::new(
                Some(quote_id),
                create_invoice_response.request.to_string(),
                unit.clone(),
                amount.map(|a| a.with_unit(unit.clone())),
                create_invoice_response.expiry.unwrap_or(0),
                create_invoice_response.request_lookup_id.clone(),
                pubkey,
                Amount::new(0, unit.clone()),
                Amount::new(0, unit.clone()),
                payment_method.clone(),
                now,
                now,
                vec![],
                vec![],
                Some(create_invoice_response.extra_json.unwrap_or_default()),
            );

            #[cfg(not(target_arch = "wasm32"))]
            let authority = self.check_reserve_authority(&unit).await?;
            let mut tx = self.localstore.begin_transaction().await?;
            #[cfg(not(target_arch = "wasm32"))]
            authority.lock(&mut tx).await?;
            tx.add_mint_quote(quote.clone()).await?;
            tx.commit().await?;

            tracing::info!(
                quote_id = %quote.id,
                method = %payment_method,
                unit = %unit,
                amount = ?amount,
                request_lookup_id = %create_invoice_response.request_lookup_id,
                expiry = quote.expiry,
                state = %quote.state(),
                "mint quote created and persisted",
            );

            if self.pubsub_manager.active_subscribers() > 0 {
                if payment_method.is_bolt11() {
                    let res: MintQuoteBolt11Response<QuoteId> = quote.clone().into();
                    self.pubsub_manager
                        .publish(NotificationPayload::MintQuoteBolt11Response(res));
                } else if payment_method.is_bolt12() {
                    let res: MintQuoteBolt12Response<QuoteId> = quote.clone().try_into()?;
                    self.pubsub_manager
                        .publish(NotificationPayload::MintQuoteBolt12Response(res));
                } else if payment_method.is_onchain() {
                    let res: MintQuoteOnchainResponse<QuoteId> = quote.clone().try_into()?;
                    self.pubsub_manager
                        .publish(NotificationPayload::MintQuoteOnchainResponse(res));
                }
            }

            quote.try_into()
        }
        .await;

        #[cfg(feature = "prometheus")]
        {
            metrics.record(result.is_ok());
        }

        result
    }

    /// Retrieves all mint quotes from the database
    ///
    /// # Returns
    /// * `Vec<MintQuote>` - List of all mint quotes
    /// * `Error` if database access fails
    #[instrument(skip_all)]
    pub async fn mint_quotes(&self) -> Result<Vec<MintQuote>, Error> {
        #[cfg(feature = "prometheus")]
        let metrics = super::MintMetricGuard::new("mint_quotes");

        let result = async {
            let quotes = self.localstore.get_mint_quotes().await?;
            Ok(quotes)
        }
        .await;

        #[cfg(feature = "prometheus")]
        {
            metrics.record(result.is_ok());
        }

        result
    }

    /// Marks a mint quote as paid based on the payment request ID
    ///
    /// Looks up the mint quote by the payment request ID and marks it as paid
    /// if found.
    ///
    /// # Arguments
    /// * `wait_payment_response` - Payment response containing payment details
    ///
    /// # Returns
    /// * `Ok(())` if the quote was found and updated
    /// * `Error` if the update fails
    #[instrument(skip_all)]
    pub async fn pay_mint_quote_for_request_id(
        &self,
        wait_payment_response: WaitPaymentResponse,
    ) -> Result<(), Error> {
        #[cfg(feature = "prometheus")]
        let metrics = super::MintMetricGuard::new("pay_mint_quote_for_request_id");
        let result = async {
            if wait_payment_response.payment_amount.value() == 0 {
                tracing::warn!(
                    "Received payment response with 0 amount with payment id {}.",
                    wait_payment_response.payment_id.to_string()
                );
                return Err(Error::AmountUndefined);
            }

            let mut tx = self.localstore.begin_transaction().await?;

            let should_notify = if let Ok(Some(mut mint_quote)) = tx
                .get_mint_quote_by_request_lookup_id(&wait_payment_response.payment_identifier)
                .await
            {
                let previous_state = mint_quote.state();
                let notify = self
                    .pay_mint_quote(&mut tx, &mut mint_quote, wait_payment_response)
                    .await?;
                if notify {
                    Some((mint_quote.clone(), mint_quote.amount_paid(), previous_state))
                } else {
                    None
                }
            } else {
                tracing::warn!(
                    "Could not get request for request lookup id {:?}.",
                    wait_payment_response.payment_identifier
                );
                None
            };

            tx.commit().await?;

            // Publish notification AFTER transaction commits
            if let Some((quote, amount_paid, previous_state)) = should_notify {
                tracing::info!(
                    quote_id = %quote.id,
                    method = %quote.payment_method,
                    unit = %quote.unit,
                    request_lookup_id = %quote.request_lookup_id,
                    previous_state = %previous_state,
                    new_state = %quote.state(),
                    amount_paid = %amount_paid,
                    amount_issued = %quote.amount_issued(),
                    amount_mintable = %quote.amount_mintable(),
                    "mint quote payment notification committed",
                );
                self.pubsub_manager.mint_quote_payment(&quote, amount_paid);
            }

            Ok(())
        }
        .await;

        #[cfg(feature = "prometheus")]
        {
            metrics.record(result.is_ok());
        }

        result
    }

    /// Marks a specific mint quote as paid
    ///
    /// Updates the mint quote with payment information and records it in the
    /// database within the given transaction.
    ///
    /// Returns `true` if a payment was recorded and a pubsub notification should
    /// be published **after** the enclosing transaction commits.
    ///
    /// # Arguments
    /// * `tx` - The database transaction to use
    /// * `mint_quote` - The mint quote to mark as paid
    /// * `wait_payment_response` - Payment response containing payment details
    ///
    /// # Returns
    /// * `Ok(true)` if a payment was recorded and notification should be sent
    /// * `Ok(false)` if no new payment was recorded
    /// * `Error` if the update fails
    #[instrument(skip_all)]
    pub async fn pay_mint_quote(
        &self,
        tx: &mut Box<dyn database::MintTransaction<database::Error> + Send + Sync>,
        mint_quote: &mut Acquired<MintQuote>,
        wait_payment_response: WaitPaymentResponse,
    ) -> Result<bool, Error> {
        #[cfg(feature = "prometheus")]
        let metrics = super::MintMetricGuard::new("pay_mint_quote");

        let result =
            async { Self::handle_mint_quote_payment(tx, mint_quote, wait_payment_response).await }
                .await;

        #[cfg(feature = "prometheus")]
        {
            metrics.record(result.is_ok());
        }

        result
    }

    /// Checks the status of a mint quote and updates it if necessary
    ///
    /// If the quote is unpaid, this will check if payment has been received.
    /// Returns the current state of the quote.
    ///
    /// # Arguments
    /// * `quote_id` - The UUID of the quote to check
    ///
    /// # Returns
    /// * `MintQuoteResponse<QuoteId>` - The current state of the quote
    /// * `Error` if the quote doesn't exist or checking fails
    #[instrument(skip(self))]
    pub async fn check_mint_quote(
        &self,
        quote_id: &QuoteId,
    ) -> Result<MintQuoteResponse<QuoteId>, Error> {
        #[cfg(feature = "prometheus")]
        let metrics = super::MintMetricGuard::new("check_mint_quote");
        let result: Result<MintQuoteResponse<QuoteId>, Error> = async {
            Ok(self
                .check_mint_quotes(std::slice::from_ref(quote_id), None)
                .await?
                .first()
                .ok_or(Error::UnknownQuote)?
                .to_owned())
        }
        .await;

        #[cfg(feature = "prometheus")]
        {
            metrics.record(result.is_ok());
        }

        result
    }

    /// Get the configured payment method for an existing mint quote.
    #[instrument(skip(self))]
    pub async fn get_mint_quote_method(&self, quote_id: &QuoteId) -> Result<PaymentMethod, Error> {
        let quote = self
            .localstore
            .get_mint_quote(quote_id)
            .await?
            .ok_or(Error::UnknownQuote)?;

        Ok(quote.payment_method)
    }

    /// Rejects a request whose quotes were not created for the route's payment
    /// method, so a caller cannot drive a quote through another method's
    /// endpoint.
    ///
    /// Auth is scoped per method, so this runs before any state work, and it
    /// lives on the mint so no transport carries its own copy. Callers that
    /// load the quotes anyway pass the method to the call that reads them
    /// instead ([`Mint::check_mint_quotes`]); this standalone form is for the
    /// callers that cannot, because minting has to verify the method before it
    /// issues and the NUT-19 cached routes before they compute a cache key.
    pub async fn ensure_mint_quote_methods<M>(
        &self,
        method: M,
        quote_ids: &[QuoteId],
    ) -> Result<(), Error>
    where
        M: Into<PaymentMethod>,
    {
        let method = method.into();

        for quote_id in quote_ids {
            if self.get_mint_quote_method(quote_id).await? != method {
                return Err(Error::InvalidPaymentMethod);
            }
        }

        Ok(())
    }

    /// Checks the status of multiple mint quotes (NUT-29 batch quote check)
    ///
    /// Validates that all quotes exist and returns their current states.
    /// Returns quotes in the same order as the input.
    ///
    /// # Arguments
    /// * `quote_ids` - The list of quote IDs to check
    /// * `expected_method` - When given, the payment method every quote must
    ///   have been created for, checked before any quote is touched
    ///
    /// # Returns
    /// * `Vec<MintQuoteResponse<QuoteId>>` - Current states of all quotes in order
    /// * `Error` if any quote doesn't exist
    ///
    /// Bounds only emptiness and duplicates, deliberately not the NUT-29 size
    /// limit: a caller must bound the list with
    /// [`Mint::validate_batch_quote_ids`] first. Reading `mint_info()` here
    /// instead would make the HTTP batch route pay that read twice and would
    /// reorder which error an over-size, duplicated batch gets back.
    ///
    /// Takes `expected_method` rather than leaving the caller to check the
    /// scoping separately, which cost a second read of every quote.
    #[instrument(skip(self))]
    pub async fn check_mint_quotes(
        &self,
        quote_ids: &[QuoteId],
        expected_method: Option<&PaymentMethod>,
    ) -> Result<Vec<MintQuoteResponse<QuoteId>>, Error> {
        #[cfg(feature = "prometheus")]
        let metrics = super::MintMetricGuard::new("check_mint_quotes");

        let result = async {
            if quote_ids.is_empty() {
                return Err(Error::UnknownQuote);
            }

            let unique_ids: std::collections::HashSet<_> = quote_ids.iter().collect();
            if unique_ids.len() != quote_ids.len() {
                return Err(Error::DuplicateQuoteIds);
            }

            let quotes = self
                .localstore
                .get_mint_quotes_by_ids(quote_ids)
                .await?
                .into_iter()
                .collect::<Option<Vec<_>>>()
                .ok_or(Error::UnknownQuote)?;

            if let Some(expected_method) = expected_method {
                if quotes
                    .iter()
                    .any(|quote| &quote.payment_method != expected_method)
                {
                    return Err(Error::InvalidPaymentMethod);
                }
            }

            let mut responses = Vec::with_capacity(quotes.len());

            for mut quote in quotes {
                self.check_mint_quote_paid(&mut quote).await?;

                responses.push(quote.try_into()?);
            }

            Ok(responses)
        }
        .await;

        #[cfg(feature = "prometheus")]
        {
            metrics.record(result.is_ok());
        }

        result
    }

    /// Enforces the NUT-29 batch bounds on a list of quote ids.
    ///
    /// Lives on the mint rather than in a route so every transport gets the
    /// configured limit, and so it can run before any per-quote database work:
    /// the callers that follow it load every quote in the list.
    pub async fn validate_batch_quote_ids(&self, quote_ids: &[QuoteId]) -> Result<(), Error> {
        let max_batch_size = self.mint_info().await?.nuts.nut29.max_batch_size;
        check_batch_ids(quote_ids, max_batch_size)
    }

    /// Processes a mint request to issue new tokens
    ///
    /// Supports both single (NUT-04) and batch (NUT-29) mint requests.
    /// For batch requests, all quotes must succeed or all fail (atomic).
    ///
    /// This function:
    /// 1. Validates the input structure via `MintInput::validate()`
    /// 2. Validates all quotes (existence, payment, state, amounts, signatures)
    /// 3. Signs the blinded messages
    /// 4. Atomically updates all quotes in a single transaction
    ///
    /// # Arguments
    /// * `input` - Either a single `MintRequest` or a batch `BatchMintRequest`
    ///
    /// # Returns
    /// * `MintResponse` - Response containing all blind signatures
    /// * `Error` if any validation fails or signing fails
    #[instrument(skip_all)]
    pub async fn process_mint_request(&self, input: MintInput) -> Result<MintResponse, Error> {
        #[cfg(feature = "prometheus")]
        let metrics = super::MintMetricGuard::new("process_mint_request");

        let result = async {
            // Phase 1: Validate input structure
            input.validate()?;

            let nut29_settings = if let MintInput::Batch(batch) = &input {
                let mint_info = self.mint_info().await?;
                let settings = mint_info.nuts.nut29;

                if settings.is_empty() {
                    return Err(Error::UnsupportedPaymentMethod);
                }

                check_batch_ids(&batch.quotes, settings.max_batch_size)?;

                Some(settings)
            } else {
                None
            };

            let quote_entries = input.quote_entries();
            let quote_ids = input.quote_ids();

            // A request's outputs are all v3 or all pre-v3 (NUT-04). v3
            // outputs mint as a transaction: each quote input signs its
            // input digest.
            let v3_outputs = v3_output_request(input.outputs())?;

            // Verify outputs (keyset, unique blinded secrets, etc.). Pre-v3
            // outputs targeting an inactive non-expired keyset may still redeem
            // an existing unlocked quote after the unit rotated to v3; check
            // that the loaded quotes are unlocked below.
            let (outputs_amount, requires_unlocked_quotes) =
                match self.verify_outputs(input.outputs()) {
                    Ok(verification) => (verification.amount, false),
                    Err(Error::InactiveKeyset) if !v3_outputs => {
                        let verification = self
                            .verify_outputs_with_policy(input.outputs(), true)
                            .inspect_err(|_| {
                            tracing::debug!("Could not verify mint outputs");
                        })?;
                        (verification.amount, true)
                    }
                    Err(err) => {
                        tracing::debug!("Could not verify mint outputs");
                        return Err(err);
                    }
                };

            // Fetch all quotes
            let mut quote_map = std::collections::HashMap::new();
            for quote_id in &quote_ids {
                let mut mint_quote = self
                    .localstore
                    .get_mint_quote(quote_id)
                    .await?
                    .ok_or(Error::UnknownQuote)?;
                self.check_mint_quote_paid(&mut mint_quote).await?;
                quote_map.insert(quote_id.clone(), mint_quote);
            }

            if requires_unlocked_quotes && !quote_map.values().all(|quote| quote.pubkey.is_none()) {
                return Err(Error::InactiveKeyset);
            }

            // Validate all quotes have the same payment method and currency unit
            let Some(first_quote) = quote_map.values().next() else {
                return Err(Error::UnknownQuote);
            };
            let batch_method = first_quote.payment_method.clone();
            let batch_unit = first_quote.unit.clone();
            for (quote_id, quote) in &quote_map {
                if quote.payment_method != batch_method {
                    tracing::error!(
                        "Quote {} has payment method {} but expected {}",
                        quote_id,
                        quote.payment_method,
                        batch_method
                    );
                    return Err(Error::InvalidPaymentMethod);
                }
                if quote.unit != batch_unit {
                    tracing::error!(
                        "Quote {} has unit {} but expected {}",
                        quote_id,
                        quote.unit,
                        batch_unit
                    );
                    return Err(Error::UnitMismatch);
                }
            }

            if let Some(settings) = &nut29_settings {
                if let Some(methods) = &settings.methods {
                    let method = batch_method.to_string();
                    if !methods.iter().any(|configured| configured == &method) {
                        return Err(Error::UnsupportedPaymentMethod);
                    }
                }
            }

            // Phase 2: Per-quote validation
            let mut total_expected_value: u64 = 0;
            let mut expected_amounts: std::collections::HashMap<QuoteId, Amount<CurrencyUnit>> =
                std::collections::HashMap::new();

            for entry in &quote_entries {
                let mint_quote = quote_map.get(&entry.quote_id).ok_or(Error::UnknownQuote)?;

                // Validate quote state
                match mint_quote.state() {
                    MintQuoteState::Unpaid => {
                        return Err(Error::UnpaidQuote);
                    }
                    MintQuoteState::Issued => {
                        if mint_quote.payment_method.is_bolt12()
                            && mint_quote.amount_paid() > mint_quote.amount_issued()
                        {
                            tracing::warn!(
                                "Mint quote {} should have been set to issued upon new payment",
                                entry.quote_id
                            );
                        }
                        return Err(Error::IssuedQuote);
                    }
                    MintQuoteState::Paid => (),
                }

                // The batch `quote_amounts` entry is the amount issued from this
                // quote (and the amount a v3 quote witness commits); without one,
                // bolt11 issues the quote amount and other methods what is mintable.
                let expected_amount = match entry.expected_amount {
                    Some(expected) => Amount::new(expected, mint_quote.unit.clone()),
                    None if mint_quote.payment_method.is_bolt11() => {
                        mint_quote.amount.clone().ok_or(Error::AmountUndefined)?
                    }
                    None => mint_quote.amount_mintable(),
                };

                // bolt11 is all or nothing
                if mint_quote.payment_method.is_bolt11()
                    && Some(&expected_amount) != mint_quote.amount.as_ref()
                {
                    tracing::error!(
                        "Quote {} expected amount {} is not its bolt11 amount",
                        entry.quote_id,
                        expected_amount
                    );
                    return Err(Error::TransactionUnbalanced(
                        mint_quote.amount.as_ref().map_or(0, |a| a.value()),
                        expected_amount.value(),
                        0,
                    ));
                }

                // Validate the expected amount does not exceed what is actually mintable
                let mintable = mint_quote.amount_mintable();
                if expected_amount > mintable {
                    tracing::error!(
                        "Quote {} expected amount {} exceeds mintable {}",
                        entry.quote_id,
                        expected_amount,
                        mintable
                    );
                    return Err(Error::TransactionUnbalanced(
                        mintable.value(),
                        expected_amount.value(),
                        0,
                    ));
                }

                if expected_amount == Amount::new(0, mint_quote.unit.clone()) {
                    tracing::error!("Quote {} has no mintable amount", entry.quote_id);
                    return Err(Error::UnpaidQuote);
                }

                // Validate bolt12 pubkey requirement
                if mint_quote.payment_method.is_bolt12() && mint_quote.pubkey.is_none() {
                    tracing::warn!(
                        "Bolt12 mint quote {} created without pubkey",
                        entry.quote_id
                    );
                    return Err(Error::SignatureMissingOrInvalid);
                }

                // v3 outputs need a locked quote; its witness is verified
                // before signing and again inside the database transaction,
                // against the locked quote state the transcript binds.
                if v3_outputs {
                    if mint_quote.pubkey.is_none() {
                        return Err(Error::PubkeyRequired);
                    }
                } else if let Some(ref pubkey) = mint_quote.pubkey {
                    match &input {
                        MintInput::Single(request) => request
                            .verify_signature(*pubkey)
                            .map_err(|_| Error::SignatureMissingOrInvalid)?,
                        MintInput::Batch(request) => {
                            let signature = entry
                                .signature
                                .as_ref()
                                .ok_or(Error::SignatureMissingOrInvalid)?;

                            request
                                .verify_quote_signature(&entry.quote_id, signature, pubkey)
                                .map_err(|_| Error::SignatureMissingOrInvalid)?;
                        }
                    }
                } else if entry.signature.is_some() {
                    // Quote is unlocked but signature was provided
                    return Err(Error::SignatureMissingOrInvalid);
                }

                total_expected_value = total_expected_value
                    .checked_add(expected_amount.value())
                    .ok_or(Error::AmountOverflow)?;
                expected_amounts.insert(entry.quote_id.clone(), expected_amount);
            }

            // Phase 3: Amount validation
            ensure_cdk!(outputs_amount.unit() == &batch_unit, Error::UnsupportedUnit);

            if batch_method.is_onchain() {
                let mint_info = self.mint_info().await?;
                let settings = mint_info
                    .nuts
                    .nut04
                    .get_settings(&batch_unit, &batch_method)
                    .ok_or(Error::UnsupportedUnit)?;

                let min_amount = settings.min_amount;
                let max_amount = settings.max_amount;
                let operation_amount: Amount = outputs_amount.clone().into();
                let is_above_max =
                    max_amount.is_some_and(|max_amount| operation_amount > max_amount);
                let is_below_min =
                    min_amount.is_some_and(|min_amount| operation_amount < min_amount);

                ensure_cdk!(
                    !(is_above_max || is_below_min),
                    Error::AmountOutofLimitRange(
                        min_amount.unwrap_or_default(),
                        max_amount.unwrap_or_default(),
                        operation_amount,
                    )
                );
            }

            if outputs_amount.value() > total_expected_value {
                return Err(Error::TransactionUnbalanced(
                    total_expected_value,
                    outputs_amount.value(),
                    0,
                ));
            }

            if outputs_amount.value() < total_expected_value {
                // If it is a single quote and not bolt11 we allow the outputs to be less than the total paid
                // This is to handle the case where a quote is paid multiple times or more than the quote amount
                let is_partial_allowed = !input.is_batch() && !batch_method.is_bolt11();

                if !is_partial_allowed {
                    return Err(Error::TransactionUnbalanced(
                        total_expected_value,
                        outputs_amount.value(),
                        0,
                    ));
                }

                tracing::info!(
                    "Partial mint allowed for single non-bolt11 quote: {} < {}",
                    outputs_amount.value(),
                    total_expected_value
                );
            }

            // Verify v3 quote witnesses against the quotes as read so far, on
            // the work pool and before blind signing. Phase 5 checks under the
            // lock that the quotes still bind what was verified here.
            let v3_quote_states = match v3_outputs {
                true => {
                    check_v3_quote_witness_lens(&quote_entries)?;
                    let states = v3_quote_input_states(
                        quote_ids.iter().map(|quote_id| quote_map.get(quote_id)),
                    )?;
                    let transaction = match &input {
                        MintInput::Single(request) => {
                            request.transaction(states.first().ok_or(Error::UnknownQuote)?)?
                        }
                        MintInput::Batch(request) => request.transaction(&states)?,
                    };
                    let entries = quote_entries.clone();
                    self.run_bounded(move || verify_v3_quote_inputs(&transaction, &entries))
                        .await??;
                    Some(states)
                }
                false => None,
            };

            #[cfg(not(target_arch = "wasm32"))]
            self.check_reserve_authority(outputs_amount.unit()).await?;

            // Phase 4: Generate blind signatures (stateless, safe outside transaction).
            // Nothing is reserved until Phase 5, so an overloaded signatory may
            // refuse and the client retries the whole request.
            let all_blind_signatures = self
                .blind_sign(input.outputs().to_vec(), Admission::Bounded)
                .await?;
            let blinded_secrets = input
                .outputs()
                .iter()
                .map(|p| p.blinded_secret)
                .collect::<Vec<DhkePoint>>();

            #[cfg(not(target_arch = "wasm32"))]
            let authority = self.check_reserve_authority(outputs_amount.unit()).await?;
            // Phase 5: Atomic database transaction
            let mut tx = self.localstore.begin_transaction().await?;

            // Acquire every quote row in one ordered query before taking any other
            // locks. The database returns the quotes in request order, while locking
            // them by ID, so reversed batch requests cannot deadlock each other.
            let locked_quotes = tx.get_mint_quotes_by_ids(&quote_ids).await?;
            #[cfg(not(target_arch = "wasm32"))]
            authority.lock(&mut tx).await?;
            let mut issuance_events = Vec::with_capacity(quote_ids.len());

            // The witnesses sign each quote's lock key and `amount_issued`,
            // so they hold for the locked quotes exactly when those match.
            if let Some(verified) = &v3_quote_states {
                let unchanged =
                    v3_quote_input_states(locked_quotes.iter().map(|quote| quote.as_deref()))
                        .map(|locked| locked == *verified);
                match unchanged {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::debug!(
                            "v3 mint rejected: quote changed after its witness was verified"
                        );
                        tx.rollback().await?;
                        return Err(Error::SignatureMissingOrInvalid);
                    }
                    Err(err) => {
                        tx.rollback().await?;
                        return Err(err);
                    }
                }
            }

            // For batch minting, outputs are shared across all quotes and should be persisted once.
            if input.is_batch() {
                let batch_operation =
                    Operation::new_batch_mint(outputs_amount.clone().into(), batch_method.clone());
                tx.add_blinded_messages(None, input.outputs(), &batch_operation)
                    .await
                    .map_err(Mint::map_add_blinded_messages_error)?;
                tx.add_blind_signatures(&blinded_secrets, &all_blind_signatures, None)
                    .await?;
                let fee_by_keyset = std::collections::HashMap::new();
                tx.add_completed_operation(&batch_operation, &fee_by_keyset)
                    .await?;
            }

            for (quote_id, mint_quote) in quote_ids.iter().zip(locked_quotes) {
                let mut mint_quote = mint_quote.ok_or(Error::UnknownQuote)?;

                // Re-validate state within transaction (protects against race conditions)
                match mint_quote.state() {
                    MintQuoteState::Unpaid => {
                        return Err(Error::UnpaidQuote);
                    }
                    MintQuoteState::Issued => {
                        return Err(Error::IssuedQuote);
                    }
                    MintQuoteState::Paid => (),
                }

                let amount_issued = if input.is_batch() {
                    // For batch: each quote is issued for its expected amount
                    // (outputs are shared, not split per-quote)
                    expected_amounts
                        .get(quote_id)
                        .cloned()
                        .ok_or(Error::UnknownQuote)?
                } else {
                    // For single: issued amount = total outputs amount
                    outputs_amount.clone()
                };

                let operation = Operation::new_mint(
                    amount_issued.clone().into(),
                    mint_quote.payment_method.clone(),
                );

                if !input.is_batch() {
                    tx.add_blinded_messages(Some(quote_id), input.outputs(), &operation)
                        .await
                        .map_err(Mint::map_add_blinded_messages_error)?;

                    tx.add_blind_signatures(
                        &blinded_secrets,
                        &all_blind_signatures,
                        Some(quote_id.clone()),
                    )
                    .await?;
                }

                mint_quote.add_issuance(amount_issued)?;
                tx.update_mint_quote(&mut mint_quote).await?;
                issuance_events.push(mint_quote.clone());

                // Mint operations have no input fees
                // Only persist operation for non-batch mints (batch operations are persisted above)
                if !input.is_batch() {
                    let fee_by_keyset = std::collections::HashMap::new();
                    tx.add_completed_operation(&operation, &fee_by_keyset)
                        .await?;
                }
            }

            tx.commit().await?;

            for mint_quote in &issuance_events {
                tracing::info!(
                    quote_id = %mint_quote.id,
                    method = %mint_quote.payment_method,
                    unit = %mint_quote.unit,
                    request_lookup_id = %mint_quote.request_lookup_id,
                    new_state = %mint_quote.state(),
                    amount_paid = %mint_quote.amount_paid(),
                    amount_issued = %mint_quote.amount_issued(),
                    amount_mintable = %mint_quote.amount_mintable(),
                    "mint quote issuance committed",
                );
                self.pubsub_manager
                    .mint_quote_issue(mint_quote, mint_quote.amount_issued());
            }

            Ok(MintResponse {
                signatures: all_blind_signatures,
            })
        }
        .await;

        #[cfg(feature = "prometheus")]
        {
            metrics.record(result.is_ok());
        }
        result
    }
}

#[cfg(test)]
mod batch_mint_tests {
    use std::collections::{HashMap, HashSet};
    use std::pin::Pin;
    use std::str::FromStr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use async_trait::async_trait;
    use bip39::Mnemonic;
    use cdk_common::amount::SplitTarget;
    use cdk_common::mint::{MintQuote, Operation};
    use cdk_common::nut00::KnownMethod;
    use cdk_common::nuts::{BlindedMessage, PreMintSecrets};
    use cdk_common::payment::{
        self, CreateIncomingPaymentResponse, Event, IncomingPaymentOptions, MakePaymentResponse,
        MintPayment, OnchainSettings, OutgoingPaymentOptions, PaymentIdentifier,
        PaymentQuoteResponse, SettingsResponse, WaitPaymentResponse,
    };
    use cdk_common::{
        Amount, BatchMintRequest, CurrencyUnit, Error, MintQuoteBolt11Request,
        MintQuoteBolt11Response, MintQuoteBolt12Request, MintQuoteBolt12Response,
        MintQuoteCustomRequest, MintQuoteState, MintRequest, PaymentMethod, PublicKey, QuoteId,
    };
    use cdk_fake_wallet::FakeWallet;
    use futures::Stream;
    use lightning::offers::offer::Offer;
    use tokio::time::sleep;

    use super::check_batch_ids;
    use crate::mint::payment_backend::MINT_QUOTE_PAYMENT_CHECK_INTERVAL_SECS;
    use crate::mint::verification::MAX_CUSTOM_PAYMENT_METHOD_LEN;
    use crate::mint::{Mint, MintBuilder, MintMeltLimits, MintQuoteRequest};
    use crate::types::{FeeReserve, QuoteTTL};

    struct QuoteTestBackend {
        unit: CurrencyUnit,
        confirmations: u32,
        check_count: Arc<AtomicUsize>,
        invoice_count: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl MintPayment for QuoteTestBackend {
        type Err = payment::Error;

        async fn get_settings(&self) -> Result<SettingsResponse, Self::Err> {
            Ok(SettingsResponse {
                unit: self.unit.to_string(),
                bolt11: Some(payment::Bolt11Settings {
                    mpp: false,
                    amountless: false,
                    invoice_description: false,
                }),
                bolt12: None,
                onchain: Some(OnchainSettings {
                    confirmations: self.confirmations,
                    min_receive_amount_sat: 0,
                    min_send_amount_sat: 0,
                }),
                custom: HashMap::new(),
            })
        }

        async fn create_incoming_payment_request(
            &self,
            options: IncomingPaymentOptions,
        ) -> Result<CreateIncomingPaymentResponse, Self::Err> {
            let IncomingPaymentOptions::Bolt11(options) = options else {
                return Err(payment::Error::UnsupportedPaymentOption);
            };
            self.invoice_count.fetch_add(1, Ordering::Relaxed);
            let id = QuoteId::new();
            Ok(CreateIncomingPaymentResponse {
                request: format!("test-invoice-{id}"),
                request_lookup_id: PaymentIdentifier::QuoteId(id),
                expiry: options.unix_expiry,
                extra_json: None,
            })
        }

        async fn get_payment_quote(
            &self,
            _unit: &CurrencyUnit,
            _options: OutgoingPaymentOptions,
        ) -> Result<PaymentQuoteResponse, Self::Err> {
            Err(payment::Error::UnsupportedPaymentOption)
        }

        async fn make_payment(
            &self,
            _unit: &CurrencyUnit,
            _options: OutgoingPaymentOptions,
        ) -> Result<MakePaymentResponse, Self::Err> {
            Err(payment::Error::UnsupportedPaymentOption)
        }

        async fn wait_payment_event(
            &self,
        ) -> Result<Pin<Box<dyn Stream<Item = Event> + Send>>, Self::Err> {
            Ok(Box::pin(futures::stream::pending()))
        }

        fn is_payment_event_stream_active(&self) -> bool {
            false
        }

        fn cancel_payment_event_stream(&self) {}

        async fn check_incoming_payment_status(
            &self,
            _payment_identifier: &PaymentIdentifier,
        ) -> Result<Vec<WaitPaymentResponse>, Self::Err> {
            self.check_count.fetch_add(1, Ordering::Relaxed);
            Ok(Vec::new())
        }

        async fn check_outgoing_payment(
            &self,
            _payment_identifier: &PaymentIdentifier,
        ) -> Result<MakePaymentResponse, Self::Err> {
            Err(payment::Error::UnsupportedPaymentOption)
        }
    }

    async fn create_test_mint() -> Arc<Mint> {
        create_test_mint_with_onchain_limits(1, 10_000).await
    }

    #[test]
    fn mint_outputs_must_share_one_version() {
        use cdk_common::dhke::blind_secret;
        use cdk_common::nuts::nut02::KeySetVersion;
        use cdk_common::secret::Secret;

        use super::v3_output_request;

        let output = |version: KeySetVersion| {
            let id =
                cdk_common::Id::from_bytes(&[[version.to_byte()].as_slice(), &[1; 32]].concat())
                    .unwrap();
            let (secret, _) = Secret::generate_for_version(version);
            let (blinded, _) = blind_secret(&secret, None, version).unwrap();
            BlindedMessage::new(Amount::from(1), id, blinded)
        };
        let v3 = output(KeySetVersion::Version02);
        let v2 = output(KeySetVersion::Version01);
        assert!(!v3_output_request(&[]).unwrap());
        assert!(!v3_output_request(std::slice::from_ref(&v2)).unwrap());
        assert!(v3_output_request(&[v3.clone(), v3.clone()]).unwrap());
        assert!(matches!(
            v3_output_request(&[v3, v2]),
            Err(Error::MixedOutputVersions)
        ));
    }

    #[tokio::test]
    async fn mint_quote_requires_pubkey_only_for_active_v3_unit() {
        use cdk_common::error::ErrorResponse;
        use cdk_common::nuts::{KeySetVersion, SecretKey};

        let db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
        let mut builder =
            MintBuilder::new(db.clone()).with_pubkey(SecretKey::generate().public_key());
        let invoice_count = Arc::<AtomicUsize>::default();
        for unit in [CurrencyUnit::Sat, CurrencyUnit::Msat] {
            let backend = QuoteTestBackend {
                unit: unit.clone(),
                confirmations: 1,
                check_count: Arc::default(),
                invoice_count: invoice_count.clone(),
            };
            builder
                .add_payment_processor(
                    unit,
                    PaymentMethod::Known(KnownMethod::Bolt11),
                    MintMeltLimits::new(1, 10_000),
                    Arc::new(backend),
                )
                .await
                .unwrap();
        }
        let mint = builder.build_with_seed(db, &[42; 64]).await.unwrap();
        mint.rotate_keyset_by_version(
            CurrencyUnit::Sat,
            vec![1, 2, 4, 8],
            0,
            KeySetVersion::Version02,
            None,
        )
        .await
        .unwrap();

        let request = |unit, pubkey| {
            MintQuoteRequest::Bolt11(MintQuoteBolt11Request {
                amount: 8.into(),
                unit,
                description: None,
                pubkey,
            })
        };
        let err = mint
            .get_mint_quote(request(CurrencyUnit::Sat, None))
            .await
            .unwrap_err();
        assert_eq!(ErrorResponse::from(err).code.to_code(), 20009);
        assert_eq!(invoice_count.load(Ordering::Relaxed), 0);
        assert!(mint.mint_quotes().await.unwrap().is_empty());

        mint.get_mint_quote(request(
            CurrencyUnit::Sat,
            Some(SecretKey::generate().public_key()),
        ))
        .await
        .unwrap();
        mint.get_mint_quote(request(CurrencyUnit::Msat, None))
            .await
            .unwrap();
        assert_eq!(invoice_count.load(Ordering::Relaxed), 2);
        assert_eq!(mint.mint_quotes().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn unlocked_quote_created_before_v3_rotation_can_still_be_claimed() {
        use cdk_common::amount::{FeeAndAmounts, SplitTarget};
        use cdk_common::nuts::{KeySetVersion, MintRequest, PreMintSecrets};
        use cdk_common::SecretKey;

        use crate::mint::{MintInput, MintQuoteResponse};

        let mint = create_test_mint().await;

        let pre_v3_keyset_id = mint
            .pubkeys()
            .keysets
            .iter()
            .find(|ks| {
                ks.unit == CurrencyUnit::Sat && ks.id.get_version() != KeySetVersion::Version02
            })
            .expect("initial pre-v3 sat keyset")
            .id;

        // Create an unlocked quote while the pre-v3 keyset is active.
        let unlocked_quote = match mint
            .get_mint_quote(MintQuoteRequest::Bolt11(MintQuoteBolt11Request {
                amount: 8.into(),
                unit: CurrencyUnit::Sat,
                description: None,
                pubkey: None,
            }))
            .await
            .unwrap()
        {
            MintQuoteResponse::Bolt11(resp) => resp.quote,
            other => panic!("expected bolt11 quote, got {other:?}"),
        };

        // Also create a locked quote before rotation to verify inactive pre-v3
        // outputs remain refused for locked quotes.
        let locked_key = SecretKey::generate();
        let locked_quote = match mint
            .get_mint_quote(MintQuoteRequest::Bolt11(MintQuoteBolt11Request {
                amount: 8.into(),
                unit: CurrencyUnit::Sat,
                description: None,
                pubkey: Some(locked_key.public_key()),
            }))
            .await
            .unwrap()
        {
            MintQuoteResponse::Bolt11(resp) => resp.quote,
            other => panic!("expected bolt11 quote, got {other:?}"),
        };

        // Rotate sat to v3 (deactivating the pre-v3 keyset).
        let v3_keyset = mint
            .rotate_keyset_by_version(
                CurrencyUnit::Sat,
                vec![1, 2, 4, 8],
                0,
                KeySetVersion::Version02,
                None,
            )
            .await
            .unwrap();

        // Mark both quotes paid after rotation (late payment scenario).
        for quote_id in [&unlocked_quote, &locked_quote] {
            let mut tx = mint.localstore().begin_transaction().await.unwrap();
            let mut quote = tx.get_mint_quote(quote_id).await.unwrap().unwrap();
            quote
                .add_payment(
                    Amount::new(8, CurrencyUnit::Sat),
                    format!("pay-{quote_id}"),
                    None,
                )
                .unwrap();
            tx.update_mint_quote(&mut quote).await.unwrap();
            tx.commit().await.unwrap();
        }

        let fee_and_amounts = FeeAndAmounts::from((0, vec![1, 2, 4, 8]));

        // Claiming the unlocked quote onto v3 is still refused (NUT-04).
        let v3_premint = PreMintSecrets::from_seed(
            v3_keyset.id,
            0,
            &[9; 64],
            cdk_common::Amount::from(8),
            &SplitTarget::None,
            &fee_and_amounts,
        )
        .unwrap();
        let v3_err = mint
            .process_mint_request(MintInput::Single(MintRequest {
                quote: unlocked_quote.clone(),
                outputs: v3_premint.blinded_messages(),
                signature: None,
            }))
            .await
            .unwrap_err();
        assert!(matches!(v3_err, Error::PubkeyRequired));

        // Claiming a locked quote onto the inactive pre-v3 keyset is still refused.
        let legacy_locked_premint = PreMintSecrets::random(
            pre_v3_keyset_id,
            cdk_common::Amount::from(8),
            &SplitTarget::None,
            &fee_and_amounts,
        )
        .unwrap();
        let mut locked_req = MintRequest {
            quote: locked_quote,
            outputs: legacy_locked_premint.blinded_messages(),
            signature: None,
        };
        locked_req.sign(&locked_key).unwrap();
        let locked_err = mint
            .process_mint_request(MintInput::Single(locked_req))
            .await
            .unwrap_err();
        assert!(matches!(locked_err, Error::InactiveKeyset));

        // Claiming the pre-rotation unlocked quote onto the non-expired pre-v3 keyset succeeds.
        let legacy_premint = PreMintSecrets::random(
            pre_v3_keyset_id,
            cdk_common::Amount::from(8),
            &SplitTarget::None,
            &fee_and_amounts,
        )
        .unwrap();
        let response = mint
            .process_mint_request(MintInput::Single(MintRequest {
                quote: unlocked_quote,
                outputs: legacy_premint.blinded_messages(),
                signature: None,
            }))
            .await
            .unwrap();
        assert_eq!(response.signatures.len(), legacy_premint.len());
    }

    #[tokio::test]
    async fn custom_mint_quote_method_must_fit_subscription_kind() {
        let mint = create_test_mint().await;
        let method = "a".repeat(MAX_CUSTOM_PAYMENT_METHOD_LEN + 1);
        let err = mint
            .get_mint_quote(MintQuoteRequest::Custom {
                method: PaymentMethod::from(method),
                request: MintQuoteCustomRequest {
                    amount: None,
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                    extra: serde_json::Value::Null,
                },
            })
            .await
            .expect_err("oversized custom method");

        assert!(matches!(
            err,
            Error::RequestFieldTooLarge {
                field,
                actual,
                max,
            } if field == "method"
                && actual == MAX_CUSTOM_PAYMENT_METHOD_LEN + 1
                && max == MAX_CUSTOM_PAYMENT_METHOD_LEN
        ));
    }

    async fn create_test_mint_with_onchain_limits(onchain_min: u64, onchain_max: u64) -> Arc<Mint> {
        create_test_mint_with_onchain_limits_and_counter(onchain_min, onchain_max)
            .await
            .0
    }

    async fn create_test_mint_with_onchain_limits_and_counter(
        onchain_min: u64,
        onchain_max: u64,
    ) -> (Arc<Mint>, Arc<AtomicUsize>) {
        let db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());

        let mut mint_builder = MintBuilder::new(db.clone());

        let fee_reserve = FeeReserve {
            min_fee_reserve: 1.into(),
            percent_fee_reserve: 1.0,
        };

        let fake_payment_backend = Arc::new(FakeWallet::new(
            fee_reserve.clone(),
            HashMap::default(),
            HashSet::default(),
            2,
            CurrencyUnit::Sat,
        ));

        mint_builder
            .add_payment_processor(
                CurrencyUnit::Sat,
                PaymentMethod::Known(KnownMethod::Bolt11),
                MintMeltLimits::new(1, 10_000),
                fake_payment_backend.clone(),
            )
            .await
            .unwrap();

        mint_builder
            .add_payment_processor(
                CurrencyUnit::Sat,
                PaymentMethod::Known(KnownMethod::Bolt12),
                MintMeltLimits::new(1, 10_000),
                fake_payment_backend,
            )
            .await
            .unwrap();

        let onchain_check_count = Arc::new(AtomicUsize::new(0));
        let onchain_backend = QuoteTestBackend {
            unit: CurrencyUnit::Sat,
            confirmations: 1,
            check_count: onchain_check_count.clone(),
            invoice_count: Arc::default(),
        };

        mint_builder
            .add_payment_processor(
                CurrencyUnit::Sat,
                PaymentMethod::Known(KnownMethod::Onchain),
                MintMeltLimits::new(onchain_min, onchain_max),
                Arc::new(onchain_backend),
            )
            .await
            .unwrap();

        let mnemonic = Mnemonic::generate(12).unwrap();

        mint_builder = mint_builder
            .with_name("test mint".to_string())
            .with_description("test mint for unit tests".to_string())
            .with_urls(vec!["https://test-mint".to_string()])
            .with_batch_minting(None, Some(vec!["bolt11".to_string()]));

        let quote_ttl = QuoteTTL::new(10000, 10000);

        let mint = mint_builder
            .build_with_seed(db.clone(), &mnemonic.to_seed_normalized(""))
            .await
            .unwrap();

        mint.set_quote_ttl(quote_ttl).await.unwrap();

        mint.start().await.unwrap();

        (mint, onchain_check_count)
    }

    #[tokio::test]
    async fn repeated_quote_status_checks_throttle_payment_backend() {
        let (mint, check_count) = create_test_mint_with_onchain_limits_and_counter(1, 10_000).await;
        let quote_id = QuoteId::new();
        let now = cdk_common::util::unix_time();
        let pubkey = PublicKey::from_hex(
            "03d56ce4e446a85bbdaa547b4ec2b073d40ff802831352b8272b7dd7a4de5a7cac",
        )
        .expect("test public key");
        let quote = MintQuote::new(
            Some(quote_id.clone()),
            "bc1qxy2kgdygjrsqtzq2n0yrf2493p83kkfjhx0wlh".to_string(),
            CurrencyUnit::Sat,
            None,
            0,
            PaymentIdentifier::QuoteId(quote_id.clone()),
            Some(pubkey),
            Amount::new(0, CurrencyUnit::Sat),
            Amount::new(0, CurrencyUnit::Sat),
            PaymentMethod::Known(KnownMethod::Onchain),
            now,
            now,
            vec![],
            vec![],
            None,
        );

        let mut tx = mint.localstore().begin_transaction().await.unwrap();
        tx.add_mint_quote(quote).await.unwrap();
        tx.commit().await.unwrap();

        let (first, second) = tokio::join!(
            mint.check_mint_quote(&quote_id),
            mint.check_mint_quote(&quote_id)
        );
        first.expect("first quote status check");
        second.expect("second quote status check");

        assert_eq!(check_count.load(Ordering::Relaxed), 1);
        let last_checked = mint
            .localstore()
            .get_mint_quote(&quote_id)
            .await
            .unwrap()
            .expect("stored quote")
            .last_checked();
        assert!(last_checked >= now);
        assert!(!mint
            .localstore()
            .try_update_mint_quote_last_checked(
                &quote_id,
                last_checked + MINT_QUOTE_PAYMENT_CHECK_INTERVAL_SECS,
                MINT_QUOTE_PAYMENT_CHECK_INTERVAL_SECS,
            )
            .await
            .unwrap());
        assert!(mint
            .localstore()
            .try_update_mint_quote_last_checked(
                &quote_id,
                last_checked + MINT_QUOTE_PAYMENT_CHECK_INTERVAL_SECS + 1,
                MINT_QUOTE_PAYMENT_CHECK_INTERVAL_SECS,
            )
            .await
            .unwrap());
    }

    async fn configure_nut29(
        mint: &Mint,
        max_batch_size: Option<u64>,
        methods: Option<Vec<String>>,
    ) {
        let mut mint_info = mint.mint_info().await.unwrap();
        mint_info.nuts.nut29 = cdk_common::nut29::Settings::new(max_batch_size, methods);
        mint.set_mint_info(mint_info).await.unwrap();
    }

    async fn wait_for_quote_paid(mint: &Mint, quote_id: &QuoteId) {
        loop {
            let check = mint
                .check_mint_quotes(std::slice::from_ref(quote_id), None)
                .await
                .unwrap();
            if let cdk_common::MintQuoteResponse::Bolt11(quote) = &check[0] {
                if quote.state == MintQuoteState::Paid {
                    break;
                }
            }
            sleep(std::time::Duration::from_secs(1)).await;
        }
    }

    async fn add_paid_onchain_mint_quote(mint: &Mint, paid_amount: u64) -> QuoteId {
        let quote_id = QuoteId::new();
        let now = cdk_common::util::unix_time();
        let quote = MintQuote::new(
            Some(quote_id.clone()),
            "bc1qxy2kgdygjrsqtzq2n0yrf2493p83kkfjhx0wlh".to_string(),
            CurrencyUnit::Sat,
            None,
            0,
            PaymentIdentifier::QuoteId(quote_id.clone()),
            None,
            Amount::new(0, CurrencyUnit::Sat),
            Amount::new(0, CurrencyUnit::Sat),
            PaymentMethod::Known(KnownMethod::Onchain),
            now,
            now,
            vec![],
            vec![],
            None,
        );

        let mut tx = mint.localstore().begin_transaction().await.unwrap();
        let mut quote = tx.add_mint_quote(quote).await.unwrap();
        quote
            .add_payment(
                Amount::new(paid_amount, CurrencyUnit::Sat),
                "onchain-test-payment".to_string(),
                None,
            )
            .unwrap();
        tx.update_mint_quote(&mut quote).await.unwrap();
        tx.commit().await.unwrap();

        quote_id
    }

    fn mint_request_for_amount(mint: &Mint, quote: QuoteId, amount: u64) -> MintRequest<QuoteId> {
        let keyset_id = *mint.get_active_keysets().get(&CurrencyUnit::Sat).unwrap();
        let keys = mint
            .keyset_pubkeys(&keyset_id)
            .unwrap()
            .keysets
            .first()
            .unwrap()
            .keys
            .clone();
        let fees: (u64, Vec<u64>) = (0, keys.iter().map(|a| a.0.to_u64()).collect::<Vec<_>>());

        let premint_secrets = PreMintSecrets::random(
            keyset_id,
            Amount::from(amount),
            &SplitTarget::None,
            &fees.into(),
        )
        .unwrap();

        MintRequest {
            quote,
            outputs: premint_secrets.blinded_messages().to_vec(),
            signature: None,
        }
    }

    #[tokio::test]
    async fn test_process_batch_mint_with_reverse_quote_order() {
        let mint = create_test_mint().await;

        // Create two quotes
        let quote1: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(32),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        let quote2: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(32),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        // Wait for both to be paid
        wait_for_quote_paid(&mint, &quote1.quote).await;
        wait_for_quote_paid(&mint, &quote2.quote).await;

        // Get active keyset and create outputs for total amount (64)
        let keyset_id = *mint.get_active_keysets().get(&CurrencyUnit::Sat).unwrap();
        let keys = mint
            .keyset_pubkeys(&keyset_id)
            .unwrap()
            .keysets
            .first()
            .unwrap()
            .keys
            .clone();
        let fees: (u64, Vec<u64>) = (0, keys.iter().map(|a| a.0.to_u64()).collect::<Vec<_>>());

        let premint_secrets = PreMintSecrets::random(
            keyset_id,
            Amount::from(64),
            &SplitTarget::None,
            &fees.into(),
        )
        .unwrap();

        // Keep the request order opposite to the database lock order. The rows
        // must be locked by ID without changing quote-to-request association.
        let mut quote_ids = vec![quote1.quote.clone(), quote2.quote.clone()];
        quote_ids.sort_unstable_by(|left, right| right.cmp(left));

        let batch_request = BatchMintRequest {
            quotes: quote_ids,
            quote_amounts: None,
            outputs: premint_secrets.blinded_messages().to_vec(),
            signatures: None,
        };

        let response = mint
            .process_mint_request(crate::mint::MintInput::Batch(batch_request))
            .await
            .unwrap();

        // Should return 64 sats worth of blind signatures
        let total_sig_amount: u64 = response.signatures.iter().map(|s| s.amount.to_u64()).sum();
        assert_eq!(total_sig_amount, 64);
    }

    #[tokio::test]
    async fn test_onchain_mint_rejects_operation_below_min_amount() {
        let mint = create_test_mint_with_onchain_limits(100, 10_000).await;

        let quote = add_paid_onchain_mint_quote(&mint, 1_000).await;
        let request = mint_request_for_amount(&mint, quote, 64);

        let err = mint
            .process_mint_request(crate::mint::MintInput::Single(request))
            .await
            .expect_err("onchain mint operation below min_amount must be rejected");

        assert!(
            matches!(err, Error::AmountOutofLimitRange(_, _, _)),
            "unexpected error: {err:?}"
        );
    }

    /// Store outputs the way a swap or melt does before it signs them, leaving
    /// them reserved with no signature
    async fn reserve_outputs_without_signing(mint: &Mint, outputs: &[BlindedMessage]) {
        let mut tx = mint.localstore().begin_transaction().await.unwrap();
        tx.add_blinded_messages(
            None,
            outputs,
            &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    async fn paid_mint_quote(mint: &Mint, amount: u64) -> QuoteId {
        let quote: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(amount),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();
        wait_for_quote_paid(mint, &quote.quote).await;
        quote.quote
    }

    #[tokio::test]
    async fn test_mint_rejects_outputs_pending_in_another_request() {
        let mint = create_test_mint().await;
        let quote_id = paid_mint_quote(&mint, 64).await;

        let request = mint_request_for_amount(&mint, quote_id, 64);
        reserve_outputs_without_signing(&mint, &request.outputs).await;

        let err = mint
            .process_mint_request(crate::mint::MintInput::Single(request))
            .await
            .expect_err("outputs reserved by another request must be rejected");

        assert!(
            matches!(err, Error::OutputsPending),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_batch_mint_rejects_outputs_pending_in_another_request() {
        let mint = create_test_mint().await;
        let quotes = vec![
            paid_mint_quote(&mint, 32).await,
            paid_mint_quote(&mint, 32).await,
        ];

        let outputs = mint_request_for_amount(&mint, quotes[0].clone(), 64).outputs;
        reserve_outputs_without_signing(&mint, &outputs).await;

        let err = mint
            .process_mint_request(crate::mint::MintInput::Batch(BatchMintRequest {
                quotes,
                quote_amounts: None,
                outputs,
                signatures: None,
            }))
            .await
            .expect_err("outputs reserved by another request must be rejected");

        assert!(
            matches!(err, Error::OutputsPending),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_mint_rejects_outputs_signed_by_earlier_request() {
        let mint = create_test_mint().await;

        let mut quote_ids = Vec::new();
        for _ in 0..2 {
            let quote: MintQuoteBolt11Response<QuoteId> = mint
                .get_mint_quote(
                    MintQuoteBolt11Request {
                        amount: Amount::from(64),
                        unit: CurrencyUnit::Sat,
                        description: None,
                        pubkey: None,
                    }
                    .into(),
                )
                .await
                .unwrap()
                .try_into()
                .unwrap();
            wait_for_quote_paid(&mint, &quote.quote).await;
            quote_ids.push(quote.quote);
        }

        let first_request = mint_request_for_amount(&mint, quote_ids[0].clone(), 64);
        let reused_outputs = first_request.outputs.clone();
        mint.process_mint_request(crate::mint::MintInput::Single(first_request))
            .await
            .expect("first mint request should succeed");

        let err = mint
            .process_mint_request(crate::mint::MintInput::Single(MintRequest {
                quote: quote_ids[1].clone(),
                outputs: reused_outputs,
                signature: None,
            }))
            .await
            .expect_err("outputs signed by an earlier request must be rejected");

        assert!(
            matches!(err, Error::BlindedMessageAlreadySigned),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_onchain_mint_rejects_operation_above_max_amount() {
        let mint = create_test_mint_with_onchain_limits(1, 100).await;

        let quote = add_paid_onchain_mint_quote(&mint, 1_000).await;
        let request = mint_request_for_amount(&mint, quote, 128);

        let err = mint
            .process_mint_request(crate::mint::MintInput::Single(request))
            .await
            .expect_err("onchain mint operation above max_amount must be rejected");

        assert!(
            matches!(err, Error::AmountOutofLimitRange(_, _, _)),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_process_batch_mint_unpaid_quote() {
        let mint = create_test_mint().await;

        // Create two quotes
        let quote1: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(32),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        let quote2: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(32),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        // Wait for only one to be paid
        wait_for_quote_paid(&mint, &quote1.quote).await;

        // Get active keyset and create outputs
        let keyset_id = *mint.get_active_keysets().get(&CurrencyUnit::Sat).unwrap();
        let keys = mint
            .keyset_pubkeys(&keyset_id)
            .unwrap()
            .keysets
            .first()
            .unwrap()
            .keys
            .clone();
        let fees: (u64, Vec<u64>) = (0, keys.iter().map(|a| a.0.to_u64()).collect::<Vec<_>>());

        let premint_secrets = PreMintSecrets::random(
            keyset_id,
            Amount::from(32), // Only quote1's amount
            &SplitTarget::None,
            &fees.into(),
        )
        .unwrap();

        let batch_request = BatchMintRequest {
            quotes: vec![quote1.quote.clone(), quote2.quote.clone()],
            quote_amounts: None,
            outputs: premint_secrets.blinded_messages().to_vec(),
            signatures: None,
        };

        let result = mint
            .process_mint_request(crate::mint::MintInput::Batch(batch_request))
            .await;

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            Error::UnpaidQuote | Error::TransactionUnbalanced(_, _, _)
        ));
    }

    #[tokio::test]
    async fn test_process_batch_mint_inflated_outputs() {
        let mint = create_test_mint().await;

        let quote1: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(32),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        let quote2: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(32),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        wait_for_quote_paid(&mint, &quote1.quote).await;
        wait_for_quote_paid(&mint, &quote2.quote).await;

        let keyset_id = *mint.get_active_keysets().get(&CurrencyUnit::Sat).unwrap();
        let keys = mint
            .keyset_pubkeys(&keyset_id)
            .unwrap()
            .keysets
            .first()
            .unwrap()
            .keys
            .clone();
        let fees: (u64, Vec<u64>) = (0, keys.iter().map(|a| a.0.to_u64()).collect::<Vec<_>>());

        // Create outputs for 128 sats (double the total quotes)
        let premint_secrets = PreMintSecrets::random(
            keyset_id,
            Amount::from(128),
            &SplitTarget::None,
            &fees.into(),
        )
        .unwrap();

        let batch_request = BatchMintRequest {
            quotes: vec![quote1.quote.clone(), quote2.quote.clone()],
            quote_amounts: None,
            outputs: premint_secrets.blinded_messages().to_vec(),
            signatures: None,
        };

        let result = mint
            .process_mint_request(crate::mint::MintInput::Batch(batch_request))
            .await;

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            Error::TransactionUnbalanced(_, _, _)
        ));
    }

    #[tokio::test]
    async fn test_process_batch_mint_bolt11_entry_differs_from_quote_amount() {
        let mint = create_test_mint().await;

        let mut quotes = Vec::new();
        for _ in 0..2 {
            let quote: MintQuoteBolt11Response<QuoteId> = mint
                .get_mint_quote(
                    MintQuoteBolt11Request {
                        amount: Amount::from(5),
                        unit: CurrencyUnit::Sat,
                        description: None,
                        pubkey: None,
                    }
                    .into(),
                )
                .await
                .unwrap()
                .try_into()
                .unwrap();
            wait_for_quote_paid(&mint, &quote.quote).await;
            quotes.push(quote.quote);
        }

        let keyset_id = *mint.get_active_keysets().get(&CurrencyUnit::Sat).unwrap();
        let keys = mint
            .keyset_pubkeys(&keyset_id)
            .unwrap()
            .keysets
            .first()
            .unwrap()
            .keys
            .clone();
        let fees: (u64, Vec<u64>) = (0, keys.iter().map(|a| a.0.to_u64()).collect::<Vec<_>>());

        // Outputs match the quotes' total, but the entries shift value
        // between them.
        let premint_secrets = PreMintSecrets::random(
            keyset_id,
            Amount::from(10),
            &SplitTarget::None,
            &fees.into(),
        )
        .unwrap();

        let batch_request = BatchMintRequest {
            quotes: quotes.clone(),
            quote_amounts: Some(vec![Amount::from(3), Amount::from(7)]),
            outputs: premint_secrets.blinded_messages().to_vec(),
            signatures: None,
        };

        let result = mint
            .process_mint_request(crate::mint::MintInput::Batch(batch_request))
            .await;

        assert!(
            matches!(result, Err(Error::TransactionUnbalanced(5, 3, 0))),
            "{result:?}"
        );

        // Nothing was issued from either quote.
        for quote_id in &quotes {
            let quote = mint
                .localstore
                .get_mint_quote(quote_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(quote.amount_issued().value(), 0);
        }
    }

    #[tokio::test]
    async fn test_process_batch_mint_duplicate_quotes() {
        let mint = create_test_mint().await;

        let quote1: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(32),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        wait_for_quote_paid(&mint, &quote1.quote).await;

        let keyset_id = *mint.get_active_keysets().get(&CurrencyUnit::Sat).unwrap();
        let keys = mint
            .keyset_pubkeys(&keyset_id)
            .unwrap()
            .keysets
            .first()
            .unwrap()
            .keys
            .clone();
        let fees: (u64, Vec<u64>) = (0, keys.iter().map(|a| a.0.to_u64()).collect::<Vec<_>>());

        let premint_secrets = PreMintSecrets::random(
            keyset_id,
            Amount::from(32),
            &SplitTarget::None,
            &fees.into(),
        )
        .unwrap();

        // Duplicate quote ID
        let batch_request = BatchMintRequest {
            quotes: vec![quote1.quote.clone(), quote1.quote.clone()],
            quote_amounts: None,
            outputs: premint_secrets.blinded_messages().to_vec(),
            signatures: None,
        };

        let result = mint
            .process_mint_request(crate::mint::MintInput::Batch(batch_request))
            .await;

        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), Error::DuplicateQuoteIds));
    }

    #[tokio::test]
    async fn test_process_batch_mint_mismatched_amounts_length() {
        let mint = create_test_mint().await;

        let quote1: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(32),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        let quote2: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(32),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        wait_for_quote_paid(&mint, &quote1.quote).await;
        wait_for_quote_paid(&mint, &quote2.quote).await;

        let keyset_id = *mint.get_active_keysets().get(&CurrencyUnit::Sat).unwrap();
        let keys = mint
            .keyset_pubkeys(&keyset_id)
            .unwrap()
            .keysets
            .first()
            .unwrap()
            .keys
            .clone();
        let fees: (u64, Vec<u64>) = (0, keys.iter().map(|a| a.0.to_u64()).collect::<Vec<_>>());

        let premint_secrets = PreMintSecrets::random(
            keyset_id,
            Amount::from(64),
            &SplitTarget::None,
            &fees.into(),
        )
        .unwrap();

        // Only one amount for two quotes
        let batch_request = BatchMintRequest {
            quotes: vec![quote1.quote.clone(), quote2.quote.clone()],
            quote_amounts: Some(vec![Amount::from(32)]), // Only one amount!
            outputs: premint_secrets.blinded_messages().to_vec(),
            signatures: None,
        };

        let result = mint
            .process_mint_request(crate::mint::MintInput::Batch(batch_request))
            .await;

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            Error::TransactionUnbalanced(_, _, _)
        ));
    }

    #[tokio::test]
    async fn test_process_batch_mint_atomicity() {
        let mint = create_test_mint().await;

        // First, mint normally for one quote
        let quote1: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(32),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        wait_for_quote_paid(&mint, &quote1.quote).await;

        let keyset_id = *mint.get_active_keysets().get(&CurrencyUnit::Sat).unwrap();
        let keys = mint
            .keyset_pubkeys(&keyset_id)
            .unwrap()
            .keysets
            .first()
            .unwrap()
            .keys
            .clone();
        let fees: (u64, Vec<u64>) = (0, keys.iter().map(|a| a.0.to_u64()).collect::<Vec<_>>());

        let premint_single = PreMintSecrets::random(
            keyset_id,
            Amount::from(32),
            &SplitTarget::None,
            &fees.clone().into(),
        )
        .unwrap();

        let single_request = MintRequest {
            quote: quote1.quote.clone(),
            outputs: premint_single.blinded_messages().to_vec(),
            signature: None,
        };

        mint.process_mint_request(crate::mint::MintInput::Single(single_request))
            .await
            .unwrap();

        // Now create a second quote and try to batch mint with the already-issued one
        let quote2: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(32),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        wait_for_quote_paid(&mint, &quote2.quote).await;

        let premint_batch = PreMintSecrets::random(
            keyset_id,
            Amount::from(64),
            &SplitTarget::None,
            &fees.clone().into(),
        )
        .unwrap();

        let batch_request = BatchMintRequest {
            quotes: vec![quote1.quote.clone(), quote2.quote.clone()],
            quote_amounts: None,
            outputs: premint_batch.blinded_messages().to_vec(),
            signatures: None,
        };

        let result = mint
            .process_mint_request(crate::mint::MintInput::Batch(batch_request))
            .await;

        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), Error::IssuedQuote));

        let statuses = mint
            .check_mint_quotes(&[quote1.quote.clone(), quote2.quote.clone()], None)
            .await
            .unwrap();

        let quote1_status = statuses
            .iter()
            .find_map(|status| match status {
                cdk_common::MintQuoteResponse::Bolt11(quote) if quote.quote == quote1.quote => {
                    Some(quote.state)
                }
                _ => None,
            })
            .expect("quote1 status");
        let quote2_status = statuses
            .iter()
            .find_map(|status| match status {
                cdk_common::MintQuoteResponse::Bolt11(quote) if quote.quote == quote2.quote => {
                    Some(quote.state)
                }
                _ => None,
            })
            .expect("quote2 status");

        assert_eq!(quote1_status, MintQuoteState::Issued);
        assert_eq!(quote2_status, MintQuoteState::Paid);
    }

    /// Over-size must win over a duplicate, so consolidating the check does not
    /// change what a request violating both bounds at once gets back.
    #[test]
    fn check_batch_ids_rejects_in_the_order_the_http_routes_always_have() {
        let one = QuoteId::new();
        let two = QuoteId::new();

        assert!(matches!(
            check_batch_ids(&[], Some(2)),
            Err(Error::UnknownQuote)
        ));
        assert!(matches!(
            check_batch_ids(&[one.clone(), two.clone()], Some(1)),
            Err(Error::BatchSizeExceeded { actual: 2, max: 1 })
        ));
        assert!(matches!(
            check_batch_ids(&[one.clone(), one.clone()], Some(2)),
            Err(Error::DuplicateQuoteIds)
        ));
        assert!(matches!(
            check_batch_ids(&[one.clone(), one.clone()], Some(1)),
            Err(Error::BatchSizeExceeded { actual: 2, max: 1 })
        ));
        assert!(check_batch_ids(&[one.clone(), two], Some(2)).is_ok());
        assert!(check_batch_ids(&[one], None).is_ok());
    }

    #[tokio::test]
    async fn validate_batch_quote_ids_reads_the_configured_limit() {
        let mint = create_test_mint().await;
        configure_nut29(&mint, Some(1), None).await;

        assert!(matches!(
            mint.validate_batch_quote_ids(&[QuoteId::new(), QuoteId::new()])
                .await,
            Err(Error::BatchSizeExceeded { actual: 2, max: 1 })
        ));
        assert!(mint
            .validate_batch_quote_ids(&[QuoteId::new()])
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn test_process_batch_mint_enforces_max_batch_size() {
        let mint = create_test_mint().await;
        configure_nut29(&mint, Some(1), None).await;

        let quote1: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(32),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        let quote2: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(32),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        wait_for_quote_paid(&mint, &quote1.quote).await;
        wait_for_quote_paid(&mint, &quote2.quote).await;

        let keyset_id = *mint.get_active_keysets().get(&CurrencyUnit::Sat).unwrap();
        let keys = mint
            .keyset_pubkeys(&keyset_id)
            .unwrap()
            .keysets
            .first()
            .unwrap()
            .keys
            .clone();
        let fees: (u64, Vec<u64>) = (0, keys.iter().map(|a| a.0.to_u64()).collect::<Vec<_>>());

        let premint_secrets = PreMintSecrets::random(
            keyset_id,
            Amount::from(64),
            &SplitTarget::None,
            &fees.into(),
        )
        .unwrap();

        let batch_request = BatchMintRequest {
            quotes: vec![quote1.quote.clone(), quote2.quote.clone()],
            quote_amounts: None,
            outputs: premint_secrets.blinded_messages().to_vec(),
            signatures: None,
        };

        let result = mint
            .process_mint_request(crate::mint::MintInput::Batch(batch_request))
            .await;

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            Error::BatchSizeExceeded { actual: 2, max: 1 }
        ));
    }

    #[tokio::test]
    async fn test_process_batch_mint_enforces_allowed_methods() {
        let mint = create_test_mint().await;
        configure_nut29(&mint, None, Some(vec!["bolt12".to_string()])).await;

        let quote1: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(32),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        let quote2: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(32),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        wait_for_quote_paid(&mint, &quote1.quote).await;
        wait_for_quote_paid(&mint, &quote2.quote).await;

        let keyset_id = *mint.get_active_keysets().get(&CurrencyUnit::Sat).unwrap();
        let keys = mint
            .keyset_pubkeys(&keyset_id)
            .unwrap()
            .keysets
            .first()
            .unwrap()
            .keys
            .clone();
        let fees: (u64, Vec<u64>) = (0, keys.iter().map(|a| a.0.to_u64()).collect::<Vec<_>>());

        let premint_secrets = PreMintSecrets::random(
            keyset_id,
            Amount::from(64),
            &SplitTarget::None,
            &fees.into(),
        )
        .unwrap();

        let batch_request = BatchMintRequest {
            quotes: vec![quote1.quote.clone(), quote2.quote.clone()],
            quote_amounts: None,
            outputs: premint_secrets.blinded_messages().to_vec(),
            signatures: None,
        };

        let result = mint
            .process_mint_request(crate::mint::MintInput::Batch(batch_request))
            .await;

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            Error::UnsupportedPaymentMethod
        ));
    }

    #[tokio::test]
    async fn test_process_batch_mint_rejects_when_nut29_not_configured() {
        let mint = create_test_mint().await;
        configure_nut29(&mint, None, None).await;

        let quote1: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(32),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        let quote2: MintQuoteBolt11Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt11Request {
                    amount: Amount::from(32),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: None,
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        wait_for_quote_paid(&mint, &quote1.quote).await;
        wait_for_quote_paid(&mint, &quote2.quote).await;

        let keyset_id = *mint.get_active_keysets().get(&CurrencyUnit::Sat).unwrap();
        let keys = mint
            .keyset_pubkeys(&keyset_id)
            .unwrap()
            .keysets
            .first()
            .unwrap()
            .keys
            .clone();
        let fees: (u64, Vec<u64>) = (0, keys.iter().map(|a| a.0.to_u64()).collect::<Vec<_>>());

        let premint_secrets = PreMintSecrets::random(
            keyset_id,
            Amount::from(64),
            &SplitTarget::None,
            &fees.into(),
        )
        .unwrap();

        let batch_request = BatchMintRequest {
            quotes: vec![quote1.quote.clone(), quote2.quote.clone()],
            quote_amounts: None,
            outputs: premint_secrets.blinded_messages().to_vec(),
            signatures: None,
        };

        let result = mint
            .process_mint_request(crate::mint::MintInput::Batch(batch_request))
            .await;

        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            Error::UnsupportedPaymentMethod
        ));
    }

    #[tokio::test]
    async fn bolt12_mint_quote_sets_offer_absolute_expiry_from_mint_ttl() {
        let mint = create_test_mint().await;
        let mint_ttl = mint.quote_ttl().await.unwrap().mint_ttl;
        let before = cdk_common::util::unix_time();

        let quote: MintQuoteBolt12Response<QuoteId> = mint
            .get_mint_quote(
                MintQuoteBolt12Request {
                    amount: Some(Amount::from(32)),
                    unit: CurrencyUnit::Sat,
                    description: None,
                    pubkey: PublicKey::from_hex(
                        "03d56ce4e446a85bbdaa547b4ec2b073d40ff802831352b8272b7dd7a4de5a7cac",
                    )
                    .expect("test public key"),
                }
                .into(),
            )
            .await
            .unwrap()
            .try_into()
            .unwrap();

        let after = cdk_common::util::unix_time();
        let offer = Offer::from_str(&quote.request).expect("BOLT12 offer");
        let offer_expiry = offer
            .absolute_expiry()
            .expect("offer must include absolute_expiry")
            .as_secs();
        let quote_expiry = quote.expiry.expect("quote must include expiry");

        assert_eq!(offer_expiry, quote_expiry);
        assert!(offer_expiry >= before + mint_ttl);
        assert!(offer_expiry <= after + mint_ttl);
    }
}
