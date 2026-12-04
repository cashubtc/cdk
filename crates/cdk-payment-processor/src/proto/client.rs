use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use anyhow::{anyhow, Context as AnyhowContext};
use cdk_common::grpc::{VersionInterceptor, VERSION_HEADER};
use cdk_common::nuts::nut04::Network;
use cdk_common::payment::{
    CreateIncomingPaymentResponse, IncomingPaymentOptions as CdkIncomingPaymentOptions,
    MakePaymentResponse as CdkMakePaymentResponse, MintPayment,
    PaymentQuoteResponse as CdkPaymentQuoteResponse, WaitPaymentResponse,
};
use futures::{Stream, StreamExt};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tonic::codegen::InterceptedService;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Identity};
use tonic::{async_trait, Request};
use tracing::instrument;

use crate::proto::cdk_payment_processor_client::CdkPaymentProcessorClient;
use crate::proto::{
    CheckIncomingPaymentRequest, CheckOutgoingPaymentRequest, CreatePaymentRequest, EmptyRequest,
    IncomingPaymentOptions, IntoProtoAmount, MakePaymentRequest, OutgoingPaymentRequestType,
    PaymentQuoteRequest,
};

/// Payment Processor
#[derive(Clone)]
pub struct PaymentProcessorClient {
    inner: CdkPaymentProcessorClient<InterceptedService<Channel, VersionInterceptor>>,
    payment_event_stream_is_active: Arc<AtomicBool>,
    cancel_payment_event_stream: Arc<Mutex<CancellationToken>>,
}

struct ActivePaymentEventStream {
    inner: Pin<Box<dyn Stream<Item = cdk_common::payment::Event> + Send>>,
    active_flag: Arc<AtomicBool>,
}

impl ActivePaymentEventStream {
    fn new(
        inner: Pin<Box<dyn Stream<Item = cdk_common::payment::Event> + Send>>,
        active_flag: Arc<AtomicBool>,
    ) -> Self {
        Self { inner, active_flag }
    }
}

impl Drop for ActivePaymentEventStream {
    fn drop(&mut self) {
        self.active_flag.store(false, Ordering::SeqCst);
        tracing::info!("Payment event stream inactive");
    }
}

impl Stream for ActivePaymentEventStream {
    type Item = cdk_common::payment::Event;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        this.inner.as_mut().poll_next(cx)
    }
}

impl std::fmt::Debug for PaymentProcessorClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaymentProcessorClient")
            .finish_non_exhaustive()
    }
}

impl PaymentProcessorClient {
    /// Connect to a payment processor.
    ///
    /// When `tls_dir` is provided, it must contain `ca.pem`, `client.pem`, and
    /// `client.key`. The CA certificate authenticates the server, while the
    /// client certificate and key authenticate this client to the server.
    pub async fn new(addr: &str, port: u16, tls_dir: Option<PathBuf>) -> anyhow::Result<Self> {
        let scheme = if tls_dir.is_some() { "https" } else { "http" };
        let endpoint = format!("{scheme}://{addr}:{port}");

        let channel = if let Some(tls_dir) = tls_dir {
            let tls = load_mtls_config(&tls_dir)?;
            Channel::from_shared(endpoint)?
                .tls_config(tls)?
                .connect()
                .await?
        } else {
            // No TLS directory, skip TLS configuration
            Channel::from_shared(endpoint)?.connect().await?
        };

        let interceptor = VersionInterceptor::new(
            VERSION_HEADER,
            cdk_common::PAYMENT_PROCESSOR_PROTOCOL_VERSION,
        );
        let client = CdkPaymentProcessorClient::with_interceptor(channel, interceptor);

        Ok(Self {
            inner: client,
            payment_event_stream_is_active: Arc::new(AtomicBool::new(false)),
            cancel_payment_event_stream: Arc::new(Mutex::new(CancellationToken::new())),
        })
    }
}

