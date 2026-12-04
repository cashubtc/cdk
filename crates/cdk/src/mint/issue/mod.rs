use cdk_common::database::mint::Acquired;
use cdk_common::mint::{MintQuote, Operation};
use cdk_common::payment::{
    Bolt11IncomingPaymentOptions, Bolt12IncomingPaymentOptions, CustomIncomingPaymentOptions,
    IncomingPaymentOptions, OnchainIncomingPaymentOptions, WaitPaymentResponse,
};
use cdk_common::quote_id::QuoteId;
use cdk_common::util::unix_time;
use cdk_common::{
    database, ensure_cdk, Amount, BatchMintRequest, BlindedMessage, CurrencyUnit, Error,
    MintQuoteBolt11Response, MintQuoteBolt12Response, MintQuoteOnchainResponse, MintQuoteState,
    MintRequest, MintResponse, NotificationPayload, PaymentMethod, PublicKey,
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

            let mut tx = self.localstore.begin_transaction().await?;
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

    fn outputs_signed_by(
        outputs: &[BlindedMessage],
        signed: &[(cdk_common::BlindSignature, PublicKey)],
    ) -> bool {
        let signed_secrets: std::collections::HashSet<PublicKey> =
            signed.iter().map(|(_, secret)| *secret).collect();
        outputs
            .iter()
            .all(|output| signed_secrets.contains(&output.blinded_secret))
    }

    /// The error for a mint request rejected because its quote moved on
    ///
    /// A request that repeats one the mint already issued may find its quote
    /// already issued, or (for multi-payment quotes) still paid with a
    /// different mintable amount. Because issuance is atomic, every output of
    /// that repeated request is already signed, which is NUT-00 error 11003
    /// rather than `rejection`: the wallet must recover those signatures, not
    /// discard the outputs.
    ///
    /// For single-quote requests, signatures are checked against the specific
    /// quote so outputs previously signed for a different quote do not masquerade
    /// as an issuance of this quote. When only a strict subset of outputs is
    /// already signed (e.g. counter overlap with a different earlier request),
    /// keep `rejection` so wallets that only recover complete output sets on
    /// 11003 are not stranded.
    async fn already_signed_or(&self, input: &MintInput, rejection: Error) -> Error {
        let outputs = input.outputs();
        if outputs.is_empty() {
            return rejection;
        }

        match input {
            MintInput::Single(req) => {
                match self
                    .localstore
                    .get_blind_signatures_and_secret_for_quote(&req.quote)
                    .await
                {
                    Ok(signed_for_quote) => {
                        if Self::outputs_signed_by(outputs, &signed_for_quote) {
                            Error::BlindedMessageAlreadySigned
                        } else {
                            rejection
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            "Could not look up quote signatures for a rejected mint request: {err}"
                        );
                        rejection
                    }
                }
            }
            MintInput::Batch(_) => {
                // Every quote in a batch must actually have been issued (and cover
                // its requested amount when known) for this batch to be a repeat.
                // Furthermore, if a quote's non-single issued capacity cannot cover
                // this batch and its single-quote signatures do not cover these
                // outputs, then the quote was issued separately rather than by this
                // batch. Reusable multi-payment quotes that had an earlier single
                // issuance followed by a batch issuance will still have sufficient
                // remaining issued capacity and proceed to the batch output check.
                for entry in input.quote_entries() {
                    match (
                        self.localstore.get_mint_quote(&entry.quote_id).await,
                        self.localstore
                            .get_blind_signatures_and_secret_for_quote(&entry.quote_id)
                            .await,
                    ) {
                        (Ok(Some(quote)), Ok(signed_for_quote)) => {
                            let issued_total = quote.amount_issued().value();
                            let required_issued = if quote.payment_method.is_bolt11() {
                                quote.amount.as_ref().map(Amount::value)
                            } else {
                                entry.expected_amount
                            };
                            if issued_total == 0
                                || required_issued.is_some_and(|required| issued_total < required)
                            {
                                return rejection;
                            }

                            if !signed_for_quote.is_empty() {
                                let single_signed_total = Amount::try_sum(
                                    signed_for_quote.iter().map(|(sig, _)| sig.amount),
                                )
                                .ok()
                                .map(u64::from);
                                let cannot_be_covered_by_batch =
                                    single_signed_total.is_some_and(|single_total| {
                                        let remaining = issued_total.saturating_sub(single_total);
                                        remaining == 0
                                            || required_issued
                                                .is_some_and(|required| remaining < required)
                                    });
                                if cannot_be_covered_by_batch
                                    && !Self::outputs_signed_by(outputs, &signed_for_quote)
                                {
                                    return rejection;
                                }
                            }
                        }
                        (Ok(None), Ok(_)) => return rejection,
                        (Err(err), _) | (_, Err(err)) => {
                            tracing::warn!(
                                "Could not look up quote signatures for a rejected batch mint request: {err}"
                            );
                            return rejection;
                        }
                    }
                }

                let blinded_secrets = outputs
                    .iter()
                    .map(|output| output.blinded_secret)
                    .collect::<Vec<PublicKey>>();

                match self.localstore.get_blind_signatures(&blinded_secrets).await {
                    Ok(signatures)
                        if signatures.len() == blinded_secrets.len()
                            && signatures.iter().all(Option::is_some) =>
                    {
                        Error::BlindedMessageAlreadySigned
                    }
                    Ok(_) => rejection,
                    Err(err) => {
                        tracing::warn!(
                            "Could not look up signatures for a rejected mint request: {err}"
                        );
                        rejection
                    }
                }
            }
        }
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

        let validation_err = input.validate().err();
        let is_valid = validation_err.is_none();

        let result = async {
            // Phase 1: Validate input structure
            if let Some(err) = validation_err {
                return Err(err);
            }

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

            // Verify outputs (keyset, unique blinded secrets, etc.)
            let outputs_amount = self
                .verify_outputs(input.outputs())
                .inspect_err(|_| {
                    tracing::debug!("Could not verify mint outputs");
                })?
                .amount;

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

                // Determine the expected amount for this quote.
                //
                // For bolt11 (all-or-nothing): the expected amount is always the
                // quote amount since bolt11 invoices are paid in full.
                //
                // For bolt12 and other methods: the expected amount comes from
                // the batch `quote_amounts` field if present, otherwise it falls
                // back to the full mintable amount (amount_paid - amount_issued).
                let expected_amount = if mint_quote.payment_method.is_bolt11() {
                    mint_quote.amount.clone().ok_or(Error::AmountUndefined)?
                } else if let Some(expected) = entry.expected_amount {
                    Amount::new(expected, mint_quote.unit.clone())
                } else {
                    mint_quote.amount_mintable()
                };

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

                // Verify NUT-20 signature
                if let Some(ref pubkey) = mint_quote.pubkey {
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
                .collect::<Vec<PublicKey>>();

            // Phase 5: Atomic database transaction
            let mut tx = self.localstore.begin_transaction().await?;

            // Acquire every quote row in one ordered query before taking any other
            // locks. The database returns the quotes in request order, while locking
            // them by ID, so reversed batch requests cannot deadlock each other.
            let locked_quotes = tx.get_mint_quotes_by_ids(&quote_ids).await?;

            // Validate every locked quote and its remaining mintable amount BEFORE
            // reserving blinded messages so a concurrent request that finds its quote
            // moved on (Issued or OverIssue) reaches `already_signed_or` rather than
            // returning 11003 on a strict subset overlap in `add_blinded_messages`.
            let validated_quotes = (|| -> Result<Vec<_>, Error> {
                let mut validated = Vec::with_capacity(quote_ids.len());
                for (quote_id, mint_quote) in quote_ids.iter().zip(locked_quotes) {
                    let mut mint_quote = mint_quote.ok_or(Error::UnknownQuote)?;

                    // Re-validate state within transaction (protects against race conditions)
                    match mint_quote.state() {
                        MintQuoteState::Unpaid => return Err(Error::UnpaidQuote),
                        MintQuoteState::Issued => return Err(Error::IssuedQuote),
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

                    mint_quote.add_issuance(amount_issued.clone())?;
                    validated.push((quote_id, mint_quote, amount_issued));
                }
                Ok(validated)
            })();
            let validated_quotes = match validated_quotes {
                Ok(quotes) => quotes,
                Err(err) => {
                    tx.rollback().await?;
                    return Err(err);
                }
            };

            let mut issuance_events = Vec::with_capacity(validated_quotes.len());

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

            for (quote_id, mut mint_quote, amount_issued) in validated_quotes {
                let operation =
                    Operation::new_mint(amount_issued.into(), mint_quote.payment_method.clone());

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

        let result = match result {
            Err(
                err @ (Error::IssuedQuote
                | Error::TransactionUnbalanced(_, _, _)
                | Error::OverIssue),
            ) if is_valid => Err(self.already_signed_or(&input, err).await),
            other => other,
        };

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

    struct OnchainTestBackend {
        unit: CurrencyUnit,
        confirmations: u32,
        check_count: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl MintPayment for OnchainTestBackend {
        type Err = payment::Error;

        async fn get_settings(&self) -> Result<SettingsResponse, Self::Err> {
            Ok(SettingsResponse {
                unit: self.unit.to_string(),
                bolt11: None,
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
            _options: IncomingPaymentOptions,
        ) -> Result<CreateIncomingPaymentResponse, Self::Err> {
            Err(payment::Error::UnsupportedPaymentOption)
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
        let onchain_backend = OnchainTestBackend {
            unit: CurrencyUnit::Sat,
            confirmations: 1,
            check_count: onchain_check_count.clone(),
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
            format!("bc1q-{quote_id}"),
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
                format!("onchain-test-payment-{quote_id}"),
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

    async fn add_onchain_payment(
        mint: &Mint,
        quote_id: &QuoteId,
        paid_amount: u64,
        payment_id: &str,
    ) {
        let mut tx = mint.localstore().begin_transaction().await.unwrap();
        let mut quote = tx.get_mint_quote(quote_id).await.unwrap().unwrap();
        quote
            .add_payment(
                Amount::new(paid_amount, CurrencyUnit::Sat),
                payment_id.to_string(),
                None,
            )
            .unwrap();
        tx.update_mint_quote(&mut quote).await.unwrap();
        tx.commit().await.unwrap();
    }

    async fn issue_single(mint: &Mint, quote: QuoteId, amount: u64) -> MintRequest<QuoteId> {
        let request = mint_request_for_amount(mint, quote, amount);
        mint.process_mint_request(crate::mint::MintInput::Single(request.clone()))
            .await
            .expect("single mint request should succeed");
        request
    }

    fn batch_mint_req(
        quotes: Vec<QuoteId>,
        quote_amounts: Option<Vec<u64>>,
        outputs: Vec<BlindedMessage>,
    ) -> BatchMintRequest<QuoteId> {
        BatchMintRequest {
            quotes,
            quote_amounts: quote_amounts.map(|amts| amts.into_iter().map(Amount::from).collect()),
            outputs,
            signatures: None,
        }
    }

    async fn mint_err(mint: &Mint, input: crate::mint::MintInput) -> Error {
        mint.process_mint_request(input)
            .await
            .expect_err("mint request must fail")
    }

    #[tokio::test]
    async fn test_repeated_mint_request_reports_blinded_message_already_signed() {
        let mint = create_test_mint().await;
        let quote_id = paid_mint_quote(&mint, 64).await;
        let request = issue_single(&mint, quote_id.clone(), 64).await;

        let repeat_err = mint_err(&mint, crate::mint::MintInput::Single(request)).await;
        assert!(
            matches!(repeat_err, Error::BlindedMessageAlreadySigned),
            "unexpected error for repeated outputs: {repeat_err:?}"
        );

        let fresh_request = mint_request_for_amount(&mint, quote_id, 64);
        let fresh_err = mint_err(&mint, crate::mint::MintInput::Single(fresh_request)).await;
        assert!(
            matches!(fresh_err, Error::IssuedQuote),
            "unexpected error for fresh outputs: {fresh_err:?}"
        );
    }

    #[tokio::test]
    async fn test_full_output_overlap_from_other_quote_preserves_rejection_error() {
        let mint = create_test_mint().await;

        // Issue quote A so its outputs are all signed in the mint DB.
        let quote_a = add_paid_onchain_mint_quote(&mint, 64).await;
        let reused_outputs = issue_single(&mint, quote_a, 64).await.outputs;

        // Case 1: Quote B is issued with different outputs; repeating Quote A's outputs
        // against Quote B must return IssuedQuote, not BlindedMessageAlreadySigned.
        let quote_b = add_paid_onchain_mint_quote(&mint, 64).await;
        issue_single(&mint, quote_b.clone(), 64).await;

        let issued_err = mint_err(
            &mint,
            crate::mint::MintInput::Single(MintRequest {
                quote: quote_b,
                outputs: reused_outputs.clone(),
                signature: None,
            }),
        )
        .await;
        assert!(
            matches!(issued_err, Error::IssuedQuote),
            "unexpected error for cross-quote overlap on issued quote: {issued_err:?}"
        );

        // Case 2: Quote C only has 32 sats mintable; sending Quote A's 64-sat outputs
        // must preserve TransactionUnbalanced, not masquerade as 11003 for Quote C.
        let quote_c = add_paid_onchain_mint_quote(&mint, 32).await;
        let unbalanced_err = mint_err(
            &mint,
            crate::mint::MintInput::Single(MintRequest {
                quote: quote_c,
                outputs: reused_outputs,
                signature: None,
            }),
        )
        .await;
        assert!(
            matches!(unbalanced_err, Error::TransactionUnbalanced(32, 64, 0)),
            "unexpected error for cross-quote overlap on unbalanced quote: {unbalanced_err:?}"
        );
    }

    #[tokio::test]
    async fn test_batch_overlap_with_separately_issued_quotes_preserves_issued_quote() {
        let mint = create_test_mint().await;
        configure_nut29(&mint, Some(10), Some(vec!["onchain".to_string()])).await;

        // Issue quote 0 so its outputs are signed in the mint DB.
        let earlier_quote = add_paid_onchain_mint_quote(&mint, 64).await;
        let reused_outputs = issue_single(&mint, earlier_quote, 64).await.outputs;

        // Issue quote A and quote B separately with their own outputs.
        let quote_a = add_paid_onchain_mint_quote(&mint, 32).await;
        let quote_b = add_paid_onchain_mint_quote(&mint, 32).await;
        issue_single(&mint, quote_a.clone(), 32).await;
        issue_single(&mint, quote_b.clone(), 32).await;

        // Sending a batch for [quote_a, quote_b] with earlier_quote's outputs must
        // report IssuedQuote rather than 11003, since those quotes were issued separately.
        let err = mint_err(
            &mint,
            crate::mint::MintInput::Batch(batch_mint_req(
                vec![quote_a, quote_b],
                Some(vec![32, 32]),
                reused_outputs,
            )),
        )
        .await;
        assert!(
            matches!(err, Error::IssuedQuote),
            "expected IssuedQuote for batch whose quotes were issued separately, got: {err:?}"
        );

        // Reusable multi-payment quote: issued 32 sats singly, receives another 64 sats,
        // then issued 64 sats in a batch. An exact replay of that batch must still return
        // BlindedMessageAlreadySigned (11003) despite the earlier single issuance.
        let reusable_quote = add_paid_onchain_mint_quote(&mint, 32).await;
        issue_single(&mint, reusable_quote.clone(), 32).await;

        add_onchain_payment(&mint, &reusable_quote, 64, "onchain-reusable-payment-2").await;
        let batch_outputs = mint_request_for_amount(&mint, reusable_quote.clone(), 64).outputs;
        let batch_request = batch_mint_req(vec![reusable_quote], Some(vec![64]), batch_outputs);
        mint.process_mint_request(crate::mint::MintInput::Batch(batch_request.clone()))
            .await
            .expect("batch issuance on reusable quote should succeed");

        let repeat_batch_err = mint_err(&mint, crate::mint::MintInput::Batch(batch_request)).await;
        assert!(
            matches!(repeat_batch_err, Error::BlindedMessageAlreadySigned),
            "exact batch replay after earlier single issuance must return 11003, got: {repeat_batch_err:?}"
        );
    }

    #[tokio::test]
    async fn test_batch_overlap_with_unissued_or_under_issued_quote_preserves_rejection_error() {
        let mint = create_test_mint().await;
        configure_nut29(&mint, Some(10), Some(vec!["onchain".to_string()])).await;

        // Issue an earlier batch of 64 sats so its outputs are signed with quote_id = None.
        let earlier_quote = add_paid_onchain_mint_quote(&mint, 64).await;
        let reused_outputs = mint_request_for_amount(&mint, earlier_quote.clone(), 64).outputs;
        mint.process_mint_request(crate::mint::MintInput::Batch(batch_mint_req(
            vec![earlier_quote.clone()],
            Some(vec![64]),
            reused_outputs.clone(),
        )))
        .await
        .expect("earlier batch issuance should succeed");

        // Case 1: Fresh unissued quote with only 32 sats mintable. Reusing 64-sat batch
        // outputs against it must preserve TransactionUnbalanced, not return 11003.
        let unissued_quote = add_paid_onchain_mint_quote(&mint, 32).await;
        let unbalanced_err = mint_err(
            &mint,
            crate::mint::MintInput::Batch(batch_mint_req(
                vec![unissued_quote.clone()],
                Some(vec![64]),
                reused_outputs.clone(),
            )),
        )
        .await;
        assert!(
            matches!(unbalanced_err, Error::TransactionUnbalanced(32, 64, 0)),
            "expected TransactionUnbalanced for unissued quote, got: {unbalanced_err:?}"
        );

        // Case 2: Batch combining an issued batch quote with an unissued quote must preserve
        // IssuedQuote rather than returning 11003.
        let mixed_err = mint_err(
            &mint,
            crate::mint::MintInput::Batch(batch_mint_req(
                vec![earlier_quote, unissued_quote],
                Some(vec![32, 32]),
                reused_outputs.clone(),
            )),
        )
        .await;
        assert!(
            matches!(mixed_err, Error::IssuedQuote),
            "expected IssuedQuote for batch with an unissued quote, got: {mixed_err:?}"
        );

        // Case 3: Reusable quote issued 32 sats singly and 32 sats in a batch (total 64,
        // non-single batch capacity = 32), then receives 32 more sats. Reusing 64-sat
        // outputs from another batch with quote_amounts=[64] must preserve TransactionUnbalanced.
        let reusable_quote = add_paid_onchain_mint_quote(&mint, 32).await;
        issue_single(&mint, reusable_quote.clone(), 32).await;
        add_onchain_payment(&mint, &reusable_quote, 32, "onchain-under-issued-payment-2").await;
        mint.process_mint_request(crate::mint::MintInput::Batch(batch_mint_req(
            vec![reusable_quote.clone()],
            Some(vec![32]),
            mint_request_for_amount(&mint, reusable_quote.clone(), 32).outputs,
        )))
        .await
        .expect("32-sat batch issuance should succeed");
        add_onchain_payment(&mint, &reusable_quote, 32, "onchain-under-issued-payment-3").await;

        let under_issued_err = mint_err(
            &mint,
            crate::mint::MintInput::Batch(batch_mint_req(
                vec![reusable_quote],
                Some(vec![64]),
                reused_outputs,
            )),
        )
        .await;
        assert!(
            matches!(under_issued_err, Error::TransactionUnbalanced(32, 64, 0)),
            "expected TransactionUnbalanced when remaining batch capacity < requested, got: {under_issued_err:?}"
        );
    }

    #[tokio::test]
    async fn test_concurrent_batch_mint_strict_subset_overlap_preserves_issued_quote() {
        use std::sync::Mutex;
        use std::time::Duration;

        use cdk_common::work_pool::Admission;
        use cdk_signatory::db_signatory::DbSignatory;
        use cdk_signatory::signatory::{
            ReconstructDleqArguments, RotateKeyArguments, Signatory, SignatoryKeySet,
            SignatoryKeysets,
        };
        use tokio::sync::{Barrier, Notify};

        struct BarrierSignatory {
            inner: Arc<dyn Signatory + Send + Sync>,
            second_marker: Arc<Mutex<Option<PublicKey>>>,
            both_signed: Arc<Barrier>,
            release_second: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl Signatory for BarrierSignatory {
            fn name(&self) -> String {
                self.inner.name()
            }

            async fn blind_sign(
                &self,
                blinded_messages: Vec<BlindedMessage>,
                admission: Admission,
            ) -> Result<Vec<cdk_common::BlindSignature>, Error> {
                let marker = *self.second_marker.lock().unwrap();
                let is_second = marker.is_some_and(|target| {
                    blinded_messages
                        .iter()
                        .any(|bm| bm.blinded_secret == target)
                });
                let signatures = self.inner.blind_sign(blinded_messages, admission).await?;
                if marker.is_some() {
                    // Hold both concurrent batch requests after Phase 3 (paid check)
                    // and Phase 4 (blind_sign), before either enters Phase 5.
                    self.both_signed.wait().await;
                    if is_second {
                        // Role is pinned by request identity so task_1 always commits
                        // first and notifies task_2 without any scheduling deadlock.
                        self.release_second.notified().await;
                    }
                }
                Ok(signatures)
            }

            async fn verify_proofs(&self, proofs: Vec<cdk_common::Proof>) -> Result<(), Error> {
                self.inner.verify_proofs(proofs).await
            }

            async fn keysets(&self) -> Result<SignatoryKeysets, Error> {
                self.inner.keysets().await
            }

            async fn subscribe_keysets(
                &self,
            ) -> Result<tokio::sync::watch::Receiver<SignatoryKeysets>, Error> {
                self.inner.subscribe_keysets().await
            }

            async fn rotate_keyset(
                &self,
                args: RotateKeyArguments,
            ) -> Result<SignatoryKeySet, Error> {
                self.inner.rotate_keyset(args).await
            }

            async fn reconstruct_dleq(
                &self,
                args: Vec<ReconstructDleqArguments>,
            ) -> Result<Vec<cdk_common::BlindSignature>, Error> {
                self.inner.reconstruct_dleq(args).await
            }
        }

        let db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
        let mnemonic = Mnemonic::generate(12).unwrap();
        let supported_units = HashMap::from([(
            CurrencyUnit::Sat,
            (0, (0..32).map(|i| 1u64 << i).collect::<Vec<u64>>()),
        )]);
        let inner_signatory: Arc<dyn Signatory + Send + Sync> = Arc::new(
            DbSignatory::new(
                db.clone(),
                &mnemonic.to_seed_normalized(""),
                supported_units,
                HashMap::new(),
            )
            .await
            .unwrap(),
        );

        let second_marker = Arc::new(Mutex::new(None));
        let both_signed = Arc::new(Barrier::new(2));
        let release_second = Arc::new(Notify::new());
        let signatory: Arc<dyn Signatory + Send + Sync> = Arc::new(BarrierSignatory {
            inner: inner_signatory,
            second_marker: second_marker.clone(),
            both_signed,
            release_second: release_second.clone(),
        });

        let mut mint_builder = MintBuilder::new(db.clone());
        let fake_wallet = Arc::new(FakeWallet::new(
            FeeReserve {
                min_fee_reserve: 0.into(),
                percent_fee_reserve: 0.0,
            },
            HashMap::default(),
            HashSet::default(),
            0,
            CurrencyUnit::Sat,
        ));
        mint_builder
            .add_payment_processor(
                CurrencyUnit::Sat,
                PaymentMethod::Known(KnownMethod::Bolt11),
                MintMeltLimits::new(1, 10_000),
                fake_wallet,
            )
            .await
            .unwrap();
        let mint = Arc::new(
            mint_builder
                .with_name("test mint".to_string())
                .with_description("concurrent batch mint test".to_string())
                .with_urls(vec!["https://test-mint".to_string()])
                .with_batch_minting(Some(10), Some(vec!["bolt11".to_string()]))
                .build_with_signatory(signatory)
                .await
                .unwrap(),
        );
        mint.set_quote_ttl(QuoteTTL::new(10000, 10000))
            .await
            .unwrap();
        mint.start().await.unwrap();

        let quote_id = paid_mint_quote(&mint, 64).await;
        let shared_output = mint_request_for_amount(&mint, quote_id.clone(), 32).outputs[0].clone();
        let other_output_1 =
            mint_request_for_amount(&mint, quote_id.clone(), 32).outputs[0].clone();
        let other_output_2 =
            mint_request_for_amount(&mint, quote_id.clone(), 32).outputs[0].clone();

        *second_marker.lock().unwrap() = Some(other_output_2.blinded_secret);

        let batch_1 = batch_mint_req(
            vec![quote_id.clone()],
            Some(vec![64]),
            vec![shared_output.clone(), other_output_1],
        );
        let batch_2 = batch_mint_req(
            vec![quote_id],
            Some(vec![64]),
            vec![shared_output, other_output_2],
        );

        let mint_1 = mint.clone();
        let release_for_1 = release_second.clone();
        let task_1 = tokio::spawn(async move {
            let res = mint_1
                .process_mint_request(crate::mint::MintInput::Batch(batch_1))
                .await;
            release_for_1.notify_one();
            res
        });

        let mint_2 = mint.clone();
        let task_2 = tokio::spawn(async move {
            mint_2
                .process_mint_request(crate::mint::MintInput::Batch(batch_2))
                .await
        });

        let (res_1, res_2) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(task_1, task_2)
        })
        .await
        .expect("concurrent batch mint tasks must not deadlock");
        let ok_res = res_1.unwrap().expect("first batch must succeed");
        let err_res = res_2
            .unwrap()
            .expect_err("second batch with strict subset overlap must fail");
        assert_eq!(ok_res.signatures.len(), 2);
        assert!(
            matches!(err_res, Error::IssuedQuote),
            "concurrent batch with strict subset overlap must return IssuedQuote, got: {err_res:?}"
        );
    }

    #[tokio::test]
    async fn test_partially_signed_outputs_preserve_rejection_error() {
        let mint = create_test_mint().await;

        // First issue a 32-sat quote so we have one already-signed output.
        let earlier_quote = add_paid_onchain_mint_quote(&mint, 32).await;
        let signed_output = issue_single(&mint, earlier_quote, 32).await.outputs[0].clone();

        // Case 1: IssuedQuote with 1 signed output + 1 fresh output must return IssuedQuote,
        // not BlindedMessageAlreadySigned, so wallets without partial 11003 recovery are not stranded.
        let issued_quote = add_paid_onchain_mint_quote(&mint, 64).await;
        issue_single(&mint, issued_quote.clone(), 64).await;

        let fresh_output =
            mint_request_for_amount(&mint, issued_quote.clone(), 32).outputs[0].clone();
        let partial_issued_err = mint_err(
            &mint,
            crate::mint::MintInput::Single(MintRequest {
                quote: issued_quote,
                outputs: vec![signed_output.clone(), fresh_output],
                signature: None,
            }),
        )
        .await;
        assert!(
            matches!(partial_issued_err, Error::IssuedQuote),
            "unexpected error for partially signed outputs on issued quote: {partial_issued_err:?}"
        );

        // Case 2: TransactionUnbalanced with 1 signed output + 1 fresh output must preserve
        // TransactionUnbalanced rather than turning into BlindedMessageAlreadySigned.
        let multi_quote = add_paid_onchain_mint_quote(&mint, 32).await;
        let fresh_output_2 =
            mint_request_for_amount(&mint, multi_quote.clone(), 32).outputs[0].clone();
        let partial_unbalanced_err = mint_err(
            &mint,
            crate::mint::MintInput::Single(MintRequest {
                quote: multi_quote,
                outputs: vec![signed_output, fresh_output_2],
                signature: None,
            }),
        )
        .await;
        assert!(
            matches!(
                partial_unbalanced_err,
                Error::TransactionUnbalanced(32, 64, 0)
            ),
            "unexpected error for partially signed unbalanced outputs: {partial_unbalanced_err:?}"
        );
    }

    #[tokio::test]
    async fn test_repeated_single_multi_payment_mint_request_reports_blinded_message_already_signed(
    ) {
        let mint = create_test_mint().await;
        let quote_id = add_paid_onchain_mint_quote(&mint, 64).await;
        let request = issue_single(&mint, quote_id.clone(), 64).await;

        // Second payment arrives so the quote stays Paid with only 32 sats mintable
        add_onchain_payment(&mint, &quote_id, 32, "onchain-test-payment-2").await;

        let repeat_err = mint_err(&mint, crate::mint::MintInput::Single(request)).await;
        assert!(
            matches!(repeat_err, Error::BlindedMessageAlreadySigned),
            "unexpected error for repeated outputs: {repeat_err:?}"
        );

        let fresh_request = mint_request_for_amount(&mint, quote_id, 64);
        let fresh_err = mint_err(&mint, crate::mint::MintInput::Single(fresh_request)).await;
        assert!(
            matches!(fresh_err, Error::TransactionUnbalanced(32, 64, 0)),
            "unexpected error for fresh outputs: {fresh_err:?}"
        );
    }

    #[tokio::test]
    async fn test_repeated_batch_multi_payment_mint_request_reports_blinded_message_already_signed()
    {
        let mint = create_test_mint().await;
        configure_nut29(&mint, Some(10), Some(vec!["onchain".to_string()])).await;

        // Case 1: expected_amount > mintable (explicit quote_amounts)
        // Case 2: outputs_amount < total_expected_value (no quote_amounts, larger subsequent payment)
        let cases = [
            (Some(vec![64]), 32u64, "onchain-test-payment-2", 32u64),
            (None, 128u64, "onchain-test-payment-3", 128u64),
        ];

        for (quote_amounts, second_payment, payment_id, expected_mintable) in cases {
            let quote_id = add_paid_onchain_mint_quote(&mint, 64).await;
            let outputs = mint_request_for_amount(&mint, quote_id.clone(), 64).outputs;
            let batch_request =
                batch_mint_req(vec![quote_id.clone()], quote_amounts.clone(), outputs);
            mint.process_mint_request(crate::mint::MintInput::Batch(batch_request.clone()))
                .await
                .expect("batch mint request should succeed");

            add_onchain_payment(&mint, &quote_id, second_payment, payment_id).await;

            let repeat_err = mint_err(&mint, crate::mint::MintInput::Batch(batch_request)).await;
            assert!(
                matches!(repeat_err, Error::BlindedMessageAlreadySigned),
                "unexpected error for repeated batch outputs: {repeat_err:?}"
            );

            let fresh_batch = batch_mint_req(
                vec![quote_id.clone()],
                quote_amounts,
                mint_request_for_amount(&mint, quote_id, 64).outputs,
            );
            let fresh_err = mint_err(&mint, crate::mint::MintInput::Batch(fresh_batch)).await;
            assert!(
                matches!(
                    fresh_err,
                    Error::TransactionUnbalanced(actual, 64, 0) if actual == expected_mintable
                ),
                "unexpected error for fresh batch outputs: {fresh_err:?}"
            );
        }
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
