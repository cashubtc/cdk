use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use cdk_common::database::DynMintDatabase;
use cdk_common::melt::MeltQuoteRequest;
use cdk_common::mint::MeltPaymentRequest;
use cdk_common::nut00::KnownMethod;
use cdk_common::nut05::MeltMethodOptions;
use cdk_common::nuts::nut17::{Kind, NotificationPayload};
use cdk_common::payjoin::{
    payjoin_v2_from_extra_json, payjoin_v2_is_expired_at, payjoin_v2_to_bip77_endpoint,
    ONCHAIN_PAYJOIN_DESTINATION_EXTRA_KEY, ONCHAIN_PAYJOIN_EXTRA_KEY,
};
use cdk_common::payment::{
    Bolt11OutgoingPaymentOptions, Bolt12OutgoingPaymentOptions, CustomOutgoingPaymentOptions,
    OutgoingPaymentOptions, PaymentIdentifier,
};
use cdk_common::quote_id::QuoteId;
use cdk_common::subscription::Params;
use cdk_common::{
    BlindSignature, MeltOptions, MeltQuoteBolt12Request, MeltQuoteCreateResponse,
    MeltQuoteCustomRequest, MeltQuoteCustomResponse, MeltQuoteOnchainRequest,
    MeltQuoteOnchainResponse, MeltQuoteResponse,
};
use cdk_signatory::signatory::{ReconstructDleqArguments, Signatory};
use lightning::offers::offer::Offer;
use tokio::task::JoinHandle;
use tracing::instrument;

use super::{
    CurrencyUnit, MeltQuote, MeltQuoteBolt11Request, MeltQuoteBolt11Response,
    MeltQuoteBolt12Response, MeltRequest, Mint, PaymentMethod,
};
use crate::mint::verification::{validate_custom_payment_method, MAX_REQUEST_FIELD_LEN};
use crate::nuts::MeltQuoteState;
use crate::types::PaymentProcessorKey;
use crate::util::unix_time;
use crate::{ensure_cdk, Amount, Error};

pub(crate) mod lease;
pub(crate) mod melt_saga;
pub(crate) mod shared;

#[cfg(test)]
mod tests;

use melt_saga::{MeltSaga, PaymentOutcome};

fn onchain_melt_quote_extra_json(
    payment_extra_json: Option<serde_json::Value>,
    destination_payjoin: Option<&cdk_common::nuts::nut31::PayjoinV2>,
) -> Option<serde_json::Value> {
    let mut extra = payment_extra_json?;
    if let Some(payjoin) = destination_payjoin {
        if payjoin_v2_from_extra_json(Some(&extra)).is_some() {
            if let Some(object) = extra.as_object_mut() {
                object.insert(
                    ONCHAIN_PAYJOIN_DESTINATION_EXTRA_KEY.to_string(),
                    serde_json::to_value(payjoin).ok()?,
                );
            }
        }
    }
    Some(extra)
}

fn pending_melt_wait_timeout() -> Duration {
    if cfg!(test) {
        // Bumped from 100ms to 250ms to reduce flake on loaded CI while
        // keeping the timeout test fast.
        Duration::from_millis(250)
    } else {
        Duration::from_secs(60)
    }
}

fn pending_melt_notification_wait_interval() -> Duration {
    if cfg!(test) {
        Duration::from_millis(10)
    } else {
        Duration::from_secs(1)
    }
}

/// A pending mint melt that can optionally be awaited.
#[derive(Debug)]
pub struct PendingMelt {
    response: MeltQuoteResponse<QuoteId>,
    completion: JoinHandle<Result<MeltQuoteResponse<QuoteId>, Error>>,
}

impl PendingMelt {
    /// Return the immediate pending response (NUT-05 style) without consuming self.
    pub fn pending_response(&self) -> &MeltQuoteResponse<QuoteId> {
        &self.response
    }

    /// Return the immediate pending response (NUT-05 style).
    pub fn into_pending_response(self) -> MeltQuoteResponse<QuoteId> {
        self.response
    }

    /// Whether the caller has to answer with the pending response instead of
    /// awaiting settlement: an onchain payment confirms on chain time, so the
    /// NUT-05 async flow is the only workable one.
    pub fn requires_async_response(&self) -> bool {
        self.response.method() == PaymentMethod::Known(KnownMethod::Onchain)
    }

    async fn wait(self) -> Result<MeltQuoteResponse<QuoteId>, Error> {
        match self.completion.await {
            Ok(result) => result,
            Err(err) => {
                tracing::error!("Background melt task failed to join: {}", err);
                Err(Error::Internal)
            }
        }
    }
}

impl IntoFuture for PendingMelt {
    type Output = Result<MeltQuoteResponse<QuoteId>, Error>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.wait())
    }
}

fn validate_custom_quote_fields(request: &str, extra: &serde_json::Value) -> Result<(), Error> {
    if request.len() > MAX_REQUEST_FIELD_LEN {
        return Err(Error::RequestFieldTooLarge {
            field: "request".to_string(),
            actual: request.len(),
            max: MAX_REQUEST_FIELD_LEN,
        });
    }

    if !extra.is_null() {
        let extra_str = extra.to_string();
        if extra_str.len() > MAX_REQUEST_FIELD_LEN {
            return Err(Error::RequestFieldTooLarge {
                field: "extra".to_string(),
                actual: extra_str.len(),
                max: MAX_REQUEST_FIELD_LEN,
            });
        }
    }

    Ok(())
}