fn load_mtls_config(tls_dir: &Path) -> anyhow::Result<ClientTlsConfig> {
    let ca_pem_path = tls_dir.join("ca.pem");
    let client_pem_path = tls_dir.join("client.pem");
    let client_key_path = tls_dir.join("client.key");

    let server_root_ca_cert = std::fs::read(&ca_pem_path)
        .with_context(|| format!("failed to read CA certificate `{}`", ca_pem_path.display()))?;
    let client_cert = std::fs::read(&client_pem_path).with_context(|| {
        format!(
            "failed to read client certificate `{}`",
            client_pem_path.display()
        )
    })?;
    let client_key = std::fs::read(&client_key_path).with_context(|| {
        format!(
            "failed to read client private key `{}`",
            client_key_path.display()
        )
    })?;

    Ok(ClientTlsConfig::new()
        .ca_certificate(Certificate::from_pem(server_root_ca_cert))
        .identity(Identity::from_pem(client_cert, client_key)))
}

#[async_trait]
impl MintPayment for PaymentProcessorClient {
    type Err = cdk_common::payment::Error;

    async fn get_settings(&self) -> Result<cdk_common::payment::SettingsResponse, Self::Err> {
        let mut inner = self.inner.clone();
        let response = inner
            .get_settings(Request::new(EmptyRequest {}))
            .await
            .map_err(|err| {
                tracing::error!("Could not get settings: {}", err);
                cdk_common::payment::Error::Custom(err.to_string())
            })?;

        let settings = response.into_inner();

        Ok(cdk_common::payment::SettingsResponse {
            unit: settings.unit,
            network: settings.network.map(Network::from),
            simulated: settings.simulated,
            bolt11: settings
                .bolt11
                .map(|b| cdk_common::payment::Bolt11Settings {
                    mpp: b.mpp,
                    amountless: b.amountless,
                    invoice_description: b.invoice_description,
                }),
            bolt12: settings
                .bolt12
                .map(|b| cdk_common::payment::Bolt12Settings {
                    amountless: b.amountless,
                    invoice_description: b.invoice_description,
                }),
            onchain: settings
                .onchain
                .map(|o| cdk_common::payment::OnchainSettings {
                    confirmations: o.confirmations,
                    min_receive_amount_sat: o.min_receive_amount_sat,
                    min_send_amount_sat: o.min_send_amount_sat,
                }),
            custom: settings.custom,
        })
    }

    /// Create a new invoice
    async fn create_incoming_payment_request(
        &self,
        options: CdkIncomingPaymentOptions,
    ) -> Result<CreateIncomingPaymentResponse, Self::Err> {
        let mut inner = self.inner.clone();

        let proto_options = match options {
            CdkIncomingPaymentOptions::Custom(opts) => IncomingPaymentOptions {
                options: Some(super::incoming_payment_options::Options::Custom(
                    super::CustomIncomingPaymentOptions {
                        description: opts.description,
                        amount: opts.amount.map(Into::into),
                        unix_expiry: opts.unix_expiry,
                        extra_json: opts.extra_json,
                        quote_id: opts.quote_id.to_string(),
                        pubkey: opts.pubkey.map(|p| p.to_hex()),
                    },
                )),
            },
            CdkIncomingPaymentOptions::Bolt11(opts) => IncomingPaymentOptions {
                options: Some(super::incoming_payment_options::Options::Bolt11(
                    super::Bolt11IncomingPaymentOptions {
                        description: opts.description,
                        amount: Some(opts.amount.into()),
                        unix_expiry: opts.unix_expiry,
                    },
                )),
            },
            CdkIncomingPaymentOptions::Bolt12(opts) => IncomingPaymentOptions {
                options: Some(super::incoming_payment_options::Options::Bolt12(
                    super::Bolt12IncomingPaymentOptions {
                        description: opts.description,
                        amount: opts.amount.map(Into::into),
                        unix_expiry: opts.unix_expiry,
                    },
                )),
            },
            CdkIncomingPaymentOptions::Onchain(opts) => IncomingPaymentOptions {
                options: Some(super::incoming_payment_options::Options::Onchain(
                    super::OnchainIncomingPaymentOptions {
                        quote_id: opts.quote_id.to_string(),
                    },
                )),
            },
        };

        let response = inner
            .create_payment(Request::new(CreatePaymentRequest {
                options: Some(proto_options),
            }))
            .await
            .map_err(|err| {
                tracing::error!("Could not create payment request: {}", err);
                cdk_common::payment::Error::Custom(err.to_string())
            })?;

        let response = response.into_inner();

        Ok(response.try_into().map_err(|_| {
            cdk_common::payment::Error::Anyhow(anyhow!("Could not create create payment response"))
        })?)
    }

