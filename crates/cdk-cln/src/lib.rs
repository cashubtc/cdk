//! CDK lightning backend for CLN

#![doc = include_str!("../README.md")]

use std::path::PathBuf;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use bitcoin::hashes::sha256;
use cdk_common::amount::Amount;
use cdk_common::common::FeeReserve;
use cdk_common::database::DynKVStore;
use cdk_common::nuts::{CurrencyUnit, MeltOptions, MeltQuoteState};
use cdk_common::payment::{
    self, Bolt11IncomingPaymentOptions, Bolt12IncomingPaymentOptions,
    CreateIncomingPaymentResponse, Event, IncomingPaymentOptions, MakePaymentResponse, MintPayment,
    OutgoingPaymentOptions, PaymentIdentifier, PaymentQuoteResponse, SettingsResponse,
    WaitPaymentResponse,
};
use cdk_common::util::{hex, unix_time};
use cdk_common::{Bolt11Invoice, QuoteId};
use cln_rpc::model::requests::{
    DecodeRequest, FetchinvoiceRequest, InvoiceRequest, ListinvoicesRequest, ListpaysRequest,
    ListsendpaysRequest, OfferRequest, WaitanyinvoiceRequest, XpayRequest,
};
use cln_rpc::model::responses::{
    DecodeResponse, InvoiceResponse, ListinvoicesInvoices, ListinvoicesInvoicesStatus,
    ListpaysPays, ListpaysPaysStatus, ListsendpaysPaymentsStatus, WaitanyinvoiceResponse,
    WaitanyinvoiceStatus,
};
use cln_rpc::primitives::{Amount as CLN_Amount, AmountOrAny, Sha256};
use cln_rpc::ClnRpc;
use error::Error;
use futures::{Stream, StreamExt};
use tokio_util::sync::CancellationToken;
use tracing::instrument;
use uuid::Uuid;

pub mod error;

// KV Store constants for CLN
const CLN_KV_PRIMARY_NAMESPACE: &str = "cdk_cln_lightning_backend";
const CLN_KV_SECONDARY_NAMESPACE: &str = "payment_indices";
const CLN_KV_BOLT12_OUTGOING_SECONDARY_NAMESPACE: &str = "bolt12_outgoing_payments";
const CLN_KV_BOLT12_CLEANUP_MARKER: &[u8] = b"cleanup-in-progress";
const LAST_PAY_INDEX_KV_KEY: &str = "last_pay_index";
/// Number of `xpay` invocations dispatched for a payment hash that have not
/// yet returned, keyed by the hex payment hash.
const CLN_KV_XPAY_DISPATCH_SECONDARY_NAMESPACE: &str = "xpay_dispatches";
const XPAY_DISPATCH_UPDATE_ATTEMPTS: usize = 16;
const XPAY_DESTINATION_PERMANENT_FAILURE_ERROR_CODE: i32 = 203;
const XPAY_ROUTE_NOT_FOUND_ERROR_CODE: i32 = 205;
const XPAY_ROUTE_TOO_EXPENSIVE_ERROR_CODE: i32 = 206;
const XPAY_INVOICE_EXPIRED_ERROR_CODE: i32 = 207;

/// CLN mint backend
#[derive(Clone)]
pub struct Cln {
    rpc_socket: PathBuf,
    fee_reserve: FeeReserve,
    expose_private_channels: bool,
    bolt12: bool,
    wait_invoice_cancel_token: CancellationToken,
    wait_invoice_is_active: Arc<AtomicBool>,
    kv_store: DynKVStore,
}

impl std::fmt::Debug for Cln {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cln")
            .field("rpc_socket", &self.rpc_socket)
            .field("fee_reserve", &self.fee_reserve)
            .finish_non_exhaustive()
    }
}

impl Cln {
    /// Create new [`Cln`]
    pub async fn new(
        rpc_socket: PathBuf,
        fee_reserve: FeeReserve,
        expose_private_channels: bool,
        kv_store: DynKVStore,
    ) -> Result<Self, Error> {
        Ok(Self {
            rpc_socket,
            fee_reserve,
            expose_private_channels,
            bolt12: true,
            wait_invoice_cancel_token: CancellationToken::new(),
            wait_invoice_is_active: Arc::new(AtomicBool::new(false)),
            kv_store,
        })
    }

    /// Enable or disable BOLT12 support.
    pub fn with_bolt12(mut self, bolt12: bool) -> Self {
        self.bolt12 = bolt12;
        self
    }
}

#[async_trait]
impl MintPayment for Cln {
    type Err = payment::Error;

    async fn get_settings(&self) -> Result<SettingsResponse, Self::Err> {
        use std::collections::HashMap;
        Ok(SettingsResponse {
            unit: CurrencyUnit::Msat.to_string(),
            bolt11: Some(payment::Bolt11Settings {
                mpp: true,
                amountless: true,
                invoice_description: true,
            }),
            bolt12: self.bolt12.then_some(payment::Bolt12Settings {
                amountless: true,
                invoice_description: true,
            }),
            onchain: None,
            custom: HashMap::new(),
        })
    }

    /// Is payment event stream active
    fn is_payment_event_stream_active(&self) -> bool {
        self.wait_invoice_is_active.load(Ordering::SeqCst)
    }

    /// Cancel payment event stream
    fn cancel_payment_event_stream(&self) {
        self.wait_invoice_cancel_token.cancel()
    }

    #[instrument(skip_all)]
    async fn wait_payment_event(
        &self,
    ) -> Result<Pin<Box<dyn Stream<Item = Event> + Send>>, Self::Err> {
        tracing::info!(
            "CLN: Starting wait_any_incoming_payment with socket: {:?}",
            self.rpc_socket
        );

        let last_pay_index = self.get_last_pay_index().await?.inspect(|&idx| {
            tracing::info!("CLN: Found last payment index: {}", idx);
        });

        tracing::debug!("CLN: Connecting to CLN node...");
        let cln_client = match cln_rpc::ClnRpc::new(&self.rpc_socket).await {
            Ok(client) => {
                tracing::debug!("CLN: Successfully connected to CLN node");
                client
            }
            Err(err) => {
                tracing::error!("CLN: Failed to connect to CLN node: {}", err);
                return Err(Error::from(err).into());
            }
        };

        tracing::debug!("CLN: Creating stream processing pipeline");
        let kv_store = self.kv_store.clone();
        let stream = futures::stream::unfold(
            (
                cln_client,
                last_pay_index,
                self.wait_invoice_cancel_token.clone(),
                Arc::clone(&self.wait_invoice_is_active),
                kv_store,
            ),
            |(mut cln_client, mut last_pay_idx, cancel_token, is_active, kv_store)| async move {
                // Set the stream as active
                is_active.store(true, Ordering::SeqCst);
                tracing::debug!("CLN: Stream is now active, waiting for invoice events with lastpay_index: {:?}", last_pay_idx);

                // The index of an invoice is stored once the consumer asks for
                // the next event, so a crash before the mint handled it
                // replays the invoice instead of skipping it.
                let mut persisted_idx = None;
                loop {
                    if last_pay_idx != persisted_idx {
                        if let Some(pay_index) = last_pay_idx {
                            if let Err(e) = advance_last_pay_index(&kv_store, pay_index).await {
                                tracing::warn!("CLN: Failed to store last pay index {}: {}", pay_index, e);
                            }
                        }
                        persisted_idx = last_pay_idx;
                    }
                    tokio::select! {
                        _ = cancel_token.cancelled() => {
                            // Set the stream as inactive
                            is_active.store(false, Ordering::SeqCst);
                            tracing::info!("CLN: Invoice stream cancelled");
                            // End the stream
                            return None;
                        }
                        result = cln_client.call(cln_rpc::Request::WaitAnyInvoice(WaitanyinvoiceRequest {
                            timeout: None,
                            lastpay_index: last_pay_idx,
                        })) => {
                            tracing::debug!("CLN: Received response from WaitAnyInvoice call");
                            match result {
                                Ok(invoice) => {
                                    tracing::debug!("CLN: Successfully received invoice data");
                                        // Try to convert the invoice to WaitanyinvoiceResponse
                            let wait_any_response_result: Result<WaitanyinvoiceResponse, _> =
                                invoice.try_into();

                            let wait_any_response = match wait_any_response_result {
                                Ok(response) => {
                                    tracing::debug!("CLN: Parsed WaitAnyInvoice response successfully");
                                    response
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        "CLN: Failed to parse WaitAnyInvoice response: {:?}",
                                        e
                                    );
                                    // Continue to the next iteration without panicking
                                    continue;
                                }
                            };

                            // Check the status of the invoice
                            // We only want to yield invoices that have been paid
                            match wait_any_response.status {
                                WaitanyinvoiceStatus::PAID => {
                                    tracing::info!("CLN: Invoice with payment index {} is PAID",
                                                 wait_any_response.pay_index.unwrap_or_default());
                                }
                                WaitanyinvoiceStatus::EXPIRED => {
                                    tracing::debug!("CLN: Invoice with payment index {} is EXPIRED, skipping",
                                                  wait_any_response.pay_index.unwrap_or_default());
                                    continue;
                                }
                            }

                            last_pay_idx = wait_any_response.pay_index;
                            tracing::debug!("CLN: Updated last_pay_idx to {:?}", last_pay_idx);


                            let payment_hash = wait_any_response.payment_hash;
                            tracing::debug!("CLN: Payment hash: {}", payment_hash);

                            let amount_msats = match wait_any_response.amount_received_msat {
                                Some(amt) => {
                                    tracing::info!("CLN: Received payment of {} msats for {}",
                                                 amt.msat(), payment_hash);
                                    amt
                                }
                                None => {
                                    tracing::error!("CLN: No amount in paid invoice, this should not happen");
                                    continue;
                                }
                            };

                            let payment_hash =
                                sha256::Hash::from_bytes_ref(payment_hash.as_ref());

                            let request_lookup_id = match wait_any_response.bolt12 {
                                // If it is a bolt12 payment we need to get the offer_id as this is what we use as the request look up.
                                // Since this is not returned in the wait any response,
                                // we need to do a second query for it.
                                Some(bolt12) => {
                                    tracing::info!("CLN: Processing BOLT12 payment, bolt12 value: {}", bolt12);
                                    match fetch_invoice_by_payment_hash(
                                        &mut cln_client,
                                        payment_hash,
                                    )
                                    .await
                                    {
                                        Ok(Some(invoice)) => {
                                            if let Some(local_offer_id) = invoice.local_offer_id {
                                                tracing::info!("CLN: Received bolt12 payment of {} msats for offer {}",
                                                             amount_msats.msat(), local_offer_id);
                                                PaymentIdentifier::OfferId(local_offer_id.to_string())
                                            } else {
                                                tracing::warn!("CLN: BOLT12 invoice has no local_offer_id, skipping");
                                                continue;
                                            }
                                        }
                                        Ok(None) => {
                                            tracing::warn!("CLN: Failed to find invoice by payment hash, skipping");
                                            continue;
                                        }
                                        Err(e) => {
                                            tracing::warn!(
                                                "CLN: Error fetching invoice by payment hash: {e}"
                                            );
                                            continue;
                                        }
                                    }
                                }
                                None => {
                                 tracing::info!("CLN: Processing BOLT11 payment with hash {}", payment_hash);
                                 PaymentIdentifier::PaymentHash(*payment_hash.as_ref())
                                },
                            };

                            let response = WaitPaymentResponse {
                                payment_identifier: request_lookup_id,
                                payment_amount: Amount::new(amount_msats.msat(), CurrencyUnit::Msat),
                                payment_id: payment_hash.to_string(),
                            };
                            tracing::info!("CLN: Created WaitPaymentResponse with amount {} msats", amount_msats.msat());
                            let event = Event::PaymentReceived(response);

                            break Some((event, (cln_client, last_pay_idx, cancel_token, is_active, kv_store)));
                                }
                                Err(e) => {
                                    tracing::warn!("CLN: Error fetching invoice, closing payment event stream: {e}");
                                    // ClnRpc cannot reconnect a broken socket. Let the
                                    // supervisor create a fresh stream with backoff.
                                    is_active.store(false, Ordering::SeqCst);
                                    return None;
                                }
                            }
                        }
                    }
                }
            },
        )
        .boxed();