impl Mint {
    /// Load a quote, keeping its response pending until change and cleanup commit.
    pub(super) async fn load_melt_quote_for_response(
        localstore: &DynMintDatabase,
        quote_id: &QuoteId,
    ) -> Result<Option<MeltQuote>, Error> {
        let mut tx = localstore.begin_transaction().await?;
        // Match finalization's quote-before-request lock ordering and use the
        // locked quote for the response instead of reading it twice.
        let mut quote = tx
            .get_melt_quote(quote_id)
            .await?
            .map(|quote| quote.inner());
        if let Some(quote) = quote.as_mut() {
            if quote.state == MeltQuoteState::Paid {
                // Finalization deletes the request atomically with change
                // persistence, including when no change is due. Check this
                // marker before reading signatures after releasing the locks.
                if tx
                    .get_melt_request_and_blinded_messages(quote_id)
                    .await?
                    .is_some()
                {
                    quote.state = MeltQuoteState::Pending;
                    quote.payment_proof = None;
                }
            }
        }
        tx.rollback().await?;
        Ok(quote)
    }

    /// Loads stored change blind signatures for a quote and reconstructs their DLEQ proofs
    /// in a single batched signatory call.
    pub(crate) async fn load_quote_change_with_dleq(
        localstore: &DynMintDatabase,
        signatory: &Arc<dyn Signatory + Send + Sync>,
        quote_id: &QuoteId,
    ) -> Result<Option<Vec<BlindSignature>>, Error> {
        let signatures_and_secrets = localstore
            .get_blind_signatures_and_secret_for_quote(quote_id)
            .await?;

        if signatures_and_secrets.is_empty() {
            return Ok(None);
        }

        let args: Vec<ReconstructDleqArguments> = signatures_and_secrets
            .iter()
            .map(|(blind_signature, blind_secret)| ReconstructDleqArguments {
                blind_signature: blind_signature.clone(),
                blind_secret: *blind_secret,
            })
            .collect();

        let blind_signatures = match signatory.reconstruct_dleq(args).await {
            Ok(with_dleq) => with_dleq,
            Err(Error::SignatureMissingOrInvalid) => {
                tracing::error!(
                    %quote_id,
                    "Stored change signature failed DLEQ reconstruction; possible corrupted state"
                );
                return Err(Error::SignatureMissingOrInvalid);
            }
            Err(err) => {
                tracing::warn!(
                    %quote_id,
                    error = %err,
                    "Could not reconstruct DLEQ for change signatures; serving them without DLEQ"
                );
                signatures_and_secrets
                    .into_iter()
                    .map(|(blind_signature, _)| blind_signature)
                    .collect()
            }
        };

        Ok(Some(blind_signatures))
    }

    /// Loads a settled (non-pending, non-unknown) melt response from the database.
    ///
    /// Returns `Ok(None)` while the quote is still `Pending` or in an `Unknown`
    /// state (backend could not determine status), or while a paid quote still
    /// has outstanding change finalization; the caller should keep
    /// waiting. Returns `Ok(Some(response))` once the quote has reached a
    /// final state (`Paid`, `Failed`, or post-attempt `Unpaid`), with any
    /// change blind signatures attached.
    ///
    /// `Unknown` is treated as "keep waiting" by design: a backend may recover
    /// and report a definitive status through its event stream or an explicit
    /// quote check. A permanently `Unknown` quote eventually returns
    /// `Error::PendingMeltTimeout` to this waiter without changing durable
    /// state.
    async fn load_settled_melt_response(
        localstore: &DynMintDatabase,
        signatory: &Arc<dyn Signatory + Send + Sync>,
        quote_id: &QuoteId,
    ) -> Result<Option<MeltQuoteResponse<QuoteId>>, Error> {
        let quote = Self::load_melt_quote_for_response(localstore, quote_id)
            .await?
            .ok_or(Error::UnknownQuote)?;

        if matches!(
            quote.state,
            MeltQuoteState::Pending | MeltQuoteState::Unknown
        ) {
            return Ok(None);
        }

        let change = Self::load_quote_change_with_dleq(localstore, signatory, quote_id).await?;

        Ok(Some(quote.into_response(change)))
    }

    #[instrument(skip_all)]
    async fn check_melt_request_acceptable(
        &self,
        amount: Amount<CurrencyUnit>,
        method: PaymentMethod,
        request: String,
        options: Option<MeltOptions>,
    ) -> Result<(), Error> {
        let unit = amount.unit().clone();
        let mint_info = self.mint_info().await?;
        let nut05 = mint_info.nuts.nut05;

        ensure_cdk!(!nut05.disabled, Error::MeltingDisabled);

        let settings = nut05
            .get_settings(&unit, &method)
            .ok_or(Error::UnsupportedUnit)?;

        match options {
            Some(MeltOptions::Mpp { mpp: _ }) => {
                let nut15 = mint_info.nuts.nut15;
                // Verify there is no corresponding mint quote.
                // Otherwise a wallet is trying to pay someone internally, but
                // with a multi-part quote. And that's just not possible.
                if (self.localstore.get_mint_quote_by_request(&request).await?).is_some() {
                    return Err(Error::InternalMultiPartMeltQuote);
                }
                // Verify MPP is enabled for unit and method
                if !nut15
                    .methods
                    .into_iter()
                    .any(|m| m.method == method && m.unit == unit)
                {
                    return Err(Error::MppUnitMethodNotSupported(unit, method));
                }
            }
            Some(MeltOptions::Amountless { amountless: _ })
                if method.is_bolt11()
                    && !matches!(
                        settings.options,
                        Some(MeltMethodOptions::Bolt11 { amountless: true })
                    ) =>
            {
                return Err(Error::AmountlessInvoiceNotSupported(unit, method));
            }
            _ => {}
        };

        // Compare using raw values since settings use Amount without unit
        let amount_value = amount.value();
        let is_above_max = matches!(settings.max_amount, Some(max) if amount_value > max.into());
        let is_below_min = matches!(settings.min_amount, Some(min) if amount_value < min.into());
        match is_above_max || is_below_min {
            true => {
                tracing::error!(
                    "Melt amount out of range: {} is not within {} and {}",
                    amount,
                    settings.min_amount.unwrap_or_default(),
                    settings.max_amount.unwrap_or_default(),
                );
                Err(Error::AmountOutofLimitRange(
                    settings.min_amount.unwrap_or_default(),
                    settings.max_amount.unwrap_or_default(),
                    amount.into(),
                ))
            }
            false => Ok(()),
        }
    }