    async fn get_payment_quote(
        &self,
        unit: &cdk_common::CurrencyUnit,
        options: cdk_common::payment::OutgoingPaymentOptions,
    ) -> Result<CdkPaymentQuoteResponse, Self::Err> {
        let mut inner = self.inner.clone();

        let request_type = match &options {
            cdk_common::payment::OutgoingPaymentOptions::Custom(_) => {
                OutgoingPaymentRequestType::Custom
            }
            cdk_common::payment::OutgoingPaymentOptions::Bolt11(_) => {
                OutgoingPaymentRequestType::Bolt11Invoice
            }
            cdk_common::payment::OutgoingPaymentOptions::Bolt12(_) => {
                OutgoingPaymentRequestType::Bolt12Offer
            }
            cdk_common::payment::OutgoingPaymentOptions::Onchain(_) => {
                OutgoingPaymentRequestType::Onchain
            }
        };

        let proto_request = match &options {
            cdk_common::payment::OutgoingPaymentOptions::Custom(opts) => opts.request.to_string(),
            cdk_common::payment::OutgoingPaymentOptions::Bolt11(opts) => opts.bolt11.to_string(),
            cdk_common::payment::OutgoingPaymentOptions::Bolt12(opts) => opts.offer.to_string(),
            cdk_common::payment::OutgoingPaymentOptions::Onchain(opts) => opts.address.clone(),
        };

        let proto_options = match &options {
            cdk_common::payment::OutgoingPaymentOptions::Custom(opts) => opts.melt_options,
            cdk_common::payment::OutgoingPaymentOptions::Bolt11(opts) => opts.melt_options,
            cdk_common::payment::OutgoingPaymentOptions::Bolt12(opts) => opts.melt_options,
            cdk_common::payment::OutgoingPaymentOptions::Onchain(_) => None,
        };

        let onchain_options = match &options {
            cdk_common::payment::OutgoingPaymentOptions::Onchain(opts) => {
                Some(super::OnchainOutgoingPaymentOptions {
                    address: opts.address.clone(),
                    amount: Some(opts.amount.clone().into()),
                    max_fee_amount: opts.max_fee_amount.clone().into_proto(),
                    quote_id: opts.quote_id.to_string(),
                    fee_index: opts.fee_index,
                    metadata: opts.metadata.clone(),
                })
            }
            _ => None,
        };

        let extra_json = match &options {
            cdk_common::payment::OutgoingPaymentOptions::Custom(opts) => opts.extra_json.clone(),
            _ => None,
        };

        let amount = match &options {
            cdk_common::payment::OutgoingPaymentOptions::Custom(opts) => {
                opts.amount.clone().into_proto()
            }
            _ => None,
        };

        let quote_id = match &options {
            cdk_common::payment::OutgoingPaymentOptions::Custom(opts) => opts.quote_id.to_string(),
            cdk_common::payment::OutgoingPaymentOptions::Bolt11(opts) => opts.quote_id.to_string(),
            cdk_common::payment::OutgoingPaymentOptions::Bolt12(opts) => opts.quote_id.to_string(),
            cdk_common::payment::OutgoingPaymentOptions::Onchain(opts) => opts.quote_id.to_string(),
        };

        let response = inner
            .get_payment_quote(Request::new(PaymentQuoteRequest {
                request: proto_request,
                unit: unit.to_string(),
                options: proto_options.map(Into::into),
                request_type: request_type.into(),
                extra_json,
                quote_id,
                onchain_options,
                amount,
            }))
            .await
            .map_err(|err| {
                tracing::error!("Could not get payment quote: {}", err);
                cdk_common::payment::Error::Custom(err.to_string())
            })?;

        let response = response.into_inner();

        Ok(response.try_into().map_err(|_| {
            cdk_common::payment::Error::Custom(
                "Failed to convert payment quote response".to_string(),
            )
        })?)
    }