        tracing::info!("CLN: Successfully initialized invoice stream");
        Ok(stream)
    }

    #[instrument(skip_all)]
    async fn get_payment_quote(
        &self,
        unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<PaymentQuoteResponse, Self::Err> {
        match options {
            cdk_common::payment::OutgoingPaymentOptions::Custom(_) => {
                Err(cdk_common::payment::Error::UnsupportedPaymentOption)
            }
            OutgoingPaymentOptions::Bolt11(bolt11_options) => {
                // If we have specific amount options, use those
                let amount_msat: Amount = if let Some(melt_options) = bolt11_options.melt_options {
                    match melt_options {
                        MeltOptions::Amountless { amountless } => {
                            let amount_msat = amountless.amount_msat;

                            if let Some(invoice_amount) =
                                bolt11_options.bolt11.amount_milli_satoshis()
                            {
                                if invoice_amount != u64::from(amount_msat) {
                                    return Err(payment::Error::AmountMismatch);
                                }
                            }
                            amount_msat
                        }
                        MeltOptions::Mpp { mpp } => mpp.amount,
                    }
                } else {
                    // Fall back to invoice amount
                    bolt11_options
                        .bolt11
                        .amount_milli_satoshis()
                        .ok_or(Error::UnknownInvoiceAmount)?
                        .into()
                };
                // Convert to target unit
                let amount =
                    Amount::new(amount_msat.into(), CurrencyUnit::Msat).convert_to_ceil(unit)?;

                // Calculate fee
                let fee = self.fee_reserve.fee_for_amount(amount.value());

                Ok(PaymentQuoteResponse {
                    request_lookup_id: Some(PaymentIdentifier::PaymentHash(
                        *bolt11_options.bolt11.payment_hash().as_ref(),
                    )),
                    amount,
                    fee: Amount::new(fee, unit.clone()),
                    state: MeltQuoteState::Unpaid,
                    extra_json: None,
                    estimated_blocks: None,
                    fee_options: None,
                })
            }
            OutgoingPaymentOptions::Bolt12(bolt12_options) => {
                let quote_id = bolt12_options.quote_id.clone();
                Self::bolt12_quote_payment_hash_key(&quote_id)?;
                let offer = bolt12_options.offer;

                let amount_msat: u64 = if let Some(amount) = bolt12_options.melt_options {
                    amount.amount_msat().into()
                } else {
                    // Fall back to offer amount
                    let decode_response = self.decode_string(offer.to_string()).await?;

                    decode_response
                        .offer_amount_msat
                        .ok_or(Error::UnknownInvoiceAmount)?
                        .msat()
                };

                // Convert to target unit
                let amount = Amount::new(amount_msat, CurrencyUnit::Msat).convert_to_ceil(unit)?;

                // Calculate fee
                let fee = self.fee_reserve.fee_for_amount(amount.value());

                Ok(PaymentQuoteResponse {
                    request_lookup_id: Some(PaymentIdentifier::QuoteId(quote_id)),
                    amount,
                    fee: Amount::new(fee, unit.clone()),
                    state: MeltQuoteState::Unpaid,
                    extra_json: None,
                    estimated_blocks: None,
                    fee_options: None,
                })
            }
            OutgoingPaymentOptions::Onchain(_) => Err(payment::Error::UnsupportedPaymentOption),
        }
    }

    #[instrument(skip_all)]
    async fn make_payment(
        &self,
        unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<MakePaymentResponse, Self::Err> {
        let max_fee_msat: Option<u64>;
        let mut partial_amount: Option<u64> = None;
        let mut amount_msat: Option<u64> = None;
        let payment_lookup_id: PaymentIdentifier;
        let dispatch_hash: [u8; 32];
        let mut bolt12_binding = None;

        let mut cln_client = self.cln_client().await?;

        let invoice = match &options {
            OutgoingPaymentOptions::Bolt11(bolt11_options) => {
                dispatch_hash = *bolt11_options.bolt11.payment_hash().as_ref();
                let payment_identifier = PaymentIdentifier::PaymentHash(dispatch_hash);

                self.check_outgoing_unpaided(&payment_identifier).await?;
                payment_lookup_id = payment_identifier;

                if let Some(melt_options) = bolt11_options.melt_options {
                    match melt_options {
                        MeltOptions::Mpp { mpp } => partial_amount = Some(mpp.amount.into()),
                        MeltOptions::Amountless { amountless } => {
                            amount_msat = bolt11_xpay_amount_msat(
                                &bolt11_options.bolt11,
                                amountless.amount_msat.into(),
                            )?;
                        }
                    }
                }

                max_fee_msat = bolt11_options
                    .max_fee_amount
                    .as_ref()
                    .map(|a| a.to_msat())
                    .transpose()?;

                bolt11_options.bolt11.to_string()
            }
            OutgoingPaymentOptions::Bolt12(bolt12_options) => {
                let offer = &bolt12_options.offer;
                let quote_id = bolt12_options.quote_id.clone();
                let quote_payment_identifier = PaymentIdentifier::QuoteId(quote_id.clone());

                max_fee_msat = bolt12_options
                    .max_fee_amount
                    .as_ref()
                    .map(|a| a.to_msat())
                    .transpose()?;

                self.check_outgoing_unpaided(&quote_payment_identifier)
                    .await?;

                let amount_msat: u64 = if let Some(amount) = bolt12_options.melt_options {
                    amount.amount_msat().into()
                } else {
                    // Fall back to offer amount
                    let decode_response = self.decode_string(offer.to_string()).await?;

                    decode_response
                        .offer_amount_msat
                        .ok_or(Error::UnknownInvoiceAmount)?
                        .msat()
                };

                // Fetch invoice from offer

                let cln_response = cln_client
                    .call_typed(&FetchinvoiceRequest {
                        amount_msat: Some(CLN_Amount::from_msat(amount_msat)),
                        payer_metadata: None,
                        payer_note: None,
                        quantity: None,
                        recurrence_counter: None,
                        recurrence_label: None,
                        recurrence_start: None,
                        timeout: None,
                        offer: offer.to_string(),
                        bip353: None,
                    })
                    .await
                    .map_err(|err| {
                        tracing::error!("Could not fetch invoice for offer: {:?}", err);
                        Error::ClnRpc(err)
                    })?;

                if cln_response.invoice.is_empty() {
                    return Err(Error::UnknownInvoice.into());
                }

                let decode_response = self.decode_string(cln_response.invoice.clone()).await?;

                verify_bolt12_invoice_amount(
                    amount_msat,
                    decode_response.invoice_amount_msat.map(|a| a.msat()),
                    cln_response.changes.amount_msat.map(|a| a.msat()),
                )?;

                let payment_hash = Self::parse_payment_hash(
                    decode_response
                        .invoice_payment_hash
                        .ok_or(Error::UnknownInvoice)?,
                )?;

                let payment_identifier = PaymentIdentifier::Bolt12PaymentHash(payment_hash);

                self.check_outgoing_unpaided(&payment_identifier).await?;
                self.write_bolt12_quote_payment_hash(&quote_id, &payment_hash)
                    .await?;
                payment_lookup_id = quote_payment_identifier;
                dispatch_hash = payment_hash;
                bolt12_binding = Some((quote_id, payment_hash));

                cln_response.invoice
            }
            _ => {
                return Err(payment::Error::UnsupportedPaymentOption);
            }
        };
        if invoice.is_empty() {
            return Err(Error::UnknownInvoice.into());
        }

        tracing::debug!("Attempting payment with max fee: {:?}", max_fee_msat);

        // Recorded before dispatch and released only once xpay has answered,
        // so a later status check can tell whether any invocation for this
        // hash may still send parts (see `settled_failure_state`).
        self.open_xpay_dispatch(&dispatch_hash).await?;

        let cln_response = cln_client
            .call_typed(&XpayRequest {
                invstring: invoice,
                amount_msat: amount_msat.map(CLN_Amount::from_msat),
                dev_use_shadow: None,
                label: None,
                localinvreqid: None,
                maxdelay: None,
                maxfee: max_fee_msat.map(CLN_Amount::from_msat),
                layers: None,
                payer_note: None,
                retry_for: None,
                partial_msat: partial_amount.map(CLN_Amount::from_msat),
            })
            .await;

        // A result or a coded JSON-RPC error is xpay's own answer, so the
        // invocation has ended. An error without a code is a client-side
        // failure: xpay may still be running, so its dispatch stays open.
        if xpay_returned(&cln_response) {
            self.close_xpay_dispatch(&dispatch_hash).await;
        }

        let mut response = match cln_response {
            Ok(pay_response) => MakePaymentResponse {
                payment_lookup_id,
                payment_proof: Some(hex::encode(pay_response.payment_preimage.to_vec())),
                status: MeltQuoteState::Paid,
                total_spent: Amount::new(pay_response.amount_sent_msat.msat(), CurrencyUnit::Msat),
            },
            Err(err) => {
                tracing::warn!("xpay returned an error: {}", err);

                // Reconcile BOLT12 payments by hash so a failed observation does
                // not release the quote binding before the xpay error itself has
                // been classified.
                let reconciliation_payment_identifier = match &bolt12_binding {
                    Some((_, payment_hash)) => PaymentIdentifier::Bolt12PaymentHash(*payment_hash),
                    None => payment_lookup_id.clone(),
                };

                let (observed_state, response) = match self
                    .check_outgoing_payment(&reconciliation_payment_identifier)
                    .await
                {
                    Ok(observed_response)
                        if matches!(
                            observed_response.status,
                            MeltQuoteState::Paid | MeltQuoteState::Pending
                        ) =>
                    {
                        (
                            Some(observed_response.status),
                            MakePaymentResponse {
                                payment_lookup_id: payment_lookup_id.clone(),
                                ..observed_response
                            },
                        )
                    }
                    Ok(observed_response) => {
                        let observed_state = Some(observed_response.status);
                        (
                            observed_state,
                            outgoing_payment_response_with_status(
                                &payment_lookup_id,
                                xpay_error_state(&err, observed_state),
                            ),
                        )
                    }
                    Err(status_err) => {
                        tracing::warn!(
                            "Could not reconcile xpay error with listpays: {}",
                            status_err
                        );
                        (
                            None,
                            outgoing_payment_response_with_status(
                                &payment_lookup_id,
                                xpay_error_state(&err, None),
                            ),
                        )
                    }
                };

                if let Some((quote_id, payment_hash)) = &bolt12_binding {
                    match should_retain_bolt12_binding_after_xpay_error(&err, observed_state) {
                        true => {
                            tracing::warn!(
                                quote_id = %quote_id,
                                "CLN xpay failed without a definitive terminal payment state; \
                                 retaining the BOLT12 quote binding because the payment may have \
                                 been dispatched"
                            );
                        }
                        false => {
                            self.cleanup_bolt12_quote_payment_hash(quote_id, payment_hash)
                                .await;
                        }
                    }
                }

                response
            }
        };

        // Both xpay and reconciliation report principal plus fees in Msat.
        // Return the quote unit and round the combined total only once.
        response.total_spent = response.total_spent.convert_to_ceil(unit)?;

        Ok(response)
    }

    #[instrument(skip_all)]
    async fn create_incoming_payment_request(
        &self,
        options: IncomingPaymentOptions,
    ) -> Result<CreateIncomingPaymentResponse, Self::Err> {
        match options {
            cdk_common::payment::IncomingPaymentOptions::Custom(_) => {
                Err(cdk_common::payment::Error::UnsupportedPaymentOption)
            }
            IncomingPaymentOptions::Bolt11(Bolt11IncomingPaymentOptions {
                description,
                amount,
                unix_expiry,
            }) => {
                let time_now = unix_time();

                let mut cln_client = self.cln_client().await?;

                let label = Uuid::new_v4().to_string();

                let amount_converted = amount.convert_to(&CurrencyUnit::Msat)?;
                let amount_msat =
                    AmountOrAny::Amount(CLN_Amount::from_msat(amount_converted.value()));

                let expiry = unix_expiry
                    .map(|t| t.checked_sub(time_now).ok_or(payment::Error::InvalidExpiry))
                    .transpose()?;

                let request = InvoiceRequest {
                    amount_msat,
                    description: description.unwrap_or_default(),
                    label: label.clone(),
                    expiry,
                    fallbacks: None,
                    preimage: None,
                    cltv: None,
                    deschashonly: None,
                    exposeprivatechannels: None,
                };

                // cln-rpc types exposeprivatechannels as Option<Vec<ShortChannelId>>
                // which cannot represent boolean true. Use call_raw to bypass this
                // limitation when expose_private_channels is enabled.
                let invoice_response: InvoiceResponse = if self.expose_private_channels {
                    let mut params = serde_json::to_value(&request).map_err(Error::from)?;
                    params["exposeprivatechannels"] = serde_json::Value::Bool(true);
                    cln_client
                        .call_raw("invoice", &params)
                        .await
                        .map_err(Error::from)?
                } else {
                    cln_client.call_typed(&request).await.map_err(Error::from)?
                };

                let request = Bolt11Invoice::from_str(&invoice_response.bolt11)?;
                let expiry = request.expires_at().map(|t| t.as_secs());
                let payment_hash = request.payment_hash();

                Ok(CreateIncomingPaymentResponse {
                    request_lookup_id: PaymentIdentifier::PaymentHash(*payment_hash.as_ref()),
                    request: request.to_string(),
                    expiry,
                    extra_json: None,
                })
            }
            IncomingPaymentOptions::Bolt12(bolt12_options) => {
                let Bolt12IncomingPaymentOptions {
                    description,
                    amount,
                    unix_expiry,
                } = *bolt12_options;
                let mut cln_client = self.cln_client().await?;

                let label = Uuid::new_v4().to_string();

                // Match like this until we change to option
                let amount = match amount {
                    Some(amount) => {
                        let amount = amount.convert_to(&CurrencyUnit::Msat)?;

                        amount.value().to_string()
                    }
                    None => "any".to_string(),
                };

                // It seems that the only way to force cln to create a unique offer
                // is to encode some random data in the offer
                let issuer = Uuid::new_v4().to_string();

                let offer_response = cln_client
                    .call_typed(&OfferRequest {
                        amount,
                        absolute_expiry: unix_expiry,
                        description: Some(description.unwrap_or_default()),
                        issuer: Some(issuer.to_string()),
                        label: Some(label.to_string()),
                        single_use: None,
                        quantity_max: None,
                        recurrence: None,
                        recurrence_base: None,
                        recurrence_limit: None,
                        recurrence_paywindow: None,
                        optional_recurrence: None,
                        proportional_amount: None,
                        fronting_nodes: None,
                    })
                    .await
                    .map_err(Error::from)?;

                Ok(CreateIncomingPaymentResponse {
                    request_lookup_id: PaymentIdentifier::OfferId(
                        offer_response.offer_id.to_string(),
                    ),
                    request: offer_response.bolt12,
                    expiry: unix_expiry,
                    extra_json: None,
                })
            }
            IncomingPaymentOptions::Onchain(_) => Err(payment::Error::UnsupportedPaymentOption),
        }
    }

    #[instrument(skip(self))]
    async fn check_incoming_payment_status(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<Vec<WaitPaymentResponse>, Self::Err> {
        let mut cln_client = self.cln_client().await?;

        let listinvoices_response = match payment_identifier {
            PaymentIdentifier::Label(label) => {
                // Query by label
                cln_client
                    .call_typed(&ListinvoicesRequest {
                        payment_hash: None,
                        label: Some(label.to_string()),
                        invstring: None,
                        offer_id: None,
                        index: None,
                        limit: None,
                        start: None,
                    })
                    .await
                    .map_err(Error::from)?
            }
            PaymentIdentifier::OfferId(offer_id) => {
                // Query by offer_id
                cln_client
                    .call_typed(&ListinvoicesRequest {
                        payment_hash: None,
                        label: None,
                        invstring: None,
                        offer_id: Some(offer_id.to_string()),
                        index: None,
                        limit: None,
                        start: None,
                    })
                    .await
                    .map_err(Error::from)?
            }
            PaymentIdentifier::PaymentHash(payment_hash) => {
                // Query by payment_hash
                cln_client
                    .call_typed(&ListinvoicesRequest {
                        payment_hash: Some(hex::encode(payment_hash)),
                        label: None,
                        invstring: None,
                        offer_id: None,
                        index: None,
                        limit: None,
                        start: None,
                    })
                    .await
                    .map_err(Error::from)?
            }
            _ => {
                tracing::error!("Unsupported payment id for CLN");
                return Err(payment::Error::UnknownPaymentState);
            }
        };

        Ok(listinvoices_response
            .invoices
            .iter()
            .filter(|p| p.status == ListinvoicesInvoicesStatus::PAID)
            .filter(|p| p.amount_msat.is_some()) // Filter out invoices without an amount
            .map(|p| WaitPaymentResponse {
                payment_identifier: payment_identifier.clone(),
                payment_amount: Amount::new(
                    p.amount_msat
                        // Safe to expect since we filtered for Some
                        .expect("We have filter out those without amounts")
                        .msat(),
                    CurrencyUnit::Msat,
                ),
                payment_id: p.payment_hash.to_string(),
            })
            .collect())
    }

    #[instrument(skip(self))]
    /// Check the status of an outgoing payment.
    ///
    /// An `xpay` command may survive a client disconnect and keep retrying,
    /// so a not-paid observation is by itself not an authoritative terminal
    /// outcome. It is reported as `Failed` only when every `xpay` invocation
    /// this backend dispatched for the payment hash has returned and no part
    /// is pending or complete, since a returned invocation sends no further
    /// part; otherwise it is reported as `Unknown` to keep the mint
    /// fail-closed (see [`MintPayment::check_outgoing_payment`]). A failed
    /// payment's BOLT12 quote binding is retained here — releasing it would
    /// turn a later poll's missing-binding answer into an authoritative
    /// `Unpaid`. A BOLT12 quote with no recorded payment-hash binding reports
    /// `Unpaid`: the binding is written before any payment is dispatched, so
    /// its absence proves the payment was never attempted.
    async fn check_outgoing_payment(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<MakePaymentResponse, Self::Err> {
        let (payment_hash, missing_payment_state) = match payment_identifier {
            PaymentIdentifier::PaymentHash(hash) | PaymentIdentifier::Bolt12PaymentHash(hash) => {
                (*hash, MeltQuoteState::Unknown)
            }
            PaymentIdentifier::QuoteId(quote_id) => match self
                .read_bolt12_quote_payment_hash(quote_id)
                .await
                .map_err(payment::Error::from)?
            {
                Bolt12QuotePaymentHashLookup::Found(payment_hash) => {
                    (payment_hash, MeltQuoteState::Unknown)
                }
                Bolt12QuotePaymentHashLookup::Missing => {
                    return Ok(outgoing_payment_response_with_status(
                        payment_identifier,
                        MeltQuoteState::Unpaid,
                    ));
                }
                Bolt12QuotePaymentHashLookup::Malformed => {
                    return Ok(outgoing_payment_response_with_status(
                        payment_identifier,
                        MeltQuoteState::Unknown,
                    ));
                }
            },
            _ => {
                tracing::error!("Unsupported identifier to check outgoing payment for cln.");
                return Err(payment::Error::UnknownPaymentState);
            }
        };

        let mut cln_client = self.cln_client().await?;

        let listpays_response = cln_client
            .call_typed(&ListpaysRequest {
                payment_hash: Some(*Sha256::from_bytes_ref(&payment_hash)),
                bolt11: None,
                status: None,
                start: None,
                index: None,
                limit: None,
            })
            .await
            .map_err(Error::from)?;

        match select_cln_payment(&listpays_response.pays) {
            Some(pays_response) => {
                // A negative CLN status is not by itself an authoritative
                // terminal outcome for the mint: an xpay invocation may still
                // be between attempts. It becomes one only once no invocation
                // can send another part (see `settled_failure_state`);
                // otherwise report Unknown so recovery cannot refund proofs
                // while the payment may still settle. The BOLT12 quote
                // binding is retained either way: only the synchronous
                // make_payment error path may release a binding.
                let status = match cln_pays_status_to_mint_state(pays_response.status) {
                    MeltQuoteState::Unpaid | MeltQuoteState::Failed => {
                        self.settled_failure_state(&mut cln_client, &payment_hash)
                            .await?
                    }
                    status => status,
                };

                Ok(MakePaymentResponse {
                    payment_lookup_id: payment_identifier.clone(),
                    payment_proof: pays_response.preimage.map(|p| hex::encode(p.to_vec())),
                    status,
                    total_spent: pays_response
                        .amount_sent_msat
                        .map_or(Amount::new(0, CurrencyUnit::Msat), |a| {
                            Amount::new(a.msat(), CurrencyUnit::Msat)
                        }),
                })
            }
            None => {
                // No payment record: xpay may have returned before sending
                // any part, or may not have sent one yet.
                let status = match missing_payment_state {
                    MeltQuoteState::Unknown => {
                        self.settled_failure_state(&mut cln_client, &payment_hash)
                            .await?
                    }
                    status => status,
                };
                Ok(MakePaymentResponse {
                    payment_lookup_id: payment_identifier.clone(),
                    payment_proof: None,
                    status,
                    total_spent: Amount::new(0, CurrencyUnit::Msat),
                })
            }
        }
    }
}

impl Cln {
    async fn cln_client(&self) -> Result<ClnRpc, Error> {
        Ok(cln_rpc::ClnRpc::new(&self.rpc_socket).await?)
    }

    /// Status of a payment to `payment_hash` that CLN does not report as paid
    /// or pending: `Failed` when no part of it can still settle, otherwise
    /// `Unknown`.
    ///
    /// Once an `xpay` invocation has given up it sends no further part, so
    /// when every invocation this backend dispatched for the hash has
    /// returned, the parts already sent are all that could settle, and
    /// `listsendpays` shows whether any of them is still pending. A hash with
    /// no dispatch record, such as one dispatched by an earlier version or
    /// from outside the mint, stays `Unknown`.
    async fn settled_failure_state(
        &self,
        cln_client: &mut ClnRpc,
        payment_hash: &[u8; 32],
    ) -> Result<MeltQuoteState, Error> {
        if self.open_xpay_dispatches(payment_hash).await? != Some(0) {
            return Ok(MeltQuoteState::Unknown);
        }

        let parts = cln_client
            .call_typed(&ListsendpaysRequest {
                bolt11: None,
                index: None,
                limit: None,
                payment_hash: Some(*Sha256::from_bytes_ref(payment_hash)),
                start: None,
                status: None,
            })
            .await?;

        if parts
            .payments
            .iter()
            .all(|part| part.status == ListsendpaysPaymentsStatus::FAILED)
        {
            Ok(MeltQuoteState::Failed)
        } else {
            Ok(MeltQuoteState::Unknown)
        }
    }

    /// The number of `xpay` invocations dispatched for `payment_hash` that
    /// have not returned, or `None` if none was ever recorded.
    async fn open_xpay_dispatches(&self, payment_hash: &[u8; 32]) -> Result<Option<u64>, Error> {
        let stored = self
            .kv_store
            .kv_read(
                CLN_KV_PRIMARY_NAMESPACE,
                CLN_KV_XPAY_DISPATCH_SECONDARY_NAMESPACE,
                &hex::encode(payment_hash),
            )
            .await
            .map_err(|e| Error::Database(e.to_string()))?;

        stored.as_deref().map(parse_xpay_dispatches).transpose()
    }

    /// Records an `xpay` invocation for `payment_hash` before it is sent.
    async fn open_xpay_dispatch(&self, payment_hash: &[u8; 32]) -> Result<(), Error> {
        self.update_xpay_dispatches(payment_hash, |open| open.checked_add(1))
            .await
    }

    /// Records that an `xpay` invocation for `payment_hash` returned. A
    /// failure leaves the dispatch open, which only keeps the payment
    /// `Unknown`.
    async fn close_xpay_dispatch(&self, payment_hash: &[u8; 32]) {
        if let Err(err) = self
            .update_xpay_dispatches(payment_hash, |open| open.checked_sub(1))
            .await
        {
            tracing::warn!(
                payment_hash = %hex::encode(payment_hash),
                "Could not record that xpay returned; the payment stays unknown until it is paid: {err}"
            );
        }
    }

    /// Applies `update` to the open-dispatch count with a compare-and-set, so
    /// concurrent dispatches for the same hash are all counted.
    async fn update_xpay_dispatches<F>(
        &self,
        payment_hash: &[u8; 32],
        update: F,
    ) -> Result<(), Error>
    where
        F: Fn(u64) -> Option<u64>,
    {
        let key = hex::encode(payment_hash);

        for _ in 0..XPAY_DISPATCH_UPDATE_ATTEMPTS {
            let mut tx = self
                .kv_store
                .begin_transaction()
                .await
                .map_err(|e| Error::Database(e.to_string()))?;

            let stored = tx
                .kv_read(
                    CLN_KV_PRIMARY_NAMESPACE,
                    CLN_KV_XPAY_DISPATCH_SECONDARY_NAMESPACE,
                    &key,
                )
                .await
                .map_err(|e| Error::Database(e.to_string()))?;
            let open = stored
                .as_deref()
                .map(parse_xpay_dispatches)
                .transpose()?
                .unwrap_or(0);
            let next = update(open)
                .ok_or_else(|| {
                    Error::Database(format!("xpay dispatch count {open} cannot be updated"))
                })?
                .to_string();

            let written = match &stored {
                None => {
                    tx.kv_write_if_absent(
                        CLN_KV_PRIMARY_NAMESPACE,
                        CLN_KV_XPAY_DISPATCH_SECONDARY_NAMESPACE,
                        &key,
                        next.as_bytes(),
                    )
                    .await
                }
                Some(stored) => {
                    tx.kv_write_if_equals(
                        CLN_KV_PRIMARY_NAMESPACE,
                        CLN_KV_XPAY_DISPATCH_SECONDARY_NAMESPACE,
                        &key,
                        stored,
                        next.as_bytes(),
                    )
                    .await
                }
            }
            .map_err(|e| Error::Database(e.to_string()))?;

            if written {
                tx.commit()
                    .await
                    .map_err(|e| Error::Database(e.to_string()))?;
                return Ok(());
            }
            tx.rollback()
                .await
                .map_err(|e| Error::Database(e.to_string()))?;
        }

        Err(Error::Database(
            "xpay dispatch count kept changing during update".to_string(),
        ))
    }

    fn bolt12_quote_payment_hash_key(quote_id: &QuoteId) -> Result<String, Error> {
        match quote_id {
            QuoteId::UUID(uuid) => Ok(uuid.to_string()),
            QuoteId::BASE64(_) => Err(Error::InvalidQuoteId),
        }
    }

    fn parse_payment_hash(payment_hash: String) -> Result<[u8; 32], Error> {
        hex::decode(payment_hash)
            .map_err(|e| Error::Bolt12(e.to_string()))?
            .try_into()
            .map_err(|_| Error::InvalidHash)
    }

    /// Binds the BOLT12 quote id to the fetched invoice's payment hash.
    ///
    /// The binding is write-once: the first dispatch for a quote claims it
    /// atomically, so a duplicate or concurrent dispatch is rejected before
    /// any funds move. Repeating the same payment hash is an idempotent
    /// no-op for recovery.
    async fn write_bolt12_quote_payment_hash(
        &self,
        quote_id: &QuoteId,
        payment_hash: &[u8; 32],
    ) -> Result<(), Error> {
        let key = Self::bolt12_quote_payment_hash_key(quote_id)?;
        let value = hex::encode(payment_hash);
        let mut tx = self
            .kv_store
            .begin_transaction()
            .await
            .map_err(|e| Error::Database(e.to_string()))?;

        let written = tx
            .kv_write_if_absent(
                CLN_KV_PRIMARY_NAMESPACE,
                CLN_KV_BOLT12_OUTGOING_SECONDARY_NAMESPACE,
                &key,
                value.as_bytes(),
            )
            .await
            .map_err(|e| Error::Database(e.to_string()))?;

        if written {
            tx.commit()
                .await
                .map_err(|e| Error::Database(e.to_string()))?;
            return Ok(());
        }

        let existing = tx
            .kv_read(
                CLN_KV_PRIMARY_NAMESPACE,
                CLN_KV_BOLT12_OUTGOING_SECONDARY_NAMESPACE,
                &key,
            )
            .await
            .map_err(|e| Error::Database(e.to_string()))?;
        tx.rollback()
            .await
            .map_err(|e| Error::Database(e.to_string()))?;

        match existing {
            Some(existing) if existing.as_slice() == value.as_bytes() => Ok(()),
            _ => Err(Error::Bolt12QuoteBindingConflict {
                quote_id: quote_id.to_string(),
            }),
        }
    }

    /// Best-effort release of a binding whose exact payment attempt is known
    /// to have failed terminally.
    async fn cleanup_bolt12_quote_payment_hash(&self, quote_id: &QuoteId, payment_hash: &[u8; 32]) {
        match self
            .delete_bolt12_quote_payment_hash_if_equals(quote_id, payment_hash)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                tracing::debug!(
                    quote_id = %quote_id,
                    "BOLT12 quote binding changed before failed-payment cleanup"
                );
            }
            Err(err) => {
                tracing::warn!(
                    quote_id = %quote_id,
                    "Could not release failed BOLT12 quote binding: {err}"
                );
            }
        }
    }

    /// Atomically removes the binding only if it still names `payment_hash`.
    async fn delete_bolt12_quote_payment_hash_if_equals(
        &self,
        quote_id: &QuoteId,
        payment_hash: &[u8; 32],
    ) -> Result<bool, Error> {
        let key = Self::bolt12_quote_payment_hash_key(quote_id)?;
        let expected = hex::encode(payment_hash);
        let mut tx = self
            .kv_store
            .begin_transaction()
            .await
            .map_err(|e| Error::Database(e.to_string()))?;

        let claimed = tx
            .kv_write_if_equals(
                CLN_KV_PRIMARY_NAMESPACE,
                CLN_KV_BOLT12_OUTGOING_SECONDARY_NAMESPACE,
                &key,
                expected.as_bytes(),
                CLN_KV_BOLT12_CLEANUP_MARKER,
            )
            .await
            .map_err(|e| Error::Database(e.to_string()))?;

        if !claimed {
            tx.rollback()
                .await
                .map_err(|e| Error::Database(e.to_string()))?;
            return Ok(false);
        }

        tx.kv_remove(
            CLN_KV_PRIMARY_NAMESPACE,
            CLN_KV_BOLT12_OUTGOING_SECONDARY_NAMESPACE,
            &key,
        )
        .await
        .map_err(|e| Error::Database(e.to_string()))?;
        tx.commit()
            .await
            .map_err(|e| Error::Database(e.to_string()))?;

        Ok(true)
    }

    async fn read_bolt12_quote_payment_hash(
        &self,
        quote_id: &QuoteId,
    ) -> Result<Bolt12QuotePaymentHashLookup, Error> {
        let key = Self::bolt12_quote_payment_hash_key(quote_id)?;
        let Some(stored_hash) = self
            .kv_store
            .kv_read(
                CLN_KV_PRIMARY_NAMESPACE,
                CLN_KV_BOLT12_OUTGOING_SECONDARY_NAMESPACE,
                &key,
            )
            .await
            .map_err(|e| Error::Database(e.to_string()))?
        else {
            return Ok(Bolt12QuotePaymentHashLookup::Missing);
        };

        let payment_hash = match String::from_utf8(stored_hash) {
            Ok(payment_hash) => payment_hash,
            Err(err) => {
                tracing::warn!(
                    "CLN: invalid UTF-8 in BOLT12 payment hash mapping for quote {quote_id}: {err}"
                );
                return Ok(Bolt12QuotePaymentHashLookup::Malformed);
            }
        };

        match Self::parse_payment_hash(payment_hash) {
            Ok(payment_hash) => Ok(Bolt12QuotePaymentHashLookup::Found(payment_hash)),
            Err(err) => {
                tracing::warn!(
                    "CLN: invalid BOLT12 payment hash mapping for quote {quote_id}: {err}"
                );
                Ok(Bolt12QuotePaymentHashLookup::Malformed)
            }
        }
    }

    #[cfg(test)]
    async fn outgoing_payment_hash(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<Option<[u8; 32]>, payment::Error> {
        match payment_identifier {
            PaymentIdentifier::PaymentHash(hash) | PaymentIdentifier::Bolt12PaymentHash(hash) => {
                Ok(Some(*hash))
            }
            PaymentIdentifier::QuoteId(quote_id) => {
                match self
                    .read_bolt12_quote_payment_hash(quote_id)
                    .await
                    .map_err(payment::Error::from)?
                {
                    Bolt12QuotePaymentHashLookup::Found(payment_hash) => Ok(Some(payment_hash)),
                    Bolt12QuotePaymentHashLookup::Missing
                    | Bolt12QuotePaymentHashLookup::Malformed => Ok(None),
                }
            }
            _ => {
                tracing::error!("Unsupported identifier to check outgoing payment for cln.");
                Err(payment::Error::UnknownPaymentState)
            }
        }
    }

    /// Get last pay index for cln
    async fn get_last_pay_index(&self) -> Result<Option<u64>, Error> {
        // First try to read from KV store
        if let Some(stored_index) = self
            .kv_store
            .kv_read(
                CLN_KV_PRIMARY_NAMESPACE,
                CLN_KV_SECONDARY_NAMESPACE,
                LAST_PAY_INDEX_KV_KEY,
            )
            .await
            .map_err(|e| Error::Database(e.to_string()))?
        {
            if let Ok(index_str) = std::str::from_utf8(&stored_index) {
                if let Ok(index) = index_str.parse::<u64>() {
                    tracing::debug!("CLN: Retrieved last pay index {} from KV store", index);
                    return Ok(Some(index));
                }
            }
        }

        // Fall back to querying CLN directly
        tracing::debug!("CLN: No stored last pay index found in KV store, querying CLN directly");
        let mut cln_client = self.cln_client().await?;
        let listinvoices_response = cln_client
            .call_typed(&ListinvoicesRequest {
                index: None,
                invstring: None,
                label: None,
                limit: None,
                offer_id: None,
                payment_hash: None,
                start: None,
            })
            .await
            .map_err(Error::from)?;

        match listinvoices_response.invoices.last() {
            Some(last_invoice) => Ok(last_invoice.pay_index),
            None => Ok(None),
        }
    }

    /// Decode string
    #[instrument(skip(self))]
    async fn decode_string(&self, string: String) -> Result<DecodeResponse, Error> {
        let mut cln_client = self.cln_client().await?;

        cln_client
            .call_typed(&DecodeRequest { string })
            .await
            .map_err(|err| {
                tracing::error!("Could not fetch invoice for offer: {:?}", err);
                Error::ClnRpc(err)
            })
    }

    /// Checks that outgoing payment is not already paid
    #[instrument(skip(self))]
    async fn check_outgoing_unpaided(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<(), payment::Error> {
        let pay_state = self.check_outgoing_payment(payment_identifier).await?;

        match pay_state.status {
            MeltQuoteState::Unpaid | MeltQuoteState::Unknown | MeltQuoteState::Failed => Ok(()),
            MeltQuoteState::Paid => {
                tracing::debug!("Melt attempted on invoice already paid");
                Err(payment::Error::InvoiceAlreadyPaid)
            }
            MeltQuoteState::Pending => {
                tracing::debug!("Melt attempted on invoice already pending");
                Err(payment::Error::InvoicePaymentPending)
            }
        }
    }
}

fn verify_bolt12_invoice_amount(
    requested_msat: u64,
    invoice_msat: Option<u64>,
    changed_msat: Option<u64>,
) -> Result<(), Error> {
    let invoice_msat = invoice_msat.ok_or(Error::UnknownInvoiceAmount)?;

    for invoice_msat in [Some(invoice_msat), changed_msat].into_iter().flatten() {
        if invoice_msat != requested_msat {
            tracing::error!(
                "Rejecting BOLT12 invoice for {} msat, requested {} msat",
                invoice_msat,
                requested_msat
            );
            return Err(Error::Bolt12InvoiceAmountMismatch {
                requested_msat,
                invoice_msat,
            });
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bolt12QuotePaymentHashLookup {
    Found([u8; 32]),
    Missing,
    Malformed,
}

/// Whether an `xpay` error and the reconciled CLN payment state require the
/// BOLT12 quote binding to be retained.
fn should_retain_bolt12_binding_after_xpay_error(
    xpay_error: &cln_rpc::RpcError,
    observed_state: Option<MeltQuoteState>,
) -> bool {
    xpay_error_state(xpay_error, observed_state) != MeltQuoteState::Failed
}

fn cln_pays_status_to_mint_state(status: ListpaysPaysStatus) -> MeltQuoteState {
    match status {
        ListpaysPaysStatus::PENDING => MeltQuoteState::Pending,
        ListpaysPaysStatus::COMPLETE => MeltQuoteState::Paid,
        ListpaysPaysStatus::FAILED => MeltQuoteState::Failed,
    }
}

fn select_cln_payment(payments: &[ListpaysPays]) -> Option<&ListpaysPays> {
    payments.iter().min_by_key(|payment| match payment.status {
        ListpaysPaysStatus::COMPLETE => 0_u8,
        ListpaysPaysStatus::PENDING => 1,
        ListpaysPaysStatus::FAILED => 2,
    })
}

async fn fetch_invoice_by_payment_hash(
    cln_client: &mut cln_rpc::ClnRpc,
    payment_hash: &sha256::Hash,
) -> Result<Option<ListinvoicesInvoices>, Error> {
    tracing::debug!("Fetching invoice by payment hash: {}", payment_hash);

    let payment_hash_str = payment_hash.to_string();
    tracing::debug!("Payment hash string: {}", payment_hash_str);

    let request = ListinvoicesRequest {
        payment_hash: Some(payment_hash_str),
        index: None,
        invstring: None,
        label: None,
        limit: None,
        offer_id: None,
        start: None,
    };
    tracing::debug!("Created ListinvoicesRequest");

    match cln_client.call_typed(&request).await {
        Ok(invoice_response) => {
            let invoice_count = invoice_response.invoices.len();
            tracing::debug!(
                "Received {} invoices for payment hash {}",
                invoice_count,
                payment_hash
            );

            if invoice_count > 0 {
                let first_invoice = invoice_response.invoices.first().cloned();
                if let Some(invoice) = &first_invoice {
                    tracing::debug!("Found invoice with payment hash {}", payment_hash);
                    tracing::debug!(
                        "Invoice details - local_offer_id: {:?}, status: {:?}",
                        invoice.local_offer_id,
                        invoice.status
                    );
                } else {
                    tracing::warn!("No invoice found with payment hash {}", payment_hash);
                }
                Ok(first_invoice)
            } else {
                tracing::warn!("No invoices returned for payment hash {}", payment_hash);
                Ok(None)
            }
        }
        Err(e) => {
            tracing::error!(
                "Error fetching invoice by payment hash {}: {}",
                payment_hash,
                e
            );
            Err(Error::from(e))
        }
    }
}

fn outgoing_payment_response_with_status(
    payment_identifier: &PaymentIdentifier,
    status: MeltQuoteState,
) -> MakePaymentResponse {
    MakePaymentResponse {
        payment_lookup_id: payment_identifier.clone(),
        payment_proof: None,
        status,
        total_spent: Amount::new(0, CurrencyUnit::Msat),
    }
}

/// Select the `amount_msat` sent to xpay for an amountless melt.
///
/// xpay only takes an amount for an invoice that omits it, and rejects one for
/// an invoice that carries an amount ("amount_msat unnecessary") before
/// dispatching anything. A matching amount is therefore left out, as the
/// invoice already states it.
fn bolt11_xpay_amount_msat(
    bolt11: &Bolt11Invoice,
    requested_amount_msat: u64,
) -> Result<Option<u64>, payment::Error> {
    match bolt11.amount_milli_satoshis() {
        Some(invoice_amount) if invoice_amount != requested_amount_msat => {
            Err(payment::Error::AmountMismatch)
        }
        Some(_) => Ok(None),
        None => Ok(Some(requested_amount_msat)),
    }
}

fn xpay_error_state(
    error: &cln_rpc::RpcError,
    observed_state: Option<MeltQuoteState>,
) -> MeltQuoteState {
    // listpays aggregates attempts by payment hash, so a negative or missing
    // record cannot by itself prove what happened to this xpay invocation.
    // Positive evidence (Paid/Pending) overrides the RPC result, and so does
    // an observed Failed, which `check_outgoing_payment` reports only once no
    // invocation for the hash can still send a part. Explicit terminal xpay
    // errors prove that this invocation cannot settle even when no send
    // attempt was created and listpays has no row.
    match observed_state {
        Some(MeltQuoteState::Paid) => MeltQuoteState::Paid,
        Some(MeltQuoteState::Pending) => MeltQuoteState::Pending,
        // An error without a code may come from the client while xpay is
        // still running, and then cannot be settled by an observation.
        Some(MeltQuoteState::Failed) if error.code.is_some() => MeltQuoteState::Failed,
        _ if xpay_error_is_explicit_terminal_failure(error) => MeltQuoteState::Failed,
        _ => MeltQuoteState::Unknown,
    }
}

/// Whether `response` is xpay's own answer: a result, or a JSON-RPC error
/// from lightningd, which always carries a code.
fn xpay_returned<T>(response: &Result<T, cln_rpc::RpcError>) -> bool {
    match response {
        Ok(_) => true,
        Err(error) => error.code.is_some(),
    }
}

fn parse_xpay_dispatches(stored: &[u8]) -> Result<u64, Error> {
    std::str::from_utf8(stored)
        .ok()
        .and_then(|count| count.parse().ok())
        .ok_or_else(|| Error::Database("malformed xpay dispatch count".to_string()))
}

fn xpay_error_is_explicit_terminal_failure(error: &cln_rpc::RpcError) -> bool {
    matches!(
        error.code,
        Some(
            XPAY_DESTINATION_PERMANENT_FAILURE_ERROR_CODE
                | XPAY_ROUTE_NOT_FOUND_ERROR_CODE
                | XPAY_ROUTE_TOO_EXPENSIVE_ERROR_CODE
                | XPAY_INVOICE_EXPIRED_ERROR_CODE
        )
    )
}

/// Attempts before giving up on storing the pay index under contention.
const LAST_PAY_INDEX_WRITE_ATTEMPTS: usize = 8;

/// Moves the stored `last_pay_index` forward to `pay_index`.
///
/// Every mint replica follows the same CLN node and stores the index it
/// reached. A replica that lags behind must not move the shared index back,
/// so the write only happens while the stored value is lower, checked and
/// written atomically. Returns `true` when this call stored `pay_index`.
async fn advance_last_pay_index(kv_store: &DynKVStore, pay_index: u64) -> Result<bool, Error> {
    let replacement = pay_index.to_string();
    for _ in 0..LAST_PAY_INDEX_WRITE_ATTEMPTS {
        let mut tx = kv_store
            .begin_transaction()
            .await
            .map_err(|e| Error::Database(e.to_string()))?;
        let current = tx
            .kv_read(
                CLN_KV_PRIMARY_NAMESPACE,
                CLN_KV_SECONDARY_NAMESPACE,
                LAST_PAY_INDEX_KV_KEY,
            )
            .await
            .map_err(|e| Error::Database(e.to_string()))?;
        let stored = current
            .as_deref()
            .and_then(|value| std::str::from_utf8(value).ok())
            .and_then(|value| value.parse::<u64>().ok());

        let written = match (current, stored) {
            (_, Some(stored)) if stored >= pay_index => {
                tx.rollback()
                    .await
                    .map_err(|e| Error::Database(e.to_string()))?;
                return Ok(false);
            }
            (None, _) => tx
                .kv_write_if_absent(
                    CLN_KV_PRIMARY_NAMESPACE,
                    CLN_KV_SECONDARY_NAMESPACE,
                    LAST_PAY_INDEX_KV_KEY,
                    replacement.as_bytes(),
                )
                .await
                .map_err(|e| Error::Database(e.to_string()))?,
            // A lower or unreadable value is replaced only if no other
            // replica changed it since it was read.
            (Some(expected), _) => tx
                .kv_write_if_equals(
                    CLN_KV_PRIMARY_NAMESPACE,
                    CLN_KV_SECONDARY_NAMESPACE,
                    LAST_PAY_INDEX_KV_KEY,
                    &expected,
                    replacement.as_bytes(),
                )
                .await
                .map_err(|e| Error::Database(e.to_string()))?,
        };

        if written {
            tx.commit()
                .await
                .map_err(|e| Error::Database(e.to_string()))?;
            tracing::debug!("CLN: Stored last pay index {} in KV store", pay_index);
            return Ok(true);
        }
        tx.rollback()
            .await
            .map_err(|e| Error::Database(e.to_string()))?;
    }

    Err(Error::Database(format!(
        "last pay index {pay_index} kept changing under concurrent writers"
    )))
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap};
    use std::str::FromStr;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use cdk_common::database::{
        DbTransactionFinalizer, Error as DatabaseError, KVStore, KVStoreDatabase,
        KVStoreTransaction,
    };
    use cdk_common::payment::Bolt11OutgoingPaymentOptions;
    use futures::SinkExt;
    use tokio::net::{UnixListener, UnixStream};
    use tokio_util::codec::Framed;

    use super::*;

    const XPAY_ALREADY_PAID_ERROR_CODE: i32 = 219;

    type MemoryKvKey = (String, String, String);

    #[derive(Debug, Default)]
    struct MemoryKvStore {
        entries: Arc<Mutex<HashMap<MemoryKvKey, Vec<u8>>>>,
    }

    #[derive(Debug)]
    struct MemoryKvTransaction {
        entries: Arc<Mutex<HashMap<MemoryKvKey, Vec<u8>>>>,
        writes: HashMap<MemoryKvKey, Option<Vec<u8>>>,
    }

    fn memory_kv_lock_error() -> DatabaseError {
        DatabaseError::Database(Box::new(std::io::Error::other(
            "memory kv store lock poisoned",
        )))
    }

    fn test_rpc_error(code: Option<i32>) -> cln_rpc::RpcError {
        cln_rpc::RpcError {
            code,
            message: "xpay failed".to_string(),
            data: None,
        }
    }

    fn memory_kv_key(primary_namespace: &str, secondary_namespace: &str, key: &str) -> MemoryKvKey {
        (
            primary_namespace.to_string(),
            secondary_namespace.to_string(),
            key.to_string(),
        )
    }

    fn test_listpays_payment(id: u8, status: ListpaysPaysStatus) -> ListpaysPays {
        ListpaysPays {
            amount_msat: None,
            amount_sent_msat: None,
            bolt11: None,
            bolt12: None,
            completed_at: None,
            created_index: None,
            description: None,
            destination: None,
            erroronion: None,
            label: None,
            number_of_parts: None,
            preimage: None,
            updated_index: None,
            status,
            created_at: 0,
            payment_hash: *Sha256::from_bytes_ref(&[id; 32]),
        }
    }

    #[async_trait::async_trait]
    impl KVStoreDatabase for MemoryKvStore {
        type Err = DatabaseError;

        async fn kv_read(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
        ) -> Result<Option<Vec<u8>>, Self::Err> {
            let entries = self.entries.lock().map_err(|_| memory_kv_lock_error())?;

            Ok(entries
                .get(&memory_kv_key(primary_namespace, secondary_namespace, key))
                .cloned())
        }

        async fn kv_list(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
        ) -> Result<Vec<String>, Self::Err> {
            let entries = self.entries.lock().map_err(|_| memory_kv_lock_error())?;

            Ok(entries
                .keys()
                .filter(|(primary, secondary, _)| {
                    primary == primary_namespace && secondary == secondary_namespace
                })
                .map(|(_, _, key)| key.clone())
                .collect())
        }
    }

    #[async_trait::async_trait]
    impl KVStore for MemoryKvStore {
        async fn begin_transaction(
            &self,
        ) -> Result<Box<dyn KVStoreTransaction<Self::Err> + Send + Sync>, DatabaseError> {
            Ok(Box::new(MemoryKvTransaction {
                entries: Arc::clone(&self.entries),
                writes: HashMap::new(),
            }))
        }
    }

    #[async_trait::async_trait]
    impl KVStoreTransaction<DatabaseError> for MemoryKvTransaction {
        async fn kv_read(
            &mut self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
        ) -> Result<Option<Vec<u8>>, DatabaseError> {
            let key = memory_kv_key(primary_namespace, secondary_namespace, key);

            if let Some(value) = self.writes.get(&key) {
                return Ok(value.clone());
            }

            let entries = self.entries.lock().map_err(|_| memory_kv_lock_error())?;

            Ok(entries.get(&key).cloned())
        }

        async fn kv_write(
            &mut self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
            value: &[u8],
        ) -> Result<(), DatabaseError> {
            self.writes.insert(
                memory_kv_key(primary_namespace, secondary_namespace, key),
                Some(value.to_vec()),
            );

            Ok(())
        }

        async fn kv_remove(
            &mut self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
        ) -> Result<(), DatabaseError> {
            self.writes.insert(
                memory_kv_key(primary_namespace, secondary_namespace, key),
                None,
            );

            Ok(())
        }

        async fn kv_write_if_absent(
            &mut self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
            value: &[u8],
        ) -> Result<bool, DatabaseError> {
            let key = memory_kv_key(primary_namespace, secondary_namespace, key);

            let exists = match self.writes.get(&key) {
                Some(pending) => pending.is_some(),
                None => {
                    let entries = self.entries.lock().map_err(|_| memory_kv_lock_error())?;
                    entries.contains_key(&key)
                }
            };

            if exists {
                return Ok(false);
            }

            self.writes.insert(key, Some(value.to_vec()));

            Ok(true)
        }

        async fn kv_write_if_equals(
            &mut self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
            expected: &[u8],
            replacement: &[u8],
        ) -> Result<bool, DatabaseError> {
            let key = memory_kv_key(primary_namespace, secondary_namespace, key);

            let current = match self.writes.get(&key) {
                Some(pending) => pending.clone(),
                None => {
                    let entries = self.entries.lock().map_err(|_| memory_kv_lock_error())?;
                    entries.get(&key).cloned()
                }
            };

            match current {
                Some(current) if current == expected => {
                    self.writes.insert(key, Some(replacement.to_vec()));
                    Ok(true)
                }
                _ => Ok(false),
            }
        }

        async fn kv_list(
            &mut self,
            primary_namespace: &str,
            secondary_namespace: &str,
        ) -> Result<Vec<String>, DatabaseError> {
            let entries = self.entries.lock().map_err(|_| memory_kv_lock_error())?;
            let mut keys = entries
                .keys()
                .filter(|(primary, secondary, _)| {
                    primary == primary_namespace && secondary == secondary_namespace
                })
                .map(|(_, _, key)| key.clone())
                .collect::<BTreeSet<_>>();

            for ((primary, secondary, key), value) in &self.writes {
                if primary == primary_namespace && secondary == secondary_namespace {
                    match value {
                        Some(_) => {
                            keys.insert(key.clone());
                        }
                        None => {
                            keys.remove(key);
                        }
                    }
                }
            }

            Ok(keys.into_iter().collect())
        }
    }

    #[async_trait::async_trait]
    impl DbTransactionFinalizer for MemoryKvTransaction {
        type Err = DatabaseError;

        async fn commit(self: Box<Self>) -> Result<(), Self::Err> {
            let this = *self;
            let mut entries = this.entries.lock().map_err(|_| memory_kv_lock_error())?;

            for (key, value) in this.writes {
                match value {
                    Some(value) => {
                        entries.insert(key, value);
                    }
                    None => {
                        entries.remove(&key);
                    }
                }
            }

            Ok(())
        }

        async fn rollback(self: Box<Self>) -> Result<(), Self::Err> {
            Ok(())
        }
    }

    #[derive(Debug)]
    struct UnusedKvStore;

    #[async_trait::async_trait]
    impl KVStoreDatabase for UnusedKvStore {
        type Err = DatabaseError;

        async fn kv_read(
            &self,
            _primary_namespace: &str,
            _secondary_namespace: &str,
            _key: &str,
        ) -> Result<Option<Vec<u8>>, Self::Err> {
            Ok(None)
        }

        async fn kv_list(
            &self,
            _primary_namespace: &str,
            _secondary_namespace: &str,
        ) -> Result<Vec<String>, Self::Err> {
            Ok(Vec::new())
        }
    }

    #[async_trait::async_trait]
    impl KVStore for UnusedKvStore {
        async fn begin_transaction(
            &self,
        ) -> Result<Box<dyn KVStoreTransaction<Self::Err> + Send + Sync>, DatabaseError> {
            Err(DatabaseError::Database(Box::new(std::io::Error::other(
                "unused kv store transaction",
            ))))
        }
    }

    fn test_cln_with_kv(kv_store: DynKVStore) -> Cln {
        Cln {
            rpc_socket: PathBuf::new(),
            fee_reserve: FeeReserve {
                min_fee_reserve: Amount::ZERO,
                percent_fee_reserve: 0.0,
            },
            expose_private_channels: false,
            bolt12: true,
            wait_invoice_cancel_token: CancellationToken::new(),
            wait_invoice_is_active: Arc::new(AtomicBool::new(false)),
            kv_store,
        }
    }

    fn test_cln() -> Cln {
        test_cln_with_kv(Arc::new(UnusedKvStore))
    }

    fn test_cln_with_memory_kv() -> Cln {
        test_cln_with_kv(Arc::new(MemoryKvStore::default()))
    }

    struct TestRpcSocket(PathBuf);

    impl TestRpcSocket {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("cdk-cln-{}.sock", Uuid::new_v4())))
        }
    }

    impl Drop for TestRpcSocket {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    async fn receive_wait_request(
        connection: &mut Framed<UnixStream, cln_rpc::codec::JsonCodec>,
        last_pay_index: u64,
    ) -> serde_json::Value {
        let request = connection.next().await.unwrap().unwrap();
        assert_eq!(request["method"], "waitanyinvoice");
        assert_eq!(request["params"]["lastpay_index"], last_pay_index);
        request
    }

    async fn send_paid_invoice(
        connection: &mut Framed<UnixStream, cln_rpc::codec::JsonCodec>,
        last_pay_index: u64,
    ) {
        let request = receive_wait_request(connection, last_pay_index).await;
        connection
            .send(serde_json::json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "result": {
                    "status": "paid",
                    "created_index": 1,
                    "expires_at": 2000000000,
                    "label": "reconnect-test",
                    "payment_hash": "01".repeat(32),
                    "pay_index": last_pay_index + 1,
                    "amount_received_msat": 1000
                }
            }))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn payment_event_stream_recovers_after_disconnect() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let socket = TestRpcSocket::new();
            let listener = UnixListener::bind(&socket.0).unwrap();
            let mut cln = test_cln_with_memory_kv();
            cln.rpc_socket = socket.0.clone();
            let mut tx = cln.kv_store.begin_transaction().await.unwrap();
            tx.kv_write(
                CLN_KV_PRIMARY_NAMESPACE,
                CLN_KV_SECONDARY_NAMESPACE,
                LAST_PAY_INDEX_KV_KEY,
                b"41",
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();

            let mut stream = cln.wait_payment_event().await.unwrap();
            let (connection, _) = listener.accept().await.unwrap();
            let mut connection = Framed::new(connection, cln_rpc::codec::JsonCodec::default());
            let (event, ()) = tokio::join!(stream.next(), send_paid_invoice(&mut connection, 41));
            assert!(matches!(event, Some(Event::PaymentReceived(_))));
            assert!(cln.is_payment_event_stream_active());
            // The index is stored only once the consumer asks for the next
            // event, so an invoice the mint never handled is replayed.
            assert_eq!(cln.get_last_pay_index().await.unwrap(), Some(41));

            // Simulate CLN going away while waitanyinvoice is outstanding.
            let (event, ()) = tokio::join!(stream.next(), async {
                receive_wait_request(&mut connection, 42).await;
                assert_eq!(cln.get_last_pay_index().await.unwrap(), Some(42));
                drop(connection);
                drop(listener);
                std::fs::remove_file(&socket.0).unwrap();
            });
            assert!(event.is_none(), "a dead connection must close the stream");
            assert!(!cln.is_payment_event_stream_active());
            assert!(cln.wait_payment_event().await.is_err());
            assert!(!cln.is_payment_event_stream_active());

            // The supervisor retries this entry point when CLN comes back.
            let listener = UnixListener::bind(&socket.0).unwrap();
            let mut stream = cln.wait_payment_event().await.unwrap();
            let (connection, _) = listener.accept().await.unwrap();
            let mut connection = Framed::new(connection, cln_rpc::codec::JsonCodec::default());
            let (event, ()) = tokio::join!(stream.next(), send_paid_invoice(&mut connection, 42));
            match event {
                Some(Event::PaymentReceived(payment)) => {
                    assert_eq!(
                        payment.payment_identifier,
                        PaymentIdentifier::PaymentHash([1; 32])
                    );
                    assert_eq!(
                        payment.payment_amount,
                        Amount::new(1000, CurrencyUnit::Msat)
                    );
                }
                event => panic!("expected a payment after reconnect, got {event:?}"),
            }
            assert!(cln.is_payment_event_stream_active());
            assert_eq!(cln.get_last_pay_index().await.unwrap(), Some(42));

            cln.cancel_payment_event_stream();
            assert!(stream.next().await.is_none());
            assert!(!cln.is_payment_event_stream_active());
        })
        .await
        .expect("payment stream recovery must complete promptly");
    }

    fn test_invoice() -> Bolt11Invoice {
        Bolt11Invoice::from_str("lnbc100n1pnvpufspp5djn8hrq49r8cghwye9kqw752qjncwyfnrprhprpqk43mwcy4yfsqdq5g9kxy7fqd9h8vmmfvdjscqzzsxqyz5vqsp5uhpjt36rj75pl7jq2sshaukzfkt7uulj456s4mh7uy7l6vx7lvxs9qxpqysgqedwz08acmqwtk8g4vkwm2w78suwt2qyzz6jkkwcgrjm3r3hs6fskyhvud4fan3keru7emjm8ygqpcrwtlmhfjfmer3afs5hhwamgr4cqtactdq")
            .expect("test invoice must parse")
    }

    async fn stored_last_pay_index(kv_store: &DynKVStore) -> Option<Vec<u8>> {
        kv_store
            .kv_read(
                CLN_KV_PRIMARY_NAMESPACE,
                CLN_KV_SECONDARY_NAMESPACE,
                LAST_PAY_INDEX_KV_KEY,
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn last_pay_index_only_moves_forward() {
        let kv_store: DynKVStore = Arc::new(MemoryKvStore::default());

        assert!(advance_last_pay_index(&kv_store, 10).await.unwrap());
        assert_eq!(stored_last_pay_index(&kv_store).await, Some(b"10".to_vec()));

        // A replica that lags behind reports an older index.
        assert!(!advance_last_pay_index(&kv_store, 9).await.unwrap());
        assert!(!advance_last_pay_index(&kv_store, 10).await.unwrap());
        assert_eq!(stored_last_pay_index(&kv_store).await, Some(b"10".to_vec()));

        assert!(advance_last_pay_index(&kv_store, 12).await.unwrap());
        assert_eq!(stored_last_pay_index(&kv_store).await, Some(b"12".to_vec()));
    }

    #[tokio::test]
    async fn last_pay_index_replaces_an_unreadable_value() {
        let kv_store: DynKVStore = Arc::new(MemoryKvStore::default());
        let mut tx = kv_store.begin_transaction().await.unwrap();
        tx.kv_write(
            CLN_KV_PRIMARY_NAMESPACE,
            CLN_KV_SECONDARY_NAMESPACE,
            LAST_PAY_INDEX_KV_KEY,
            b"not-a-number",
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();

        assert!(advance_last_pay_index(&kv_store, 3).await.unwrap());
        assert_eq!(stored_last_pay_index(&kv_store).await, Some(b"3".to_vec()));
    }

    #[tokio::test]
    async fn lagging_replica_stream_does_not_rewind_shared_index() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let socket = TestRpcSocket::new();
            let listener = UnixListener::bind(&socket.0).unwrap();
            let kv_store: DynKVStore = Arc::new(MemoryKvStore::default());
            let mut lagging = test_cln_with_kv(kv_store.clone());
            lagging.rpc_socket = socket.0.clone();
            assert!(advance_last_pay_index(&kv_store, 41).await.unwrap());

            let mut stream = lagging.wait_payment_event().await.unwrap();
            let (connection, _) = listener.accept().await.unwrap();
            let mut connection = Framed::new(connection, cln_rpc::codec::JsonCodec::default());

            // Another replica handles later invoices while this stream still
            // waits from index 41.
            assert!(advance_last_pay_index(&kv_store, 50).await.unwrap());

            let (event, ()) = tokio::join!(stream.next(), send_paid_invoice(&mut connection, 41));
            assert!(matches!(event, Some(Event::PaymentReceived(_))));
            assert_eq!(lagging.get_last_pay_index().await.unwrap(), Some(50));

            // Asking for the next event stores this stream's index of 42,
            // which must not replace the newer shared value.
            let (_, request) = tokio::join!(
                tokio::time::timeout(Duration::from_millis(200), stream.next()),
                receive_wait_request(&mut connection, 42)
            );
            assert_eq!(request["params"]["lastpay_index"], 42);
            assert_eq!(lagging.get_last_pay_index().await.unwrap(), Some(50));

            lagging.cancel_payment_event_stream();
        })
        .await
        .expect("lagging replica test must complete promptly");
    }

    #[tokio::test]
    async fn payment_quotes_round_up_sat_principals() {
        for (msat, sat) in [
            (1, 1),
            (999, 1),
            (1_000, 1),
            (1_999, 2),
            (2_000, 2),
            (u64::MAX, u64::MAX / 1_000 + 1),
        ] {
            for (unit, expected) in [(CurrencyUnit::Sat, sat), (CurrencyUnit::Msat, msat)] {
                let quote = test_cln()
                    .get_payment_quote(
                        &unit,
                        OutgoingPaymentOptions::Bolt11(Box::new(Bolt11OutgoingPaymentOptions {
                            bolt11: test_invoice(),
                            max_fee_amount: None,
                            timeout_secs: None,
                            melt_options: Some(MeltOptions::new_mpp(msat)),
                            quote_id: QuoteId::new(),
                        })),
                    )
                    .await
                    .unwrap();
                assert_eq!(quote.amount, Amount::new(expected, unit.clone()));
                let quote = test_cln()
                    .get_payment_quote(
                        &unit,
                        OutgoingPaymentOptions::Bolt12(Box::new(
                            payment::Bolt12OutgoingPaymentOptions {
                                offer:
                                    "lno1zcss9mk8y3wkklfvevcrszlmu23kfrxh49px20665dqwmn4p72pksese"
                                        .parse()
                                        .unwrap(),
                                max_fee_amount: None,
                                timeout_secs: None,
                                melt_options: Some(MeltOptions::new_amountless(msat)),
                                quote_id: QuoteId::new(),
                            },
                        )),
                    )
                    .await
                    .unwrap();
                assert_eq!(quote.amount, Amount::new(expected, unit));
            }
        }
    }

    #[tokio::test]
    async fn synchronous_payment_rounds_up_total_for_sat_quotes() {
        for reconcile in [false, true] {
            tokio::time::timeout(Duration::from_secs(5), async {
                let socket = TestRpcSocket::new();
                let listener = UnixListener::bind(&socket.0).unwrap();
                let mut cln = test_cln_with_memory_kv();
                cln.rpc_socket = socket.0.clone();
                let payment = cln.make_payment(
                    &CurrencyUnit::Sat,
                    OutgoingPaymentOptions::Bolt11(Box::new(Bolt11OutgoingPaymentOptions {
                        bolt11: test_invoice(),
                        max_fee_amount: None,
                        timeout_secs: None,
                        melt_options: None,
                        quote_id: QuoteId::new(),
                    })),
                );
                let server = async {
                    // make_payment opens its xpay connection before checking listpays.
                    let (connection, _) = listener.accept().await.unwrap();
                    let mut pay = Framed::new(connection, cln_rpc::codec::JsonCodec::default());
                    let (connection, _) = listener.accept().await.unwrap();
                    let mut check = Framed::new(connection, cln_rpc::codec::JsonCodec::default());
                    let request = check.next().await.unwrap().unwrap();
                    assert_eq!(request["method"], "listpays");
                    check
                        .send(serde_json::json!({
                            "jsonrpc": "2.0", "id": request["id"], "result": {"pays": []}
                        }))
                        .await
                        .unwrap();
                    let request = pay.next().await.unwrap().unwrap();
                    assert_eq!(request["method"], "xpay");
                    if reconcile {
                        pay.send(serde_json::json!({
                            "jsonrpc": "2.0", "id": request["id"],
                            "error": {"code": 219, "message": "already paid"}
                        }))
                        .await
                        .unwrap();
                        let (connection, _) = listener.accept().await.unwrap();
                        let mut check =
                            Framed::new(connection, cln_rpc::codec::JsonCodec::default());
                        let request = check.next().await.unwrap().unwrap();
                        assert_eq!(request["method"], "listpays");
                        let mut payment = test_listpays_payment(1, ListpaysPaysStatus::COMPLETE);
                        payment.amount_sent_msat = Some(CLN_Amount::from_msat(10001));
                        check
                            .send(serde_json::json!({
                                "jsonrpc": "2.0", "id": request["id"], "result": {"pays": [payment]}
                            }))
                            .await
                            .unwrap();
                    } else {
                        pay.send(serde_json::json!({
                            "jsonrpc": "2.0", "id": request["id"], "result": {
                                "amount_msat": 10000, "amount_sent_msat": 10001,
                                "failed_parts": 0, "successful_parts": 1,
                                "payment_preimage": "01".repeat(32)
                            }
                        }))
                        .await
                        .unwrap();
                    }
                };
                let (response, ()) = tokio::join!(payment, server);
                let response = response.unwrap();
                assert_eq!(response.status, MeltQuoteState::Paid);
                assert_eq!(response.total_spent, Amount::new(11, CurrencyUnit::Sat));
            })
            .await
            .expect("mock payment must complete promptly");
        }
    }

    fn amountless_invoice() -> Bolt11Invoice {
        use cdk_common::bitcoin::hashes::{sha256, Hash};
        use cdk_common::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use cdk_common::lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};

        let key = SecretKey::from_slice(&[1; 32]).unwrap();
        InvoiceBuilder::new(Currency::Regtest)
            .description("amountless".to_owned())
            .payment_hash(sha256::Hash::from_byte_array([42; 32]))
            .payment_secret(PaymentSecret([43; 32]))
            .current_timestamp()
            .min_final_cltv_expiry_delta(144)
            .build_signed(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &key))
            .unwrap()
    }

    #[test]
    fn xpay_amount_is_only_sent_for_amountless_invoices() {
        assert_eq!(
            bolt11_xpay_amount_msat(&amountless_invoice(), 10_000).unwrap(),
            Some(10_000)
        );

        // The test invoice carries 10,000 msat
        let invoice = test_invoice();
        assert_eq!(bolt11_xpay_amount_msat(&invoice, 10_000).unwrap(), None);
        for amount in [9_999, 10_001] {
            assert!(matches!(
                bolt11_xpay_amount_msat(&invoice, amount),
                Err(payment::Error::AmountMismatch)
            ));
        }
    }

    /// An amountless melt option matching the invoice is accepted at quote time,
    /// so the payment must not hand xpay an `amount_msat` it rejects as
    /// unnecessary for an invoice with an amount.
    #[tokio::test]
    async fn amountless_option_on_invoice_with_amount_omits_xpay_amount() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let socket = TestRpcSocket::new();
            let listener = UnixListener::bind(&socket.0).unwrap();
            let mut cln = test_cln();
            cln.rpc_socket = socket.0.clone();
            let invoice = test_invoice();
            let invoice_amount = invoice.amount_milli_satoshis().unwrap();
            let payment = cln.make_payment(
                &CurrencyUnit::Msat,
                OutgoingPaymentOptions::Bolt11(Box::new(Bolt11OutgoingPaymentOptions {
                    bolt11: invoice,
                    max_fee_amount: None,
                    timeout_secs: None,
                    melt_options: Some(MeltOptions::new_amountless(invoice_amount)),
                    quote_id: QuoteId::new(),
                })),
            );
            let server = async {
                let (connection, _) = listener.accept().await.unwrap();
                let mut pay = Framed::new(connection, cln_rpc::codec::JsonCodec::default());
                let (connection, _) = listener.accept().await.unwrap();
                let mut check = Framed::new(connection, cln_rpc::codec::JsonCodec::default());
                let request = check.next().await.unwrap().unwrap();
                assert_eq!(request["method"], "listpays");
                check
                    .send(serde_json::json!({
                        "jsonrpc": "2.0", "id": request["id"], "result": {"pays": []}
                    }))
                    .await
                    .unwrap();
                let request = pay.next().await.unwrap().unwrap();
                assert_eq!(request["method"], "xpay");
                assert!(
                    request["params"]["amount_msat"].is_null(),
                    "xpay rejects amount_msat for an invoice with an amount"
                );
                pay.send(serde_json::json!({
                    "jsonrpc": "2.0", "id": request["id"], "result": {
                        "amount_msat": 10000, "amount_sent_msat": 10000,
                        "failed_parts": 0, "successful_parts": 1,
                        "payment_preimage": "01".repeat(32)
                    }
                }))
                .await
                .unwrap();
            };
            let (response, ()) = tokio::join!(payment, server);
            assert_eq!(response.unwrap().status, MeltQuoteState::Paid);
        })
        .await
        .expect("mock payment must complete promptly");
    }

    #[tokio::test]
    async fn get_payment_quote_rejects_amountless_mismatch() {
        let invoice = test_invoice();
        let invoice_amount = invoice
            .amount_milli_satoshis()
            .expect("test invoice must include amount");
        let options = Bolt11OutgoingPaymentOptions {
            bolt11: invoice,
            max_fee_amount: None,
            timeout_secs: None,
            melt_options: Some(MeltOptions::new_amountless(invoice_amount + 1)),
            quote_id: cdk_common::QuoteId::new(),
        };

        let err = test_cln()
            .get_payment_quote(
                &CurrencyUnit::Msat,
                OutgoingPaymentOptions::Bolt11(Box::new(options)),
            )
            .await
            .expect_err("amountless override must match invoice amount");

        assert!(matches!(err, payment::Error::AmountMismatch));
    }

    #[tokio::test]
    async fn get_payment_quote_accepts_matching_amountless_amount() {
        let invoice = test_invoice();
        let invoice_amount = invoice
            .amount_milli_satoshis()
            .expect("test invoice must include amount");
        let options = Bolt11OutgoingPaymentOptions {
            bolt11: invoice,
            max_fee_amount: None,
            timeout_secs: None,
            melt_options: Some(MeltOptions::new_amountless(invoice_amount)),
            quote_id: cdk_common::QuoteId::new(),
        };

        let quote = test_cln()
            .get_payment_quote(
                &CurrencyUnit::Msat,
                OutgoingPaymentOptions::Bolt11(Box::new(options)),
            )
            .await
            .expect("matching amountless override must be accepted");

        assert_eq!(
            quote.amount,
            Amount::new(invoice_amount, CurrencyUnit::Msat)
        );
    }

    #[tokio::test]
    async fn bolt12_quote_payment_hash_round_trips_through_kv() {
        let cln = test_cln_with_memory_kv();
        let quote_id = QuoteId::new();
        let payment_hash = [42; 32];

        cln.write_bolt12_quote_payment_hash(&quote_id, &payment_hash)
            .await
            .expect("payment hash should be written");

        let stored_payment_hash = cln
            .read_bolt12_quote_payment_hash(&quote_id)
            .await
            .expect("payment hash should be read");

        assert_eq!(
            stored_payment_hash,
            Bolt12QuotePaymentHashLookup::Found(payment_hash)
        );
        assert_eq!(
            Cln::bolt12_quote_payment_hash_key(&quote_id).expect("uuid quote id should be valid"),
            quote_id.to_string()
        );
    }

    #[tokio::test]
    async fn bolt12_quote_payment_hash_repeat_of_same_hash_is_idempotent() {
        let cln = test_cln_with_memory_kv();
        let quote_id = QuoteId::new();
        let payment_hash = [1; 32];

        cln.write_bolt12_quote_payment_hash(&quote_id, &payment_hash)
            .await
            .expect("first payment hash should be written");
        cln.write_bolt12_quote_payment_hash(&quote_id, &payment_hash)
            .await
            .expect("repeating the same payment hash must succeed for recovery");

        let stored_payment_hash = cln
            .read_bolt12_quote_payment_hash(&quote_id)
            .await
            .expect("payment hash should be read");

        assert_eq!(
            stored_payment_hash,
            Bolt12QuotePaymentHashLookup::Found(payment_hash)
        );
    }

    #[tokio::test]
    async fn bolt12_quote_payment_hash_binding_is_write_once() {
        let cln = test_cln_with_memory_kv();
        let quote_id = QuoteId::new();
        let first_payment_hash = [1; 32];
        let second_payment_hash = [2; 32];

        cln.write_bolt12_quote_payment_hash(&quote_id, &first_payment_hash)
            .await
            .expect("first payment hash should be written");

        let err = cln
            .write_bolt12_quote_payment_hash(&quote_id, &second_payment_hash)
            .await
            .expect_err("a conflicting payment hash must be rejected");
        assert!(
            matches!(err, Error::Bolt12QuoteBindingConflict { .. }),
            "unexpected error: {err}"
        );

        let stored_payment_hash = cln
            .read_bolt12_quote_payment_hash(&quote_id)
            .await
            .expect("payment hash should be read");

        assert_eq!(
            stored_payment_hash,
            Bolt12QuotePaymentHashLookup::Found(first_payment_hash),
            "the first binding must be retained"
        );
    }

    #[tokio::test]
    async fn failed_bolt12_binding_can_be_released_without_removing_a_retry() {
        let cln = test_cln_with_memory_kv();
        let quote_id = QuoteId::new();
        let failed_payment_hash = [1; 32];
        let retry_payment_hash = [2; 32];

        cln.write_bolt12_quote_payment_hash(&quote_id, &failed_payment_hash)
            .await
            .expect("failed payment hash should be written");
        assert!(cln
            .delete_bolt12_quote_payment_hash_if_equals(&quote_id, &failed_payment_hash)
            .await
            .expect("failed binding should be released"));

        cln.write_bolt12_quote_payment_hash(&quote_id, &retry_payment_hash)
            .await
            .expect("retry should claim the released quote");
        assert!(!cln
            .delete_bolt12_quote_payment_hash_if_equals(&quote_id, &failed_payment_hash)
            .await
            .expect("stale cleanup should be checked atomically"));

        assert_eq!(
            cln.read_bolt12_quote_payment_hash(&quote_id)
                .await
                .expect("retry binding should remain readable"),
            Bolt12QuotePaymentHashLookup::Found(retry_payment_hash),
            "stale failed-payment cleanup must not remove a newer retry"
        );
    }

    #[tokio::test]
    async fn bolt12_quote_payment_hash_concurrent_claims_have_single_winner() {
        let kv_store = Arc::new(MemoryKvStore::default());
        let first_cln = test_cln_with_kv(kv_store.clone());
        let second_cln = test_cln_with_kv(kv_store);
        let quote_id = QuoteId::new();
        let first_payment_hash = [1; 32];
        let second_payment_hash = [2; 32];

        let (first_result, second_result) = tokio::join!(
            first_cln.write_bolt12_quote_payment_hash(&quote_id, &first_payment_hash),
            second_cln.write_bolt12_quote_payment_hash(&quote_id, &second_payment_hash),
        );

        let outcomes = [&first_result, &second_result];
        let winners = outcomes.iter().filter(|result| result.is_ok()).count();
        let conflicts = outcomes
            .iter()
            .filter(|result| matches!(result, Err(Error::Bolt12QuoteBindingConflict { .. })))
            .count();

        assert_eq!(winners, 1, "exactly one dispatch may claim the quote");
        assert_eq!(conflicts, 1, "the losing dispatch must be rejected");

        let winner_hash = if first_result.is_ok() {
            first_payment_hash
        } else {
            second_payment_hash
        };
        let stored_payment_hash = first_cln
            .read_bolt12_quote_payment_hash(&quote_id)
            .await
            .expect("payment hash should be read");
        assert_eq!(
            stored_payment_hash,
            Bolt12QuotePaymentHashLookup::Found(winner_hash),
            "the stored binding must belong to the winning dispatch"
        );
    }

    #[test]
    fn cln_payment_selection_prefers_pending_over_failed() {
        let failed = test_listpays_payment(1, ListpaysPaysStatus::FAILED);
        let pending = test_listpays_payment(2, ListpaysPaysStatus::PENDING);
        let payments = [failed, pending];

        let selected = select_cln_payment(&payments).expect("payment should be selected");

        assert_eq!(selected.status, ListpaysPaysStatus::PENDING);
        assert_eq!(selected.payment_hash, *Sha256::from_bytes_ref(&[2; 32]));
    }

    #[test]
    fn xpay_error_classification_controls_bolt12_binding_retention() {
        let transport_error = cln_rpc::RpcError {
            code: None,
            message: "no response from lightningd".to_string(),
            data: None,
        };
        let coded_error = cln_rpc::RpcError {
            code: Some(209),
            message: "other payment error".to_string(),
            data: None,
        };
        let already_paid_error = cln_rpc::RpcError {
            code: Some(219),
            message: "invoice already paid".to_string(),
            data: None,
        };
        let no_route_error = cln_rpc::RpcError {
            code: Some(XPAY_ROUTE_NOT_FOUND_ERROR_CODE),
            message: "could not find a route".to_string(),
            data: None,
        };

        assert!(should_retain_bolt12_binding_after_xpay_error(
            &transport_error,
            Some(MeltQuoteState::Failed)
        ));
        assert!(should_retain_bolt12_binding_after_xpay_error(
            &coded_error,
            None
        ));
        assert!(!should_retain_bolt12_binding_after_xpay_error(
            &no_route_error,
            None
        ));
        assert!(should_retain_bolt12_binding_after_xpay_error(
            &coded_error,
            Some(MeltQuoteState::Unknown)
        ));
        assert!(should_retain_bolt12_binding_after_xpay_error(
            &coded_error,
            Some(MeltQuoteState::Pending)
        ));
        assert!(should_retain_bolt12_binding_after_xpay_error(
            &already_paid_error,
            Some(MeltQuoteState::Paid)
        ));
        // `check_outgoing_payment` reports Failed only once no invocation for
        // the hash can still send a part, so it releases the binding after a
        // coded xpay error, but not after a client-side one.
        assert!(!should_retain_bolt12_binding_after_xpay_error(
            &coded_error,
            Some(MeltQuoteState::Failed)
        ));
        assert!(should_retain_bolt12_binding_after_xpay_error(
            &transport_error,
            Some(MeltQuoteState::Failed)
        ));
        assert!(should_retain_bolt12_binding_after_xpay_error(
            &coded_error,
            Some(MeltQuoteState::Unpaid)
        ));
    }

    #[test]
    fn cln_payment_selection_prefers_complete_over_pending() {
        let pending = test_listpays_payment(1, ListpaysPaysStatus::PENDING);
        let complete = test_listpays_payment(2, ListpaysPaysStatus::COMPLETE);
        let payments = [pending, complete];

        let selected = select_cln_payment(&payments).expect("payment should be selected");

        assert_eq!(selected.status, ListpaysPaysStatus::COMPLETE);
        assert_eq!(selected.payment_hash, *Sha256::from_bytes_ref(&[2; 32]));
    }

    #[test]
    fn cln_payment_selection_returns_failed_when_all_failed() {
        let failed = test_listpays_payment(1, ListpaysPaysStatus::FAILED);
        let payments = [failed];

        let selected = select_cln_payment(&payments).expect("payment should be selected");

        assert_eq!(selected.status, ListpaysPaysStatus::FAILED);
    }

    #[test]
    fn cln_payment_selection_returns_none_when_missing() {
        assert!(select_cln_payment(&[]).is_none());
    }

    #[test]
    fn xpay_explicit_terminal_errors_do_not_require_payment_record() {
        for code in [
            XPAY_DESTINATION_PERMANENT_FAILURE_ERROR_CODE,
            XPAY_ROUTE_NOT_FOUND_ERROR_CODE,
            XPAY_ROUTE_TOO_EXPENSIVE_ERROR_CODE,
            XPAY_INVOICE_EXPIRED_ERROR_CODE,
        ] {
            assert_eq!(
                xpay_error_state(&test_rpc_error(Some(code)), None),
                MeltQuoteState::Failed
            );
            assert_eq!(
                xpay_error_state(&test_rpc_error(Some(code)), Some(MeltQuoteState::Unknown)),
                MeltQuoteState::Failed
            );
            assert_eq!(
                xpay_error_state(&test_rpc_error(Some(code)), Some(MeltQuoteState::Failed)),
                MeltQuoteState::Failed
            );
        }
    }

    #[test]
    fn xpay_nonspecific_rpc_errors_ignore_negative_reconciliation_until_settled() {
        for code in [-1, 209] {
            assert_eq!(
                xpay_error_state(&test_rpc_error(Some(code)), None),
                MeltQuoteState::Unknown
            );
            assert_eq!(
                xpay_error_state(&test_rpc_error(Some(code)), Some(MeltQuoteState::Unknown)),
                MeltQuoteState::Unknown
            );
            // Failed is observed only once every dispatch has returned and no
            // part is pending or complete.
            assert_eq!(
                xpay_error_state(&test_rpc_error(Some(code)), Some(MeltQuoteState::Failed)),
                MeltQuoteState::Failed
            );
            assert_eq!(
                xpay_error_state(&test_rpc_error(Some(code)), Some(MeltQuoteState::Unpaid)),
                MeltQuoteState::Unknown
            );
        }
    }

    #[test]
    fn xpay_transport_and_already_paid_errors_are_ambiguous() {
        assert_eq!(
            xpay_error_state(&test_rpc_error(None), None),
            MeltQuoteState::Unknown
        );
        assert_eq!(
            xpay_error_state(&test_rpc_error(Some(XPAY_ALREADY_PAID_ERROR_CODE)), None),
            MeltQuoteState::Unknown
        );
        assert_eq!(
            xpay_error_state(&test_rpc_error(None), Some(MeltQuoteState::Failed)),
            MeltQuoteState::Unknown
        );
    }

    /// Answers the requests on the next connection in order, checking each
    /// method. Each reply is the `result` or `error` member of the response.
    async fn serve_requests(listener: &UnixListener, replies: Vec<(&str, serde_json::Value)>) {
        let (connection, _) = listener.accept().await.unwrap();
        let mut connection = Framed::new(connection, cln_rpc::codec::JsonCodec::default());
        for (method, reply) in replies {
            let request = connection.next().await.unwrap().unwrap();
            assert_eq!(request["method"], method);
            let mut response = serde_json::json!({"jsonrpc": "2.0", "id": request["id"]});
            for (key, value) in reply.as_object().unwrap() {
                response[key] = value.clone();
            }
            connection.send(response).await.unwrap();
        }
    }

    fn test_sendpay(id: u64, status: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "groupid": 1, "partid": id, "created_index": id, "created_at": 1,
            "payment_hash": hex::encode(test_invoice().payment_hash().as_ref() as &[u8]),
            "status": status, "amount_sent_msat": 10000
        })
    }

    async fn set_open_xpay_dispatches(
        kv_store: &MemoryKvStore,
        payment_hash: &[u8; 32],
        open: u64,
    ) {
        let mut tx = kv_store
            .begin_transaction()
            .await
            .expect("transaction should begin");
        tx.kv_write(
            CLN_KV_PRIMARY_NAMESPACE,
            CLN_KV_XPAY_DISPATCH_SECONDARY_NAMESPACE,
            &hex::encode(payment_hash),
            open.to_string().as_bytes(),
        )
        .await
        .expect("dispatch count should be written");
        tx.commit().await.expect("transaction should commit");
    }

    #[tokio::test]
    async fn xpay_dispatch_count_tracks_open_invocations() {
        let cln = test_cln_with_memory_kv();
        let payment_hash = [7; 32];

        assert_eq!(cln.open_xpay_dispatches(&payment_hash).await.unwrap(), None);
        cln.open_xpay_dispatch(&payment_hash).await.unwrap();
        cln.open_xpay_dispatch(&payment_hash).await.unwrap();
        assert_eq!(
            cln.open_xpay_dispatches(&payment_hash).await.unwrap(),
            Some(2)
        );
        cln.close_xpay_dispatch(&payment_hash).await;
        assert_eq!(
            cln.open_xpay_dispatches(&payment_hash).await.unwrap(),
            Some(1)
        );
        cln.close_xpay_dispatch(&payment_hash).await;
        assert_eq!(
            cln.open_xpay_dispatches(&payment_hash).await.unwrap(),
            Some(0)
        );
        // An extra close never takes the count below zero.
        cln.close_xpay_dispatch(&payment_hash).await;
        assert_eq!(
            cln.open_xpay_dispatches(&payment_hash).await.unwrap(),
            Some(0)
        );
    }

    /// The status `check_outgoing_payment` reports for the test invoice's
    /// hash, with `open` recorded dispatches (or no record) and CLN answering
    /// `replies`. The server answers only the requests listed, so an
    /// unexpected `listsendpays` fails the check.
    async fn outgoing_state(
        open: Option<u64>,
        replies: Vec<(&'static str, serde_json::Value)>,
    ) -> MeltQuoteState {
        tokio::time::timeout(Duration::from_secs(5), async {
            let kv_store = Arc::new(MemoryKvStore::default());
            let payment_hash = *test_invoice().payment_hash().as_ref();
            if let Some(open) = open {
                set_open_xpay_dispatches(&kv_store, &payment_hash, open).await;
            }
            let socket = TestRpcSocket::new();
            let listener = UnixListener::bind(&socket.0).unwrap();
            let mut cln = test_cln_with_kv(kv_store);
            cln.rpc_socket = socket.0.clone();

            let identifier = PaymentIdentifier::PaymentHash(payment_hash);
            let (response, ()) = tokio::join!(
                cln.check_outgoing_payment(&identifier),
                serve_requests(&listener, replies)
            );
            response.expect("status check should succeed").status
        })
        .await
        .expect("status check must complete promptly")
    }

    fn listpays_reply(pays: Vec<ListpaysPays>) -> serde_json::Value {
        serde_json::json!({"result": {"pays": pays}})
    }

    fn listsendpays_reply(parts: Vec<serde_json::Value>) -> serde_json::Value {
        serde_json::json!({"result": {"payments": parts}})
    }

    #[tokio::test]
    async fn failed_payment_settles_once_every_dispatch_returned() {
        let failed = || test_listpays_payment(1, ListpaysPaysStatus::FAILED);

        // Every dispatch returned and every part failed: no part can settle.
        assert_eq!(
            outgoing_state(
                Some(0),
                vec![
                    ("listpays", listpays_reply(vec![failed()])),
                    (
                        "listsendpays",
                        listsendpays_reply(vec![
                            test_sendpay(1, "failed"),
                            test_sendpay(2, "failed")
                        ])
                    ),
                ]
            )
            .await,
            MeltQuoteState::Failed
        );

        // xpay returned without sending any part.
        assert_eq!(
            outgoing_state(
                Some(0),
                vec![
                    ("listpays", listpays_reply(vec![])),
                    ("listsendpays", listsendpays_reply(vec![])),
                ]
            )
            .await,
            MeltQuoteState::Failed
        );

        // A part still in flight may settle.
        assert_eq!(
            outgoing_state(
                Some(0),
                vec![
                    ("listpays", listpays_reply(vec![failed()])),
                    (
                        "listsendpays",
                        listsendpays_reply(vec![
                            test_sendpay(1, "failed"),
                            test_sendpay(2, "pending")
                        ])
                    ),
                ]
            )
            .await,
            MeltQuoteState::Unknown
        );

        // An invocation that has not returned may still send parts, and a hash
        // with no record may have been dispatched elsewhere: listsendpays is
        // not consulted.
        for open in [Some(1), None] {
            assert_eq!(
                outgoing_state(open, vec![("listpays", listpays_reply(vec![failed()]))]).await,
                MeltQuoteState::Unknown
            );
        }
    }

    /// Runs `make_payment` for the test invoice. xpay answers `xpay_reply`,
    /// or closes the connection without answering when it is `None`; the
    /// reconciliation that follows is answered by `reconcile`.
    async fn failed_xpay_payment(
        xpay_reply: Option<serde_json::Value>,
        reconcile: Vec<(&'static str, serde_json::Value)>,
    ) -> (MeltQuoteState, Option<u64>) {
        tokio::time::timeout(Duration::from_secs(5), async {
            let socket = TestRpcSocket::new();
            let listener = UnixListener::bind(&socket.0).unwrap();
            let mut cln = test_cln_with_memory_kv();
            cln.rpc_socket = socket.0.clone();
            let payment = cln.make_payment(
                &CurrencyUnit::Sat,
                OutgoingPaymentOptions::Bolt11(Box::new(Bolt11OutgoingPaymentOptions {
                    bolt11: test_invoice(),
                    max_fee_amount: None,
                    timeout_secs: None,
                    melt_options: None,
                    quote_id: QuoteId::new(),
                })),
            );
            let server = async {
                // make_payment opens its xpay connection before checking listpays.
                let (connection, _) = listener.accept().await.unwrap();
                let mut pay = Framed::new(connection, cln_rpc::codec::JsonCodec::default());
                serve_requests(&listener, vec![("listpays", listpays_reply(vec![]))]).await;
                let request = pay.next().await.unwrap().unwrap();
                assert_eq!(request["method"], "xpay");
                match xpay_reply {
                    Some(reply) => {
                        let mut response =
                            serde_json::json!({"jsonrpc": "2.0", "id": request["id"]});
                        response["error"] = reply;
                        pay.send(response).await.unwrap();
                    }
                    None => drop(pay),
                }
                serve_requests(&listener, reconcile).await;
            };
            let (response, ()) = tokio::join!(payment, server);
            let open = cln
                .open_xpay_dispatches(test_invoice().payment_hash().as_ref())
                .await
                .unwrap();
            (response.unwrap().status, open)
        })
        .await
        .expect("mock payment must complete promptly")
    }

    #[tokio::test]
    async fn xpay_failure_settles_when_no_part_can_still_settle() {
        let failed = test_listpays_payment(1, ListpaysPaysStatus::FAILED);

        // xpay gave up (209) and its only part failed.
        let (status, open) = failed_xpay_payment(
            Some(serde_json::json!({"code": 209, "message": "Failed after 1 attempts"})),
            vec![
                ("listpays", listpays_reply(vec![failed.clone()])),
                (
                    "listsendpays",
                    listsendpays_reply(vec![test_sendpay(1, "failed")]),
                ),
            ],
        )
        .await;
        assert_eq!(status, MeltQuoteState::Failed);
        assert_eq!(open, Some(0));

        // The connection dropped without an answer: xpay may still be running,
        // so its dispatch stays open and the payment stays Unknown.
        let (status, open) =
            failed_xpay_payment(None, vec![("listpays", listpays_reply(vec![failed]))]).await;
        assert_eq!(status, MeltQuoteState::Unknown);
        assert_eq!(open, Some(1));
    }

    #[test]
    fn xpay_positive_reconciliation_takes_precedence() {
        let transport_error = test_rpc_error(None);
        let terminal_rpc_error = test_rpc_error(Some(XPAY_ROUTE_NOT_FOUND_ERROR_CODE));

        assert_eq!(
            xpay_error_state(&transport_error, Some(MeltQuoteState::Paid)),
            MeltQuoteState::Paid
        );
        assert_eq!(
            xpay_error_state(&terminal_rpc_error, Some(MeltQuoteState::Pending)),
            MeltQuoteState::Pending
        );
    }

    #[tokio::test]
    async fn quote_id_outgoing_lookup_without_mapping_returns_unpaid() {
        let cln = test_cln_with_memory_kv();
        let payment_identifier = PaymentIdentifier::QuoteId(QuoteId::new());

        let response = cln
            .check_outgoing_payment(&payment_identifier)
            .await
            .expect("missing quote mapping should not require CLN lookup");

        assert_eq!(response.payment_lookup_id, payment_identifier);
        assert_eq!(response.status, MeltQuoteState::Unpaid);
        assert_eq!(response.payment_proof, None);
        assert_eq!(response.total_spent, Amount::new(0, CurrencyUnit::Msat));
    }

    #[tokio::test]
    async fn malformed_quote_id_mapping_returns_unknown() {
        let kv_store = Arc::new(MemoryKvStore::default());
        let cln = test_cln_with_kv(kv_store.clone());
        let quote_id = QuoteId::new();
        let key =
            Cln::bolt12_quote_payment_hash_key(&quote_id).expect("uuid quote id should be valid");

        let mut tx = kv_store
            .begin_transaction()
            .await
            .expect("transaction should begin");
        tx.kv_write(
            CLN_KV_PRIMARY_NAMESPACE,
            CLN_KV_BOLT12_OUTGOING_SECONDARY_NAMESPACE,
            &key,
            b"not-a-payment-hash",
        )
        .await
        .expect("malformed payment hash should be written");
        tx.commit().await.expect("transaction should commit");

        let payment_identifier = PaymentIdentifier::QuoteId(quote_id);
        let response = cln
            .check_outgoing_payment(&payment_identifier)
            .await
            .expect("malformed quote mapping should not require CLN lookup");

        assert_eq!(response.payment_lookup_id, payment_identifier);
        assert_eq!(response.status, MeltQuoteState::Unknown);
    }

    #[tokio::test]
    async fn base64_quote_id_mapping_is_rejected() {
        let cln = test_cln_with_memory_kv();
        let quote_id = QuoteId::BASE64("SGVsbG8gV29ybGQh".to_string());
        let payment_hash = [9; 32];

        let err = cln
            .write_bolt12_quote_payment_hash(&quote_id, &payment_hash)
            .await
            .expect_err("base64 quote ids should not be stored in CLN bolt12 mapping");

        assert!(matches!(err, Error::InvalidQuoteId));
    }

    #[tokio::test]
    async fn direct_hash_outgoing_lookup_bypasses_quote_mapping() {
        let cln = test_cln();
        let payment_hash = [7; 32];

        assert_eq!(
            cln.outgoing_payment_hash(&PaymentIdentifier::PaymentHash(payment_hash))
                .await
                .expect("payment hash should resolve"),
            Some(payment_hash)
        );
        assert_eq!(
            cln.outgoing_payment_hash(&PaymentIdentifier::Bolt12PaymentHash(payment_hash))
                .await
                .expect("bolt12 payment hash should resolve"),
            Some(payment_hash)
        );
    }
}