    /// Get melt quote for BOLT11, BOLT12, or Custom payment methods
    ///
    /// This function accepts a `MeltQuoteRequest` enum and delegates to the
    /// appropriate handler based on the request type.
    #[instrument(skip_all)]
    pub async fn get_melt_quote(
        &self,
        melt_quote_request: MeltQuoteRequest,
    ) -> Result<MeltQuoteCreateResponse<QuoteId>, Error> {
        match melt_quote_request {
            MeltQuoteRequest::Bolt11(bolt11_request) => Ok(MeltQuoteCreateResponse::Bolt11(
                self.get_melt_bolt11_quote_impl(&bolt11_request).await?,
            )),
            MeltQuoteRequest::Bolt12(bolt12_request) => Ok(MeltQuoteCreateResponse::Bolt12(
                self.get_melt_bolt12_quote_impl(&bolt12_request).await?,
            )),
            MeltQuoteRequest::Onchain(onchain_request) => Ok(MeltQuoteCreateResponse::Onchain(
                self.get_melt_onchain_quote_impl(&onchain_request).await?,
            )),
            MeltQuoteRequest::Custom(request) => {
                let quote = self.get_melt_custom_quote_impl(&request).await?;
                let method = PaymentMethod::from(request.method.as_str());

                Ok(MeltQuoteCreateResponse::Custom((method, quote)))
            }
        }
    }

    /// Implementation of get_melt_bolt11_quote
    #[instrument(skip_all)]
    async fn get_melt_bolt11_quote_impl(
        &self,
        melt_request: &MeltQuoteBolt11Request,
    ) -> Result<MeltQuoteBolt11Response<QuoteId>, Error> {
        #[cfg(feature = "prometheus")]
        let metrics = super::MintMetricGuard::new("get_melt_bolt11_quote");

        let result = async {
            let MeltQuoteBolt11Request {
                request,
                unit,
                options,
                ..
            } = melt_request;

            let payment_backend = self
                .payment_processors
                .get(&PaymentProcessorKey::new(
                    unit.clone(),
                    PaymentMethod::Known(KnownMethod::Bolt11),
                ))
                .ok_or_else(|| {
                    tracing::info!("Could not get payment backend for {}, bolt11 ", unit);

                    Error::UnsupportedUnit
                })?;

            // Pre-generate the quote id so we can pass it to the backend in both
            // `get_payment_quote` and the eventual `make_payment`, and use the same
            // id when we persist the quote below.
            let quote_id = cdk_common::QuoteId::new();

            let bolt11 = Bolt11OutgoingPaymentOptions {
                bolt11: melt_request.request.clone(),
                max_fee_amount: None,
                timeout_secs: None,
                melt_options: melt_request.options,
                quote_id: quote_id.clone(),
            };

            let payment_quote = payment_backend
                .get_payment_quote(
                    &melt_request.unit,
                    OutgoingPaymentOptions::Bolt11(Box::new(bolt11)),
                )
                .await
                .map_err(|err| {
                    tracing::error!(
                        "Could not get payment quote for mint quote, {} bolt11, {}",
                        unit,
                        err
                    );

                    err
                })?;

            if payment_quote.unit() != unit {
                return Err(Error::UnitMismatch);
            }

            // Validate using processor quote amount for currency conversion
            self.check_melt_request_acceptable(
                payment_quote.amount.clone(),
                PaymentMethod::Known(KnownMethod::Bolt11),
                request.to_string(),
                *options,
            )
            .await?;

            // Extract values for quote creation
            let quote_amount = payment_quote.amount;
            let quote_fee = payment_quote.fee;

            let melt_ttl = self.quote_ttl().await?.melt_ttl;

            let quote = MeltQuote::new(
                Some(quote_id),
                MeltPaymentRequest::Bolt11 {
                    bolt11: request.clone(),
                },
                unit.clone(),
                quote_amount.clone(),
                quote_fee,
                unix_time() + melt_ttl,
                payment_quote.request_lookup_id.clone(),
                *options,
                PaymentMethod::Known(KnownMethod::Bolt11),
                payment_quote.extra_json,
                payment_quote.estimated_blocks,
            );

            let mut tx = self.localstore.begin_transaction().await?;
            tx.add_melt_quote(quote.clone()).await?;
            tx.commit().await?;

            tracing::info!(
                quote_id = %quote.id,
                method = %quote.payment_method,
                unit = %quote.unit,
                amount = %quote.amount(),
                fee_reserve = %quote.fee_reserve(),
                request_lookup_id = ?quote.request_lookup_id,
                expiry = quote.expiry,
                state = %quote.state,
                "melt quote created and persisted",
            );

            Ok(quote.into())
        }
        .await;

        #[cfg(feature = "prometheus")]
        {
            metrics.record(result.is_ok());
        }

        result
    }