    async fn make_payment(
        &self,
        unit: &cdk_common::CurrencyUnit,
        options: cdk_common::payment::OutgoingPaymentOptions,
    ) -> Result<CdkMakePaymentResponse, Self::Err> {
        let mut inner = self.inner.clone();
        let payment_options = match options {
            cdk_common::payment::OutgoingPaymentOptions::Custom(opts) => {
                super::OutgoingPaymentVariant {
                    options: Some(super::outgoing_payment_variant::Options::Custom(
                        super::CustomOutgoingPaymentOptions {
                            offer: opts.request.to_string(),
                            amount: opts.amount.map(Into::into),
                            max_fee_amount: opts.max_fee_amount.into_proto(),
                            timeout_secs: opts.timeout_secs,
                            melt_options: opts.melt_options.map(Into::into),
                            extra_json: opts.extra_json.clone(),
                            quote_id: opts.quote_id.to_string(),
                        },
                    )),
                }
            }
            cdk_common::payment::OutgoingPaymentOptions::Bolt11(opts) => {
                super::OutgoingPaymentVariant {
                    options: Some(super::outgoing_payment_variant::Options::Bolt11(
                        super::Bolt11OutgoingPaymentOptions {
                            bolt11: opts.bolt11.to_string(),
                            max_fee_amount: opts.max_fee_amount.into_proto(),
                            timeout_secs: opts.timeout_secs,
                            melt_options: opts.melt_options.map(Into::into),
                            quote_id: opts.quote_id.to_string(),
                        },
                    )),
                }
            }
            cdk_common::payment::OutgoingPaymentOptions::Bolt12(opts) => {
                super::OutgoingPaymentVariant {
                    options: Some(super::outgoing_payment_variant::Options::Bolt12(
                        super::Bolt12OutgoingPaymentOptions {
                            offer: opts.offer.to_string(),
                            max_fee_amount: opts.max_fee_amount.into_proto(),
                            timeout_secs: opts.timeout_secs,
                            melt_options: opts.melt_options.map(Into::into),
                            quote_id: opts.quote_id.to_string(),
                        },
                    )),
                }
            }
            cdk_common::payment::OutgoingPaymentOptions::Onchain(opts) => {
                super::OutgoingPaymentVariant {
                    options: Some(super::outgoing_payment_variant::Options::Onchain(
                        super::OnchainOutgoingPaymentOptions {
                            address: opts.address.clone(),
                            amount: Some(opts.amount.into()),
                            max_fee_amount: opts.max_fee_amount.into_proto(),
                            quote_id: opts.quote_id.to_string(),
                            fee_index: opts.fee_index,
                            metadata: opts.metadata.clone(),
                        },
                    )),
                }
            }
        };

        let response = inner
            .make_payment(Request::new(MakePaymentRequest {
                payment_options: Some(payment_options),
                partial_amount: None,
                max_fee_amount: None,
                unit: unit.to_string(),
            }))
            .await
            .map_err(|err| {
                tracing::error!("Could not pay payment request: {}", err);

                if err.message().contains("already paid") {
                    cdk_common::payment::Error::InvoiceAlreadyPaid
                } else if err.message().contains("pending") {
                    cdk_common::payment::Error::InvoicePaymentPending
                } else {
                    cdk_common::payment::Error::Custom(err.to_string())
                }
            })?;

        let response = response.into_inner();

        Ok(response.try_into().map_err(|_err| {
            cdk_common::payment::Error::Anyhow(anyhow!("could not make payment"))
        })?)
    }