    /// Implementation of get_melt_bolt12_quote
    #[instrument(skip_all)]
    async fn get_melt_bolt12_quote_impl(
        &self,
        melt_request: &MeltQuoteBolt12Request,
    ) -> Result<MeltQuoteBolt12Response<QuoteId>, Error> {
        #[cfg(feature = "prometheus")]
        let metrics = super::MintMetricGuard::new("get_melt_bolt12_quote");

        let result = async {
            let MeltQuoteBolt12Request {
                request,
                unit,
                options,
            } = melt_request;

            let payment_backend = self
                .payment_processors
                .get(&PaymentProcessorKey::new(
                    unit.clone(),
                    PaymentMethod::Known(KnownMethod::Bolt12),
                ))
                .ok_or_else(|| {
                    tracing::info!("Could not get payment backend for {}, bolt12 ", unit);

                    Error::UnsupportedUnit
                })?;

            let offer = Offer::from_str(&melt_request.request).map_err(|_| Error::Bolt12parse)?;

            let quote_id = cdk_common::QuoteId::new();

            let outgoing_payment_options = Bolt12OutgoingPaymentOptions {
                offer: offer.clone(),
                max_fee_amount: None,
                timeout_secs: None,
                melt_options: *options,
                quote_id: quote_id.clone(),
            };

            let payment_quote = payment_backend
                .get_payment_quote(
                    &melt_request.unit,
                    OutgoingPaymentOptions::Bolt12(Box::new(outgoing_payment_options)),
                )
                .await
                .map_err(|err| {
                    tracing::error!(
                        "Could not get payment quote for mint quote, {} bolt12, {}",
                        unit,
                        err
                    );

                    err
                })?;

            if payment_quote.unit() != unit {
                return Err(Error::UnitMismatch);
            }

            // Validate using processor quote amount for currency conversion
            self.check_melt_request_acceptable(
                payment_quote.amount.clone(),
                PaymentMethod::Known(KnownMethod::Bolt12),
                request.clone(),
                *options,
            )
            .await?;

            // Extract values for quote creation
            let quote_amount = payment_quote.amount;
            let quote_fee = payment_quote.fee;

            let payment_request = MeltPaymentRequest::Bolt12 {
                offer: Box::new(offer),
            };

            let quote = MeltQuote::new(
                Some(quote_id),
                payment_request,
                unit.clone(),
                quote_amount.clone(),
                quote_fee,
                unix_time() + self.quote_ttl().await?.melt_ttl,
                payment_quote.request_lookup_id.clone(),
                *options,
                PaymentMethod::Known(KnownMethod::Bolt12),
                payment_quote.extra_json,
                payment_quote.estimated_blocks,
            );

            let mut tx = self.localstore.begin_transaction().await?;
            tx.add_melt_quote(quote.clone()).await?;
            tx.commit().await?;

            tracing::info!(
                quote_id = %quote.id,
                method = %quote.payment_method,
                unit = %quote.unit,
                amount = %quote.amount(),
                fee_reserve = %quote.fee_reserve(),
                request_lookup_id = ?quote.request_lookup_id,
                expiry = quote.expiry,
                state = %quote.state,
                "melt quote created and persisted",
            );

            Ok(quote.into())
        }
        .await;

        #[cfg(feature = "prometheus")]
        {
            metrics.record(result.is_ok());
        }

        result
    }

    /// Implementation of get_melt_onchain_quote
    #[instrument(skip_all)]
    async fn get_melt_onchain_quote_impl(
        &self,
        melt_request: &MeltQuoteOnchainRequest,
    ) -> Result<MeltQuoteOnchainResponse<QuoteId>, Error> {
        #[cfg(feature = "prometheus")]
        let metrics = super::MintMetricGuard::new("get_melt_onchain_quote");

        let result = async {
            let unit = &melt_request.unit;

            let payment_backend = self
                .payment_processors
                .get(&PaymentProcessorKey::new(
                    unit.clone(),
                    PaymentMethod::Known(KnownMethod::Onchain),
                ))
                .ok_or_else(|| {
                    tracing::info!("Could not get payment backend for {}, onchain ", unit);
                    Error::UnsupportedUnit
                })?;

            // Generate the authoritative `QuoteId` on the mint side *before*
            // calling the backend. The onchain contract
            // ([`OnchainOutgoingPaymentOptions.quote_id`]) requires backends to
            // echo this value verbatim in
            // [`PaymentQuoteResponse.request_lookup_id`] as
            // `PaymentIdentifier::QuoteId(..)`; we validate that echo below and
            // use our locally-generated id as the `MeltQuote.id` so the flow is
            // no longer self-referential via the backend response.
            let quote_id = QuoteId::new();

            if let Some(payjoin) = melt_request.payjoin.as_ref() {
                if payjoin_v2_is_expired_at(payjoin, unix_time()) {
                    return Err(Error::Custom("Payjoin parameters are expired".to_string()));
                }
                payjoin_v2_to_bip77_endpoint(payjoin)
                    .map_err(|err| Error::Custom(format!("Invalid Payjoin parameters: {err}")))?;
            }

            let payjoin_metadata = melt_request.payjoin.as_ref().map(|payjoin| {
                serde_json::json!({
                    ONCHAIN_PAYJOIN_EXTRA_KEY: payjoin,
                })
                .to_string()
            });

            let outgoing_payment_options = cdk_common::payment::OnchainOutgoingPaymentOptions {
                address: melt_request.request.clone(),
                amount: melt_request.amount.with_unit(unit.clone()),
                max_fee_amount: None,
                quote_id: quote_id.clone(),
                // No selection at quote creation: the backend enumerates all
                // available `fee_options` and the wallet picks one (echoed back
                // as `fee_index`) when executing the melt.
                fee_index: None,
                metadata: payjoin_metadata,
            };

            let payment_quote = payment_backend
                .get_payment_quote(
                    unit,
                    OutgoingPaymentOptions::Onchain(Box::new(outgoing_payment_options)),
                )
                .await
                .map_err(|err| {
                    tracing::error!(
                        "Could not get payment quote for mint quote, {} onchain, {}",
                        unit,
                        err
                    );
                    err
                })?;

            if payment_quote.unit() != unit {
                return Err(Error::UnitMismatch);
            }

            // Enforce the onchain quote-id echo contract: the backend MUST return
            // `Some(PaymentIdentifier::QuoteId(quote_id))` matching the value we
            // supplied. Anything else is a contract violation; reject loudly
            // instead of silently accepting whatever the backend decided to
            // synthesize.
            match &payment_quote.request_lookup_id {
                Some(PaymentIdentifier::QuoteId(id)) if id == &quote_id => {}
                got => {
                    return Err(Error::OnchainQuoteLookupIdMismatch {
                        expected: quote_id,
                        got: got.clone(),
                    });
                }
            }

            // Validate using processor quote amount for currency conversion
            self.check_melt_request_acceptable(
                payment_quote.amount.clone(),
                PaymentMethod::Known(KnownMethod::Onchain),
                melt_request.request.clone(),
                None,
            )
            .await?;

            let melt_ttl = self.quote_ttl().await?.melt_ttl;

            // Store `request_lookup_id` deterministically from the mint-generated
            // `quote_id` rather than cloning the backend response, so the
            // persisted lookup id no longer depends on backend behavior beyond
            // the validated echo.
            let request_lookup_id = Some(PaymentIdentifier::QuoteId(quote_id.clone()));

            // Onchain backends must return explicit `fee_options`; the mint
            // validates them before persisting the quote.
            let Some(fee_options) = payment_quote.fee_options.clone() else {
                return Err(Error::OnchainFeeOptionsEmpty);
            };

            // `MeltQuote::new_onchain` applies the NUT validation. Failures are
            // returned before the quote is persisted, so a backend that violates
            // the contract never leaves state behind in the mint.
            let extra_json = onchain_melt_quote_extra_json(
                payment_quote.extra_json,
                melt_request.payjoin.as_ref(),
            );

            let quote = MeltQuote::new_onchain(
                Some(quote_id),
                MeltPaymentRequest::Onchain {
                    address: melt_request.request.clone(),
                },
                unit.clone(),
                payment_quote.amount,
                unix_time() + melt_ttl,
                request_lookup_id,
                extra_json,
                fee_options,
            )?;

            let mut tx = self.localstore.begin_transaction().await?;
            tx.add_melt_quote(quote.clone()).await?;
            tx.commit().await?;

            tracing::info!(
                quote_id = %quote.id,
                method = %quote.payment_method,
                unit = %quote.unit,
                amount = %quote.amount(),
                fee_reserve = %quote.fee_reserve(),
                request_lookup_id = ?quote.request_lookup_id,
                expiry = quote.expiry,
                state = %quote.state,
                "melt quote created and persisted",
            );

            Ok(quote.into())
        }
        .await;

        #[cfg(feature = "prometheus")]
        {
            metrics.record(result.is_ok());
        }

        result
    }

    /// Implementation of get_melt_custom_quote
    #[instrument(skip_all)]
    async fn get_melt_custom_quote_impl(
        &self,
        melt_request: &MeltQuoteCustomRequest,
    ) -> Result<MeltQuoteCustomResponse<QuoteId>, Error> {
        #[cfg(feature = "prometheus")]
        let metrics = super::MintMetricGuard::new("get_melt_custom_quote");

        let result = async {
            let MeltQuoteCustomRequest {
                request,
                unit,
                method,
                amount,
                extra,
            } = melt_request;

            let payment_method = PaymentMethod::from(method.as_str());
            validate_custom_payment_method(&payment_method)?;
            validate_custom_quote_fields(request, extra)?;

            let payment_backend = self
                .payment_processors
                .get(&PaymentProcessorKey::new(
                    unit.clone(),
                    payment_method.clone(),
                ))
                .ok_or_else(|| {
                    tracing::info!("Could not get payment backend for {}, {} ", unit, method);
                    Error::UnsupportedUnit
                })?;

            // Convert extra serde_json::Value to JSON string if not null
            let extra_json = if extra.is_null() {
                None
            } else {
                Some(extra.to_string())
            };

            let quote_id = cdk_common::QuoteId::new();

            let custom_options =
                OutgoingPaymentOptions::Custom(Box::new(CustomOutgoingPaymentOptions {
                    method: method.to_string(),
                    request: request.clone(),
                    amount: (*amount).map(|a| a.with_unit(unit.clone())),
                    max_fee_amount: None,
                    timeout_secs: None,
                    melt_options: None,
                    extra_json,
                    quote_id: quote_id.clone(),
                }));

            let payment_quote = payment_backend
                .get_payment_quote(&melt_request.unit, custom_options)
                .await
                .map_err(|err| {
                    tracing::error!(
                        "Could not get payment quote for melt quote, {} {}, {}",
                        unit,
                        method,
                        err
                    );
                    Error::UnsupportedUnit
                })?;

            if payment_quote.unit() != unit {
                return Err(Error::UnitMismatch);
            }

            // For custom methods, we don't validate amount limits upfront since
            // the payment processor handles method-specific validation
            self.check_melt_request_acceptable(
                payment_quote.amount.clone(),
                payment_method.clone(),
                request.clone(),
                None, // Custom methods don't use options
            )
            .await?;

            let melt_ttl = self.quote_ttl().await?.melt_ttl;

            // Extract values for quote creation
            let quote_amount = payment_quote.amount;
            let quote_fee = payment_quote.fee;

            let quote = MeltQuote::new(
                Some(quote_id),
                MeltPaymentRequest::Custom {
                    method: method.to_string(),
                    request: request.clone(),
                },
                unit.clone(),
                quote_amount.clone(),
                quote_fee,
                unix_time() + melt_ttl,
                payment_quote.request_lookup_id.clone(),
                None, // Custom methods don't use options
                payment_method,
                payment_quote.extra_json,
                payment_quote.estimated_blocks,
            );

            let mut tx = self.localstore.begin_transaction().await?;
            tx.add_melt_quote(quote.clone()).await?;
            tx.commit().await?;

            tracing::info!(
                quote_id = %quote.id,
                method = %quote.payment_method,
                unit = %quote.unit,
                amount = %quote.amount(),
                fee_reserve = %quote.fee_reserve(),
                request_lookup_id = ?quote.request_lookup_id,
                expiry = quote.expiry,
                state = %quote.state,
                "melt quote created and persisted",
            );

            Ok(quote.into())
        }
        .await;

        #[cfg(feature = "prometheus")]
        {
            metrics.record(result.is_ok());
        }

        result
    }