    #[instrument(skip_all)]
    async fn wait_payment_event(
        &self,
    ) -> Result<Pin<Box<dyn Stream<Item = cdk_common::payment::Event> + Send>>, Self::Err> {
        tracing::debug!("Client waiting for payment");
        let mut inner = self.inner.clone();
        let stream = inner
            .wait_payment_event(Request::new(EmptyRequest {}))
            .await
            .map_err(|err| {
                self.payment_event_stream_is_active
                    .store(false, Ordering::SeqCst);
                tracing::error!("Could not open payment event stream: {}", err);
                cdk_common::payment::Error::Custom(err.to_string())
            })?
            .into_inner();

        self.payment_event_stream_is_active
            .store(true, Ordering::SeqCst);

        let cancel_token = self.cancel_payment_event_stream.lock().await.clone();
        let cancel_fut = cancel_token.cancelled_owned();
        let active_flag = self.payment_event_stream_is_active.clone();

        let transformed_stream = stream.take_until(cancel_fut).filter_map(|item| async {
            match item {
                Ok(value) => match value.try_into() {
                    Ok(payment_event) => Some(payment_event),
                    Err(e) => {
                        tracing::error!("Error converting payment event: {}", e);
                        None
                    }
                },
                Err(e) => {
                    tracing::error!("Error in payment event stream: {}", e);
                    None
                }
            }
        });

        Ok(Box::pin(ActivePaymentEventStream::new(
            Box::pin(transformed_stream),
            active_flag,
        )))
    }

    /// Is payment event stream active
    fn is_payment_event_stream_active(&self) -> bool {
        self.payment_event_stream_is_active.load(Ordering::SeqCst)
    }

    /// Cancel payment event stream
    fn cancel_payment_event_stream(&self) {
        let cancel_payment_event_stream = Arc::clone(&self.cancel_payment_event_stream);

        tokio::spawn(async move {
            let mut cancel_token = cancel_payment_event_stream.lock().await;
            cancel_token.cancel();
            *cancel_token = CancellationToken::new();
        });
    }

    async fn check_incoming_payment_status(
        &self,
        payment_identifier: &cdk_common::payment::PaymentIdentifier,
    ) -> Result<Vec<WaitPaymentResponse>, Self::Err> {
        let mut inner = self.inner.clone();
        let response = inner
            .check_incoming_payment(Request::new(CheckIncomingPaymentRequest {
                request_identifier: Some(payment_identifier.clone().into()),
            }))
            .await
            .map_err(|err| {
                tracing::error!("Could not check incoming payment: {}", err);
                cdk_common::payment::Error::Custom(err.to_string())
            })?;

        let check_incoming = response.into_inner();
        check_incoming
            .payments
            .into_iter()
            .map(|resp| resp.try_into().map_err(Self::Err::from))
            .collect()
    }

    async fn check_outgoing_payment(
        &self,
        payment_identifier: &cdk_common::payment::PaymentIdentifier,
    ) -> Result<CdkMakePaymentResponse, Self::Err> {
        let mut inner = self.inner.clone();
        let response = inner
            .check_outgoing_payment(Request::new(CheckOutgoingPaymentRequest {
                request_identifier: Some(payment_identifier.clone().into()),
            }))
            .await
            .map_err(|err| {
                tracing::error!("Could not check outgoing payment: {}", err);
                cdk_common::payment::Error::Custom(err.to_string())
            })?;

        let check_outgoing = response.into_inner();

        Ok(check_outgoing
            .try_into()
            .map_err(|_| cdk_common::payment::Error::UnknownPaymentState)?)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::load_mtls_config;

    static NEXT_TEST_DIRECTORY: AtomicU64 = AtomicU64::new(0);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let sequence = NEXT_TEST_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "cdk-payment-processor-mtls-{}-{sequence}",
                std::process::id()
            ));
            fs::create_dir(&path).expect("create mTLS test directory");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn configured_tls_requires_ca_and_client_identity() {
        let tls_dir = TestDirectory::new();

        let error = load_mtls_config(tls_dir.path()).expect_err("missing CA should fail");
        assert!(error.to_string().contains("failed to read CA certificate"));

        fs::write(tls_dir.path().join("ca.pem"), "test CA").expect("write test CA");
        let error =
            load_mtls_config(tls_dir.path()).expect_err("missing client certificate should fail");
        assert!(error
            .to_string()
            .contains("failed to read client certificate"));

        fs::write(tls_dir.path().join("client.pem"), "test client certificate")
            .expect("write test client certificate");
        let error =
            load_mtls_config(tls_dir.path()).expect_err("missing client private key should fail");
        assert!(error
            .to_string()
            .contains("failed to read client private key"));

        fs::write(tls_dir.path().join("client.key"), "test client key")
            .expect("write test client key");
        load_mtls_config(tls_dir.path()).expect("complete mTLS configuration should load");
    }
}