    /// Check melt quote status
    ///
    /// Takes `expected_method` rather than leaving the caller to check the
    /// scoping separately, which cost a second read of the quote. A quote
    /// created for another method is rejected before the pending-melt handling
    /// below can act on it.
    #[instrument(skip(self))]
    pub async fn check_melt_quote(
        &self,
        quote_id: &QuoteId,
        expected_method: Option<&PaymentMethod>,
    ) -> Result<MeltQuoteResponse<QuoteId>, Error> {
        #[cfg(feature = "prometheus")]
        let metrics = super::MintMetricGuard::new("check_melt_quote");

        let result = async {
            let mut quote = self
                .localstore
                .get_melt_quote(quote_id)
                .await?
                .ok_or(Error::UnknownQuote)?;

            if expected_method.is_some_and(|expected| &quote.payment_method != expected) {
                return Err(Error::InvalidPaymentMethod);
            }

            self.handle_pending_melt_quote(&mut quote).await?;
            let quote = Self::load_melt_quote_for_response(&self.localstore, quote_id)
                .await?
                .ok_or(Error::UnknownQuote)?;

            let change =
                Self::load_quote_change_with_dleq(&self.localstore, &self.signatory, quote_id)
                    .await?;

            let response = match quote.payment_method {
                PaymentMethod::Known(KnownMethod::Bolt11) => {
                    MeltQuoteResponse::Bolt11(MeltQuoteBolt11Response {
                        quote: quote.id.clone(),
                        state: quote.state,
                        expiry: quote.expiry,
                        amount: quote.amount().into(),
                        fee_reserve: quote.fee_reserve().into(),
                        payment_preimage: quote.payment_proof.clone(),
                        change: change.clone(),
                        request: Some(quote.request.to_string()),
                        unit: Some(quote.unit.clone()),
                        method: PaymentMethod::Known(KnownMethod::Bolt11),
                    })
                }
                PaymentMethod::Known(KnownMethod::Bolt12) => {
                    MeltQuoteResponse::Bolt12(MeltQuoteBolt12Response {
                        quote: quote.id.clone(),
                        state: quote.state,
                        expiry: quote.expiry,
                        amount: quote.amount().into(),
                        fee_reserve: quote.fee_reserve().into(),
                        payment_preimage: quote.payment_proof.clone(),
                        change: change.clone(),
                        request: Some(quote.request.to_string()),
                        unit: Some(quote.unit.clone()),
                        method: PaymentMethod::Known(KnownMethod::Bolt12),
                    })
                }
                PaymentMethod::Known(KnownMethod::Onchain) => {
                    let mut response: MeltQuoteOnchainResponse<QuoteId> = quote.clone().into();
                    response.change = change.clone();
                    MeltQuoteResponse::Onchain(response)
                }
                _ => {
                    let mut custom_response: MeltQuoteCustomResponse<QuoteId> =
                        quote.clone().into();
                    custom_response.change = change;
                    MeltQuoteResponse::Custom((quote.payment_method.clone(), custom_response))
                }
            };

            Ok(response)
        }
        .await;

        #[cfg(feature = "prometheus")]
        {
            metrics.record(result.is_ok());
        }

        result
    }

    /// Get the configured payment method for an existing melt quote.
    #[instrument(skip(self))]
    pub async fn get_melt_quote_method(&self, quote_id: &QuoteId) -> Result<PaymentMethod, Error> {
        let quote = self
            .localstore
            .get_melt_quote(quote_id)
            .await?
            .ok_or(Error::UnknownQuote)?;

        Ok(quote.payment_method)
    }

    /// Melt counterpart of [`Mint::ensure_mint_quote_methods`].
    ///
    /// Melting has no folded form: the check has to clear before the payment
    /// executes, and a mismatch caught afterwards would report an error for a
    /// payment that already settled and burned the inputs.
    pub async fn ensure_melt_quote_method<M>(
        &self,
        method: M,
        quote_id: &QuoteId,
    ) -> Result<(), Error>
    where
        M: Into<PaymentMethod>,
    {
        if self.get_melt_quote_method(quote_id).await? != method.into() {
            return Err(Error::InvalidPaymentMethod);
        }

        Ok(())
    }

    /// Get melt quotes
    #[instrument(skip_all)]
    pub async fn melt_quotes(&self) -> Result<Vec<MeltQuote>, Error> {
        let quotes = self.localstore.get_melt_quotes().await?;
        Ok(quotes)
    }

    /// Melt
    ///
    /// Uses MeltSaga typestate pattern for atomic transaction handling with automatic rollback on failure.
    ///
    /// The melt completes in a task owned by the mint, whether or not the
    /// returned [`PendingMelt`] is awaited. A mint that is stopping or stopped
    /// does not start it, and returns [`Error::ShuttingDown`].
    #[instrument(skip_all)]
    pub async fn melt(
        self: &Arc<Self>,
        melt_request: &MeltRequest<QuoteId>,
    ) -> Result<PendingMelt, Error> {
        // Admit the melt before it reserves anything. The permit moves into
        // the completion task, so the mint owns the melt until it ends.
        let permit = self.operations.admit()?;
        let closing = permit.closing();

        let mint = Arc::clone(self);
        let request = melt_request.clone();
        let (ready, pending) = tokio::sync::oneshot::channel();
        let completion = permit.spawn(tracing::Instrument::in_current_span(async move {
            mint.run_melt(&request, closing, ready).await
        }));
        match pending.await {
            Ok(response) => Ok(PendingMelt {
                response,
                completion,
            }),
            // The task ended before it announced a pending melt, so the melt
            // failed during verification or setup and this caller is still
            // the one waiting for it.
            Err(_) => match completion.await {
                // Unreachable: a melt that gets past setup announces itself.
                Ok(Ok(_)) => Err(Error::Internal),
                Ok(Err(err)) => Err(err),
                // Verification and setup used to run in the caller. Hand a
                // panic back to it, as a swap does.
                Err(err) => match err.try_into_panic() {
                    Ok(panic) => std::panic::resume_unwind(panic),
                    Err(err) => {
                        tracing::error!("Background melt task failed to join: {}", err);
                        Err(Error::Internal)
                    }
                },
            },
        }
    }

    async fn run_melt(
        self: &Arc<Self>,
        melt_request: &MeltRequest<QuoteId>,
        closing: tokio_util::sync::CancellationToken,
        ready: tokio::sync::oneshot::Sender<MeltQuoteResponse<QuoteId>>,
    ) -> Result<MeltQuoteResponse<QuoteId>, Error> {
        // Check max outputs limit (if change outputs are provided)
        if let Some(outputs) = melt_request.outputs() {
            let outputs_count = outputs.len();
            if outputs_count > self.max_outputs {
                tracing::warn!(
                    "Melt request exceeds max outputs limit: {} > {}",
                    outputs_count,
                    self.max_outputs
                );
                return Err(Error::MaxOutputsExceeded {
                    actual: outputs_count,
                    max: self.max_outputs,
                });
            }
        }

        let verification = self.verify_inputs(melt_request.inputs()).await?;

        // Fetch the quote to get payment_method for operation tracking
        let quote_id = melt_request.quote().clone();
        let quote = self
            .localstore
            .get_melt_quote(&quote_id)
            .await?
            .ok_or(Error::UnknownQuote)?;

        // Keep status checks and payment events behind the live dispatch for
        // this quote. Without this process-local guard, a check could observe
        // Unpaid before `make_payment` dispatches, compensate the saga, and
        // then allow the payment task to continue.
        let quote_lock = self.melt_quote_lock(&quote_id).await;
        let active_melt_guard = quote_lock.lock_owned().await;

        let init_saga = MeltSaga::new(
            Arc::clone(self),
            self.localstore.clone(),
            std::sync::Arc::clone(&self.pubsub_manager),
        );

        // Step 1: Setup (TX1 - reserves inputs and outputs)
        let (setup_saga, mut lease) = init_saga
            .setup_with_lease(
                melt_request,
                verification,
                quote.payment_method.clone(),
                |quote| {
                    lease::MeltLease::owned(self.localstore.clone(), quote, self.operations.clone())
                },
            )
            .await?;
        let quote_id_for_log = quote_id.clone();
        let localstore = self.localstore();
        let pubsub = self.pubsub_manager();
        let signatory = self.signatory.clone();

        let quote_for_spawn = quote.clone();
        let mut pending = quote;
        pending.state = MeltQuoteState::Pending;
        let _ = ready.send(pending.into_response(None));

        tracing::debug!(
            "Starting background melt completion for quote: {}",
            quote_id_for_log
        );

        let payment_outcome = lease
            .run(async {
                let (setup_saga, settlement) =
                    setup_saga.attempt_internal_settlement(melt_request).await?;
                setup_saga.make_payment(settlement).await
            })
            .await;

        let result = match payment_outcome {
            Ok(PaymentOutcome::Confirmed(payment_saga)) => lease.run(payment_saga.finalize()).await,
            Ok(PaymentOutcome::Pending {
                #[cfg(feature = "prometheus")]
                metrics,
            }) => {
                lease.release().await;
                drop(active_melt_guard);
                let settlement = async {
                    // Wait for the background task to complete the payment
                    let kind = match quote_for_spawn.payment_method {
                        PaymentMethod::Known(KnownMethod::Bolt11) => Kind::Bolt11MeltQuote,
                        PaymentMethod::Known(KnownMethod::Bolt12) => Kind::Bolt12MeltQuote,
                        PaymentMethod::Known(KnownMethod::Onchain) => Kind::OnchainMeltQuote,
                        PaymentMethod::Custom(ref method) => {
                            Kind::Custom(format!("{}_melt_quote", method))
                        }
                    };

                    let sub_id = crate::subscription::SubId::from(format!(
                        "melt_sync_wait_{}",
                        quote_id_for_log
                    ));
                    let params = Params {
                        id: Arc::new(sub_id),
                        kind,
                        filters: vec![quote_id_for_log.to_string()],
                    };

                    let mut sub = match pubsub.subscribe(params) {
                        Ok(sub) => sub,
                        Err(_err) => return Err(Error::Internal),
                    };

                    let start = tokio::time::Instant::now();

                    loop {
                        if let Some(response) = Self::load_settled_melt_response(
                            &localstore,
                            &signatory,
                            &quote_id_for_log,
                        )
                        .await?
                        {
                            return Ok(response);
                        }

                        if start.elapsed() >= pending_melt_wait_timeout() {
                            return Err(Error::PendingMeltTimeout {
                                last_backend_error: None,
                            });
                        }

                        let Ok(maybe_event) = tokio::time::timeout(
                            pending_melt_notification_wait_interval(),
                            sub.recv(),
                        )
                        .await
                        else {
                            continue;
                        };

                        if let Some(event) = maybe_event {
                            let (event_quote_id, state) = match event.into_inner() {
                                NotificationPayload::MeltQuoteBolt11Response(r) => {
                                    (r.quote, r.state)
                                }
                                NotificationPayload::MeltQuoteBolt12Response(r) => {
                                    (r.quote, r.state)
                                }
                                NotificationPayload::CustomMeltQuoteResponse(_, r) => {
                                    (r.quote, r.state)
                                }
                                // Onchain is the one method where the subscription
                                // fast-path is most valuable, because confirmation is
                                // inherently asynchronous. We subscribe to
                                // `OnchainMeltQuote` events above (see `Kind` mapping)
                                // and must handle them here; otherwise onchain waiters
                                // would rely solely on the
                                // explicit quote-check path.
                                NotificationPayload::MeltQuoteOnchainResponse(r) => {
                                    (r.quote, r.state)
                                }
                                _ => continue,
                            };

                            if event_quote_id == quote_id_for_log
                                && state != MeltQuoteState::Pending
                            {
                                if let Some(response) = Self::load_settled_melt_response(
                                    &localstore,
                                    &signatory,
                                    &quote_id_for_log,
                                )
                                .await?
                                {
                                    return Ok(response);
                                }

                                if start.elapsed() >= pending_melt_wait_timeout() {
                                    return Err(Error::PendingMeltTimeout {
                                        last_backend_error: None,
                                    });
                                }

                                let Ok(maybe_event) = tokio::time::timeout(
                                    pending_melt_notification_wait_interval(),
                                    sub.recv(),
                                )
                                .await
                                else {
                                    continue;
                                };

                                if let Some(event) = maybe_event {
                                    let (event_quote_id, state) = match event.into_inner() {
                                        NotificationPayload::MeltQuoteBolt11Response(r) => {
                                            (r.quote, r.state)
                                        }
                                        NotificationPayload::MeltQuoteBolt12Response(r) => {
                                            (r.quote, r.state)
                                        }
                                        NotificationPayload::CustomMeltQuoteResponse(_, r) => {
                                            (r.quote, r.state)
                                        }
                                        // Onchain is the one method where the subscription
                                        // fast-path is most valuable, because confirmation is
                                        // inherently asynchronous. We subscribe to
                                        // `OnchainMeltQuote` events above (see `Kind` mapping)
                                        // and must handle them here; otherwise onchain waiters
                                        // would rely solely on the
                                        // explicit quote-check path.
                                        NotificationPayload::MeltQuoteOnchainResponse(r) => {
                                            (r.quote, r.state)
                                        }
                                        _ => continue,
                                    };

                                    if event_quote_id == quote_id_for_log
                                        && state != MeltQuoteState::Pending
                                    {
                                        if let Some(response) = Self::load_settled_melt_response(
                                            &localstore,
                                            &signatory,
                                            &quote_id_for_log,
                                        )
                                        .await?
                                        {
                                            return Ok(response);
                                        }
                                    }
                                }
                            }
                        }
                    }
                };

                // From here this task only waits: the lease is released
                // and the payment settles through payment events or a
                // status check. A stopping mint therefore ends the wait
                // at once instead of draining it. The melt stays pending,
                // exactly as when the wait times out.
                let result = tokio::select! {
                    biased;
                    _ = closing.cancelled() => Err(Error::PendingMeltTimeout {
                        last_backend_error: None,
                    }),
                    result = settlement => result,
                };

                #[cfg(feature = "prometheus")]
                if let Some(metrics) = metrics {
                    metrics.record(result.is_ok());
                }

                result
            }
            Err(err) => Err(err),
        };
        lease.release().await;

        match &result {
            Ok(_) => {
                tracing::debug!(
                    "Background melt completed successfully for quote: {}",
                    quote_id_for_log
                );
            }
            Err(e) => {
                tracing::error!(
                    "Background melt completion failed for quote {}: {}",
                    quote_id_for_log,
                    e
                );
            }
        }

        result
    }
}
