use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cdk_common::mint::MeltQuote;
use cdk_common::nut00::KnownMethod;
use cdk_common::nuts::{CurrencyUnit, MeltQuoteState, Proofs};
use cdk_common::payment::{
    self, CreateIncomingPaymentResponse, Event, IncomingPaymentOptions, MakePaymentResponse,
    MintPayment, OutgoingPaymentOptions, PaymentIdentifier, PaymentQuoteResponse, SettingsResponse,
    WaitPaymentResponse,
};
use cdk_common::{Amount, MeltQuoteBolt11Request, PaymentMethod, ProofsMethods};
use cdk_fake_wallet::{create_fake_invoice, FakeInvoiceDescription, FakeWallet};
use futures::Stream;

use crate::mint::{Mint, MintBuilder, MintMeltLimits};
use crate::test_helpers::mint::mint_test_proofs;
use crate::types::{FeeReserve, QuoteTTL};
use crate::Error;

struct NoEventPendingBackend {
    inner: FakeWallet,
    status_checks: AtomicUsize,
    settle_after_checks: usize,
    dispatch_status: MeltQuoteState,
    final_status: Option<MeltQuoteState>,
    strip_quote_lookup_id: bool,
    amount_mismatch_dispatch_error: bool,
    stall_status_checks: AtomicBool,
    /// While set, `make_payment` never returns.
    stall_dispatch: AtomicBool,
    stall_stop: AtomicBool,
    release_stop: tokio::sync::Notify,
    /// Notified when a `make_payment` call has been received.
    dispatch_reached: tokio::sync::Notify,
    spent_msat: Option<u64>,
}

impl NoEventPendingBackend {
    fn new(settle_after_checks: usize, final_status: Option<MeltQuoteState>) -> Self {
        let fee_reserve = FeeReserve {
            min_fee_reserve: 1.into(),
            percent_fee_reserve: 1.0,
        };

        Self {
            inner: FakeWallet::new(
                fee_reserve,
                HashMap::default(),
                HashSet::default(),
                2,
                CurrencyUnit::Sat,
            ),
            status_checks: AtomicUsize::new(0),
            settle_after_checks,
            dispatch_status: MeltQuoteState::Pending,
            final_status,
            strip_quote_lookup_id: false,
            amount_mismatch_dispatch_error: false,
            stall_status_checks: AtomicBool::new(false),
            stall_dispatch: AtomicBool::new(false),
            stall_stop: AtomicBool::new(false),
            release_stop: tokio::sync::Notify::new(),
            dispatch_reached: tokio::sync::Notify::new(),
            spent_msat: None,
        }
    }

    /// Simulates backends (e.g. bolt12) that cannot provide a lookup id at
    /// quote creation because no invoice exists until `make_payment`.
    fn with_stripped_quote_lookup_id(mut self) -> Self {
        self.strip_quote_lookup_id = true;
        self
    }

    fn with_dispatch_status(mut self, dispatch_status: MeltQuoteState) -> Self {
        self.dispatch_status = dispatch_status;
        self
    }

    fn with_amount_mismatch_dispatch_error(mut self) -> Self {
        self.amount_mismatch_dispatch_error = true;
        self
    }
}

#[async_trait]
impl MintPayment for NoEventPendingBackend {
    type Err = payment::Error;

    async fn stop(&self) -> Result<(), Self::Err> {
        if self.stall_stop.swap(false, Ordering::SeqCst) {
            self.release_stop.notified().await;
        }
        Ok(())
    }

    async fn get_settings(&self) -> Result<SettingsResponse, Self::Err> {
        self.inner.get_settings().await
    }

    async fn create_incoming_payment_request(
        &self,
        options: IncomingPaymentOptions,
    ) -> Result<CreateIncomingPaymentResponse, Self::Err> {
        self.inner.create_incoming_payment_request(options).await
    }

    async fn get_payment_quote(
        &self,
        unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<PaymentQuoteResponse, Self::Err> {
        let mut response = self.inner.get_payment_quote(unit, options).await?;
        if self.strip_quote_lookup_id {
            response.request_lookup_id = None;
        }
        Ok(response)
    }

    async fn make_payment(
        &self,
        unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<MakePaymentResponse, Self::Err> {
        if self.amount_mismatch_dispatch_error {
            return Err(payment::Error::AmountMismatch);
        }

        self.dispatch_reached.notify_one();
        if self.stall_dispatch.load(Ordering::SeqCst) {
            return futures::future::pending().await;
        }

        let mut response = self.inner.make_payment(unit, options).await?;
        response.status = self.dispatch_status;
        if let Some(spent_msat) = self.spent_msat {
            response.total_spent = Amount::new(spent_msat, CurrencyUnit::Msat);
        }
        if self.dispatch_status != MeltQuoteState::Paid {
            response.payment_proof = None;
            response.total_spent = Amount::new(0, CurrencyUnit::Sat);
        }
        Ok(response)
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
        payment_identifier: &PaymentIdentifier,
    ) -> Result<Vec<WaitPaymentResponse>, Self::Err> {
        self.inner
            .check_incoming_payment_status(payment_identifier)
            .await
    }

    async fn check_outgoing_payment(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<MakePaymentResponse, Self::Err> {
        if self.stall_status_checks.load(Ordering::SeqCst) {
            return futures::future::pending().await;
        }
        let mut response = self
            .inner
            .check_outgoing_payment(payment_identifier)
            .await?;
        let attempts = self.status_checks.fetch_add(1, Ordering::SeqCst) + 1;
        if attempts < self.settle_after_checks {
            response.status = MeltQuoteState::Pending;
            response.payment_proof = None;
            response.total_spent = Amount::new(0, CurrencyUnit::Sat);
            return Ok(response);
        }

        let Some(final_status) = self.final_status else {
            response.status = MeltQuoteState::Pending;
            response.payment_proof = None;
            response.total_spent = Amount::new(0, CurrencyUnit::Sat);
            return Ok(response);
        };

        response.status = final_status;
        if let Some(spent_msat) = self.spent_msat {
            response.total_spent = Amount::new(spent_msat, CurrencyUnit::Msat);
        }
        if final_status != MeltQuoteState::Paid {
            response.payment_proof = None;
            response.total_spent = Amount::new(0, CurrencyUnit::Sat);
        }
        Ok(response)
    }
}

async fn create_pending_test_mint(
    backend: Arc<dyn MintPayment<Err = payment::Error> + Send + Sync>,
) -> Result<Arc<Mint>, Error> {
    let db = Arc::new(cdk_sqlite::mint::memory::empty().await?);
    build_pending_test_mint(db, backend).await
}

async fn build_pending_test_mint<DB>(
    db: Arc<DB>,
    backend: Arc<dyn MintPayment<Err = payment::Error> + Send + Sync>,
) -> Result<Arc<Mint>, Error>
where
    DB: cdk_common::database::MintDatabase<cdk_common::database::Error>
        + cdk_common::database::MintKeysDatabase<Err = cdk_common::database::Error>
        + Send
        + Sync
        + 'static,
{
    let mut mint_builder = MintBuilder::new(db.clone());

    mint_builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::Known(KnownMethod::Bolt11),
            MintMeltLimits::new(1, 10_000),
            backend,
        )
        .await?;

    let mnemonic = bip39::Mnemonic::generate(12).map_err(|e| Error::Custom(e.to_string()))?;
    let mint = mint_builder
        .with_name("test mint".to_string())
        .with_description("test mint for async melt tests".to_string())
        .with_urls(vec!["https://test-mint".to_string()])
        .build_with_seed(db.clone(), &mnemonic.to_seed_normalized(""))
        .await?;

    mint.set_quote_ttl(QuoteTTL::new(10000, 10000)).await?;
    mint.start().await?;

    Ok(mint)
}

async fn create_test_melt_quote(mint: &Mint, amount: Amount) -> MeltQuote {
    let fake_description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Paid,
        check_payment_state: MeltQuoteState::Paid,
        pay_err: false,
        check_err: false,
    };

    let amount_msats: u64 = amount.into();
    let invoice = create_fake_invoice(
        amount_msats,
        serde_json::to_string(&fake_description).expect("fake invoice description"),
    );

    let quote_response = mint
        .get_melt_quote(cdk_common::melt::MeltQuoteRequest::Bolt11(
            MeltQuoteBolt11Request {
                request: invoice,
                unit: CurrencyUnit::Sat,
                options: None,
            },
        ))
        .await
        .expect("melt quote created");

    mint.localstore()
        .get_melt_quote(quote_response.quote().expect("single-quote method"))
        .await
        .expect("db read")
        .expect("quote exists")
}

fn create_test_melt_request(
    proofs: &Proofs,
    quote: &MeltQuote,
) -> cdk_common::nuts::MeltRequest<cdk_common::QuoteId> {
    cdk_common::nuts::MeltRequest::new(quote.id.clone(), proofs.clone(), None)
}

/// A terminal status poll is an authoritative outcome by backend contract:
/// the acknowledged pending melt is rolled back and the user can reclaim
/// their proofs.
#[tokio::test]
async fn acknowledged_pending_dispatch_rolls_back_after_terminal_poll() {
    let backend: Arc<dyn MintPayment<Err = payment::Error> + Send + Sync> =
        Arc::new(NoEventPendingBackend::new(1, Some(MeltQuoteState::Unpaid)));
    let mint = create_pending_test_mint(backend).await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let pending = mint.melt(&melt_request).await.unwrap();
    let checked = mint.check_melt_quote(&quote.id, None).await.unwrap();
    assert_eq!(checked.state(), MeltQuoteState::Unpaid);
    drop(pending);

    let stored_quote = mint
        .localstore()
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_quote.state, MeltQuoteState::Unpaid);
    let proof_states = mint
        .localstore()
        .get_proofs_states(&input_ys)
        .await
        .unwrap();
    assert!(proof_states.iter().all(Option::is_none));
    let saga = mint
        .localstore()
        .get_melt_saga_by_quote_id(&quote.id)
        .await
        .unwrap();
    assert!(saga.is_none());
}

#[tokio::test]
async fn paid_response_with_wrong_unit_preserves_paid_handoff() {
    let mut backend = NoEventPendingBackend::new(1, Some(MeltQuoteState::Paid))
        .with_dispatch_status(MeltQuoteState::Paid);
    backend.spent_msat = Some(9_000_001);
    let mint = create_pending_test_mint(Arc::new(backend)).await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let request = create_test_melt_request(&proofs, &quote);

    let pending = mint.melt(&request).await.unwrap();
    assert!(matches!(pending.await, Err(Error::UnitMismatch)));
    let saga = mint
        .localstore()
        .get_melt_saga_by_quote_id(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        saga.state,
        cdk_common::mint::SagaStateEnum::Melt(cdk_common::mint::MeltSagaState::Finalizing)
    );
    assert_eq!(
        saga.finalization_data.unwrap().total_spent,
        Amount::new(9_000_001, CurrencyUnit::Msat)
    );
    let states = mint
        .localstore()
        .get_proofs_states(&input_ys)
        .await
        .unwrap();
    assert!(states
        .iter()
        .all(|state| *state == Some(cdk_common::State::Pending)));

    // Recovery may convert the preserved backend amount, but must never refund
    // proofs for a payment whose synchronous response was already paid.
    let checked = mint.check_melt_quote(&quote.id, None).await.unwrap();
    assert_eq!(checked.state(), MeltQuoteState::Paid);
    let states = mint
        .localstore()
        .get_proofs_states(&input_ys)
        .await
        .unwrap();
    assert!(states
        .iter()
        .all(|state| *state == Some(cdk_common::State::Spent)));
}

#[tokio::test]
async fn status_check_rounds_msat_spend_up_before_signing_change() {
    let mut backend = NoEventPendingBackend::new(2, Some(MeltQuoteState::Paid));
    backend.spent_msat = Some(9_000_001);
    let mint = create_pending_test_mint(Arc::new(backend)).await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let (outputs, _) =
        crate::test_helpers::mint::create_test_blinded_messages(&mint, Amount::from(1_023))
            .await
            .unwrap();
    let request = cdk_common::nuts::MeltRequest::new(quote.id.clone(), proofs, Some(outputs));

    let pending = mint.melt(&request).await.unwrap();
    let checked = mint.check_melt_quote(&quote.id, None).await.unwrap();
    assert_eq!(checked.state(), MeltQuoteState::Paid);
    let response = pending.await.unwrap();
    let change = response.change().expect("payment should leave change");
    assert_eq!(
        Amount::try_sum(change.iter().map(|sig| sig.amount)).unwrap(),
        Amount::from(999)
    );
}

#[tokio::test]
async fn pending_melt_completes_via_explicit_status_check_without_notification() {
    let backend: Arc<dyn MintPayment<Err = payment::Error> + Send + Sync> =
        Arc::new(NoEventPendingBackend::new(2, Some(MeltQuoteState::Paid)));
    let mint = create_pending_test_mint(backend).await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let pending = mint.melt(&melt_request).await.unwrap();
    let checked = mint.check_melt_quote(&quote.id, None).await.unwrap();
    assert_eq!(checked.state(), MeltQuoteState::Paid);

    let response = pending.await.unwrap();

    assert_eq!(response.state(), MeltQuoteState::Paid);

    let stored_quote = mint
        .localstore()
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_quote.state, MeltQuoteState::Paid);
}

/// An `Unknown` status poll is not an authoritative outcome (e.g. CLN
/// reports it whenever a payment may still settle), so the acknowledged
/// pending melt must stay reserved for a later authoritative signal.
#[tokio::test]
async fn unknown_status_poll_keeps_pending_melt_reserved() {
    let backend: Arc<dyn MintPayment<Err = payment::Error> + Send + Sync> =
        Arc::new(NoEventPendingBackend::new(2, Some(MeltQuoteState::Unknown)));
    let mint = create_pending_test_mint(backend).await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let pending = mint.melt(&melt_request).await.unwrap();
    let checked = mint.check_melt_quote(&quote.id, None).await.unwrap();
    assert_eq!(checked.state(), MeltQuoteState::Pending);
    drop(pending);

    let stored_quote = mint
        .localstore()
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_quote.state, MeltQuoteState::Pending);

    let proof_states = mint
        .localstore()
        .get_proofs_states(&input_ys)
        .await
        .unwrap();
    assert!(proof_states
        .iter()
        .all(|state| *state == Some(cdk_common::State::Pending)));

    let saga = mint
        .localstore()
        .get_melt_saga_by_quote_id(&quote.id)
        .await
        .unwrap();
    assert_eq!(
        saga.expect("an indeterminate poll must preserve the recovery saga")
            .state,
        cdk_common::mint::SagaStateEnum::Melt(cdk_common::mint::MeltSagaState::PaymentPending)
    );
}

#[tokio::test]
async fn payment_error_that_looks_local_preserves_uncertain_dispatch() {
    let backend: Arc<dyn MintPayment<Err = payment::Error> + Send + Sync> = Arc::new(
        NoEventPendingBackend::new(usize::MAX, None).with_amount_mismatch_dispatch_error(),
    );
    let mint = create_pending_test_mint(backend).await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    // Even an error that resembles local validation can be returned after a
    // backend crossed its dispatch boundary. A follow-up Pending read proves
    // that the backend can identify the in-flight attempt.
    let pending = mint.melt(&melt_request).await.unwrap();
    assert_eq!(pending.pending_response().state(), MeltQuoteState::Pending);
    let pending_saga = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let saga = mint
                .localstore()
                .get_melt_saga_by_quote_id(&quote.id)
                .await
                .unwrap()
                .expect("ambiguous payment should remain recoverable");
            if saga.state
                == cdk_common::mint::SagaStateEnum::Melt(
                    cdk_common::mint::MeltSagaState::PaymentPending,
                )
            {
                break saga;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("ambiguous payment should reach its durable pending handoff");
    drop(pending);

    assert_eq!(
        mint.localstore()
            .get_melt_quote(&quote.id)
            .await
            .unwrap()
            .expect("quote exists")
            .state,
        MeltQuoteState::Pending
    );
    let states = mint
        .localstore()
        .get_proofs_states(&input_ys)
        .await
        .unwrap();
    assert!(states
        .iter()
        .all(|state| *state == Some(cdk_common::State::Pending)));
    assert_eq!(
        pending_saga.state,
        cdk_common::mint::SagaStateEnum::Melt(cdk_common::mint::MeltSagaState::PaymentPending)
    );
}

#[tokio::test]
async fn authoritative_failed_response_survives_unknown_recheck() {
    let backend: Arc<dyn MintPayment<Err = payment::Error> + Send + Sync> = Arc::new(
        NoEventPendingBackend::new(1, Some(MeltQuoteState::Unknown))
            .with_dispatch_status(MeltQuoteState::Failed),
    );
    let mint = create_pending_test_mint(backend).await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let pending = mint.melt(&melt_request).await.unwrap();
    let err = pending
        .await
        .expect_err("authoritative failed response should compensate the melt");
    assert!(matches!(err, Error::PaymentFailed));
    assert_eq!(
        mint.localstore()
            .get_melt_quote(&quote.id)
            .await
            .unwrap()
            .expect("quote exists")
            .state,
        MeltQuoteState::Unpaid
    );
    let states = mint
        .localstore()
        .get_proofs_states(&input_ys)
        .await
        .unwrap();
    assert!(states.iter().all(Option::is_none));
    assert!(mint
        .localstore()
        .get_melt_saga_by_quote_id(&quote.id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn pending_melt_wait_resolves_via_external_successful_event() {
    // Backend stays Pending forever on both pay and check; only the external
    // event delivered via handle_successful_melt_payment_event should resolve
    // the wait loop.
    let backend: Arc<dyn MintPayment<Err = payment::Error> + Send + Sync> =
        Arc::new(NoEventPendingBackend::new(usize::MAX, None));
    let mint = create_pending_test_mint(backend).await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let pending = mint.melt(&melt_request).await.unwrap();

    // Simulate an async event arriving while the wait loop is running.
    let event_mint = Arc::clone(&mint);
    let event_localstore = mint.localstore();
    let event_pubsub = mint.pubsub_manager();
    let event_quote_id = quote.id.clone();
    let total_spent = quote.amount();
    let lookup_id = PaymentIdentifier::CustomId(quote.id.to_string());
    let event_task = tokio::spawn(async move {
        // Small delay so the wait loop is actually waiting when the event arrives.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let payment_result = MakePaymentResponse {
            payment_lookup_id: lookup_id,
            payment_proof: Some("external_event_preimage".to_string()),
            status: MeltQuoteState::Paid,
            total_spent,
        };
        Mint::handle_successful_melt_payment_event(
            &event_mint,
            &event_localstore,
            &event_pubsub,
            &event_quote_id,
            payment_result,
        )
        .await
    });

    let response = pending.await.unwrap();
    event_task.await.unwrap().unwrap();

    assert_eq!(response.state(), MeltQuoteState::Paid);

    let stored_quote = mint
        .localstore()
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_quote.state, MeltQuoteState::Paid);

    // Saga must be deleted exactly once — racing paths should not leave it orphaned
    // nor double-process.
    let sagas = mint
        .localstore()
        .get_incomplete_sagas(cdk_common::mint::OperationKind::Melt)
        .await
        .unwrap();
    assert!(
        sagas.is_empty(),
        "saga should be deleted after successful finalization"
    );
}

#[tokio::test]
async fn pending_melt_wait_times_out_without_settled_progress() {
    let backend: Arc<dyn MintPayment<Err = payment::Error> + Send + Sync> =
        Arc::new(NoEventPendingBackend::new(usize::MAX, None));
    let mint = create_pending_test_mint(backend).await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let pending = mint.melt(&melt_request).await.unwrap();
    assert_eq!(pending.pending_response().state(), MeltQuoteState::Pending);

    let err = pending.await.unwrap_err();
    assert!(matches!(err, Error::PendingMeltTimeout { .. }));

    let stored_quote = mint
        .localstore()
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_quote.state, MeltQuoteState::Pending);

    let saga = mint
        .localstore()
        .get_melt_saga_by_quote_id(&quote.id)
        .await
        .unwrap();
    assert!(
        saga.is_some(),
        "pending melt should remain recoverable after timeout"
    );
}

#[tokio::test]
async fn pending_melt_persists_payment_lookup_id_when_quote_has_none() {
    // Simulates the bolt12 situation: no lookup id exists at quote creation,
    // so the quote is persisted with request_lookup_id: None. When the payment
    // parks as Pending, the saga must persist the lookup id returned by
    // make_payment — it is the only durable handle to the in-flight payment
    // for the pending wait loop and startup recovery.
    let backend: Arc<dyn MintPayment<Err = payment::Error> + Send + Sync> =
        Arc::new(NoEventPendingBackend::new(usize::MAX, None).with_stripped_quote_lookup_id());
    let mint = create_pending_test_mint(backend).await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    assert!(
        quote.request_lookup_id.is_none(),
        "test premise: quote persisted without a lookup id"
    );
    let melt_request = create_test_melt_request(&proofs, &quote);

    let pending = mint.melt(&melt_request).await.unwrap();
    let err = pending.await.unwrap_err();
    assert!(matches!(err, Error::PendingMeltTimeout { .. }));

    let expected_lookup_id = match &quote.request {
        cdk_common::mint::MeltPaymentRequest::Bolt11 { bolt11 } => {
            PaymentIdentifier::PaymentHash(*bolt11.payment_hash().as_ref())
        }
        request => panic!("expected bolt11 melt payment request, got {request}"),
    };

    let stored_quote = mint
        .localstore()
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_quote.state, MeltQuoteState::Pending);
    assert_eq!(
        stored_quote.request_lookup_id,
        Some(expected_lookup_id),
        "lookup id returned by make_payment must be persisted while pending"
    );
}

#[tokio::test]
async fn pending_melt_without_quote_lookup_id_resolves_via_explicit_status_check() {
    // End-to-end regression for the bolt12-style flow: with the quote created
    // without a lookup id, an explicit quote check settles the payment using
    // the lookup id persisted when make_payment parked as Pending.
    let backend: Arc<dyn MintPayment<Err = payment::Error> + Send + Sync> = Arc::new(
        NoEventPendingBackend::new(2, Some(MeltQuoteState::Paid)).with_stripped_quote_lookup_id(),
    );
    let mint = create_pending_test_mint(backend).await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    assert!(
        quote.request_lookup_id.is_none(),
        "test premise: quote persisted without a lookup id"
    );
    let melt_request = create_test_melt_request(&proofs, &quote);

    let pending = mint.melt(&melt_request).await.unwrap();
    let checked = mint.check_melt_quote(&quote.id, None).await.unwrap();
    assert_eq!(checked.state(), MeltQuoteState::Paid);

    let response = pending.await.unwrap();

    assert_eq!(response.state(), MeltQuoteState::Paid);

    let stored_quote = mint
        .localstore()
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_quote.state, MeltQuoteState::Paid);
    assert!(stored_quote.request_lookup_id.is_some());
}

/// Internally-settled melts never touch the backend, so a quote without a
/// lookup id must still be finalized by on-demand checks rather than waiting
/// for the next restart.
#[tokio::test]
async fn internal_settlement_without_lookup_id_finalizes_on_demand() {
    let backend: Arc<dyn MintPayment<Err = payment::Error> + Send + Sync> =
        Arc::new(NoEventPendingBackend::new(usize::MAX, None).with_stripped_quote_lookup_id());
    let mint = create_pending_test_mint(backend).await.unwrap();

    // A mint quote on THIS mint; its invoice makes the melt below an internal
    // settlement.
    let mint_quote_response = mint
        .get_mint_quote(
            cdk_common::MintQuoteBolt11Request {
                amount: Amount::from(4_000),
                unit: CurrencyUnit::Sat,
                description: None,
                pubkey: None,
            }
            .into(),
        )
        .await
        .unwrap();
    let mint_quote = mint
        .localstore()
        .get_mint_quote(mint_quote_response.quote())
        .await
        .unwrap()
        .expect("mint quote should exist");

    let melt_quote_response = mint
        .get_melt_quote(cdk_common::melt::MeltQuoteRequest::Bolt11(
            MeltQuoteBolt11Request {
                request: mint_quote.request.to_string().parse().unwrap(),
                unit: CurrencyUnit::Sat,
                options: None,
            },
        ))
        .await
        .unwrap();
    let quote = mint
        .localstore()
        .get_melt_quote(melt_quote_response.quote().expect("single-quote method"))
        .await
        .unwrap()
        .expect("melt quote should exist");
    assert!(
        quote.request_lookup_id.is_none(),
        "test premise: quote persisted without a lookup id"
    );

    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let melt_request = create_test_melt_request(&proofs, &quote);

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = crate::mint::melt::melt_saga::MeltSaga::new(
        Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let (payment_saga, _decision) = setup
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();

    // Simulate a crash before finalize: mint quote credited, proofs pending.
    drop(payment_saga);
    assert_eq!(
        mint.localstore()
            .get_mint_quote(mint_quote_response.quote())
            .await
            .unwrap()
            .expect("mint quote should exist")
            .state(),
        cdk_common::MintQuoteState::Paid
    );

    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    // On-demand check finalizes instead of requiring a restart.
    let mut quote = mint
        .localstore()
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    mint.handle_pending_melt_quote(&mut quote).await.unwrap();

    assert_eq!(quote.state, MeltQuoteState::Paid);
    let states = mint
        .localstore()
        .get_proofs_states(&input_ys)
        .await
        .unwrap();
    assert!(
        states.iter().all(|s| *s == Some(cdk_common::State::Spent)),
        "internally-settled proofs must be consumed"
    );
}

/// Startup recovery compensates a write-ahead attempt when the backend
/// authoritatively reports the payment as never dispatched. By contract an
/// `Unpaid` answer is only returned when the payment can never settle — for
/// a quote without a persisted lookup id the backend derives the answer from
/// the quote-scoped identifier (e.g. CLN's bolt12 binding is written before
/// any dispatch, so its absence proves the payment never happened).
#[tokio::test]
async fn payment_attempt_without_lookup_id_releases_proofs_at_startup() {
    let backend: Arc<dyn MintPayment<Err = payment::Error> + Send + Sync> = Arc::new(
        NoEventPendingBackend::new(1, Some(MeltQuoteState::Unpaid)).with_stripped_quote_lookup_id(),
    );
    let mint = create_pending_test_mint(backend).await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    assert!(
        quote.request_lookup_id.is_none(),
        "test premise: quote persisted without a lookup id"
    );
    let melt_request = create_test_melt_request(&proofs, &quote);

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = crate::mint::melt::melt_saga::MeltSaga::new(
        Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    drop(setup);

    let operation_id = mint
        .localstore()
        .get_incomplete_sagas(cdk_common::mint::OperationKind::Melt)
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("saga should exist")
        .operation_id;

    // Simulate a crash after the write-ahead PaymentAttempted marker. The
    // durable state cannot prove whether make_payment ran before the crash.
    {
        let mut tx = mint.localstore().begin_transaction().await.unwrap();
        let mut saga = tx
            .get_saga_for_update(&operation_id)
            .await
            .unwrap()
            .expect("saga should exist");
        tx.update_acquired_saga(
            &mut saga,
            cdk_common::mint::SagaStateEnum::Melt(
                cdk_common::mint::MeltSagaState::PaymentAttempted,
            ),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // Inputs are reserved (Pending) at the moment of the crash.
    let states = mint
        .localstore()
        .get_proofs_states(&input_ys)
        .await
        .unwrap();
    assert!(states
        .iter()
        .all(|s| *s == Some(cdk_common::State::Pending)));

    crate::test_helpers::mint::expire_melt_leases(&mint).await;

    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("recovery should succeed");

    // The authoritative Unpaid resolves the ambiguous dispatch: the melt is
    // compensated and the inputs are released back to the user.
    let states = mint
        .localstore()
        .get_proofs_states(&input_ys)
        .await
        .unwrap();
    assert!(states.iter().all(Option::is_none));
    let stored_quote = mint
        .localstore()
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_quote.state, MeltQuoteState::Unpaid);
    let saga = mint
        .localstore()
        .get_melt_saga_by_quote_id(&quote.id)
        .await
        .unwrap();
    assert!(saga.is_none());
}

/// A silent backend must not block startup or release proofs whose payment
/// may still settle. A later recovery must still apply the terminal outcome.
#[tokio::test]
async fn startup_defers_stalled_payment_checks_and_recovers_later() {
    for final_status in [MeltQuoteState::Paid, MeltQuoteState::Failed] {
        let backend = Arc::new(NoEventPendingBackend::new(1, Some(final_status)));
        let mint = create_pending_test_mint(backend.clone()).await.unwrap();
        let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
        let input_ys = proofs.ys().unwrap();
        let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
        let melt_request = create_test_melt_request(&proofs, &quote);
        let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
        let saga = crate::mint::melt::melt_saga::MeltSaga::new(
            Arc::clone(&mint),
            mint.localstore(),
            mint.pubsub_manager(),
        );
        let setup = saga
            .setup_melt(
                &melt_request,
                verification,
                PaymentMethod::Known(KnownMethod::Bolt11),
            )
            .await
            .unwrap();
        drop(setup);

        // Simulate a crash after the write-ahead marker but before recording
        // the dispatch outcome. No live payment task survives the restart.
        let operation_id = mint
            .localstore()
            .get_incomplete_sagas(cdk_common::mint::OperationKind::Melt)
            .await
            .unwrap()[0]
            .operation_id;
        {
            let mut tx = mint.localstore().begin_transaction().await.unwrap();
            let mut saga = tx
                .get_saga_for_update(&operation_id)
                .await
                .unwrap()
                .unwrap();
            tx.update_acquired_saga(
                &mut saga,
                cdk_common::mint::SagaStateEnum::Melt(
                    cdk_common::mint::MeltSagaState::PaymentAttempted,
                ),
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        // Record the backend payment, including its amount, without recording
        // the response in the mint's database.
        backend
            .make_payment(
                &quote.unit,
                OutgoingPaymentOptions::from_melt_quote_with_fee(quote.clone()).unwrap(),
            )
            .await
            .unwrap();
        mint.stop().await.unwrap();
        backend.stall_status_checks.store(true, Ordering::SeqCst);
        crate::test_helpers::mint::expire_melt_leases(&mint).await;

        tokio::time::timeout(Duration::from_secs(20), mint.start())
            .await
            .expect("startup must not wait for payment settlement")
            .unwrap();

        let states = mint
            .localstore()
            .get_proofs_states(&input_ys)
            .await
            .unwrap();
        assert!(states
            .iter()
            .all(|state| *state == Some(cdk_common::State::Pending)));
        assert!(mint
            .localstore()
            .get_melt_saga_by_quote_id(&quote.id)
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            mint.localstore()
                .get_melt_quote(&quote.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            MeltQuoteState::Pending,
        );

        backend.stall_status_checks.store(false, Ordering::SeqCst);
        crate::test_helpers::mint::expire_melt_leases(&mint).await;
        mint.recover_from_incomplete_melt_sagas().await.unwrap();

        let states = mint
            .localstore()
            .get_proofs_states(&input_ys)
            .await
            .unwrap();
        let expected_quote_state = match final_status {
            MeltQuoteState::Paid => {
                assert!(states
                    .iter()
                    .all(|state| *state == Some(cdk_common::State::Spent)));
                MeltQuoteState::Paid
            }
            _ => {
                assert!(states.iter().all(Option::is_none));
                MeltQuoteState::Unpaid
            }
        };
        assert_eq!(
            mint.localstore()
                .get_melt_quote(&quote.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            expected_quote_state,
        );
        assert!(mint
            .localstore()
            .get_melt_saga_by_quote_id(&quote.id)
            .await
            .unwrap()
            .is_none());
        mint.stop().await.unwrap();
    }
}

/// A melt whose payment is pending at the backend only waits for settlement.
/// Stopping the mint ends that wait at once instead of draining it, and the
/// melt stays pending and recoverable.
#[tokio::test]
async fn stop_does_not_wait_for_pending_melt_settlement() {
    let backend: Arc<dyn MintPayment<Err = payment::Error> + Send + Sync> =
        Arc::new(NoEventPendingBackend::new(usize::MAX, None));
    let mint = create_pending_test_mint(backend).await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let pending = mint.melt(&melt_request).await.unwrap();
    assert_eq!(pending.pending_response().state(), MeltQuoteState::Pending);

    // Wait until the completion task has handed the payment over: it releases
    // its lease right before it starts waiting for settlement.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let stored = mint
                .localstore()
                .get_melt_quote(&quote.id)
                .await
                .unwrap()
                .unwrap();
            if stored.state == MeltQuoteState::Pending && !stored.is_locked() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("melt reaches its settlement wait");
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Freeze the clock, so the settlement wait cannot end through its own
    // timeout, then close admission as a shutdown does before it waits for
    // its in-flight requests.
    tokio::time::pause();
    let before = tokio::time::Instant::now();
    mint.begin_stop().await;

    let err = pending.await.unwrap_err();
    assert!(matches!(err, Error::PendingMeltTimeout { .. }));
    assert_eq!(
        before.elapsed(),
        Duration::ZERO,
        "the wait must end on the stop, not on a timer"
    );

    tokio::time::resume();

    let report = mint
        .stop_with_timeout(Duration::from_secs(60))
        .await
        .expect("stop succeeds");
    assert_eq!(report.aborted, 0);

    let stored_quote = mint
        .localstore()
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_quote.state, MeltQuoteState::Pending);
    let saga = mint
        .localstore()
        .get_melt_saga_by_quote_id(&quote.id)
        .await
        .unwrap();
    assert!(saga.is_some(), "pending melt must remain recoverable");
}

/// A melt stuck in its payment dispatch outlasts the drain time. The stop
/// aborts it and still returns, and the next start resolves the melt from the
/// backend's answer, releasing the inputs.
#[tokio::test]
async fn stop_aborts_a_melt_past_the_deadline_and_restart_recovers_it() {
    let backend = Arc::new(NoEventPendingBackend::new(1, Some(MeltQuoteState::Unpaid)));
    backend.stall_dispatch.store(true, Ordering::SeqCst);
    let mint = create_pending_test_mint(backend.clone()).await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let pending = mint.melt(&melt_request).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), backend.dispatch_reached.notified())
        .await
        .expect("melt reaches its payment dispatch");

    let report = mint
        .stop_with_timeout(Duration::from_millis(50))
        .await
        .expect("stop succeeds");
    assert_eq!(report.drained, 0);
    assert_eq!(report.aborted, 1);
    assert!(matches!(pending.await, Err(Error::ShuttingDown)));

    // The abort left the melt as a crash would: saga kept, inputs reserved.
    let saga = mint
        .localstore()
        .get_melt_saga_by_quote_id(&quote.id)
        .await
        .unwrap();
    assert!(saga.is_some(), "aborted melt must remain recoverable");
    let proof_states = mint
        .localstore()
        .get_proofs_states(&input_ys)
        .await
        .unwrap();
    assert!(proof_states.iter().all(Option::is_some));

    // Restart immediately with the actual lease state left by shutdown.
    backend.stall_dispatch.store(false, Ordering::SeqCst);

    mint.start().await.expect("mint restarts");

    let saga = mint
        .localstore()
        .get_melt_saga_by_quote_id(&quote.id)
        .await
        .unwrap();
    assert!(saga.is_none(), "restart must recover the aborted melt");
    let proof_states = mint
        .localstore()
        .get_proofs_states(&input_ys)
        .await
        .unwrap();
    assert!(proof_states.iter().all(Option::is_none));

    mint.stop().await.expect("mint stops");
}

#[tokio::test]
async fn stop_aborts_melt_waiting_for_setup() {
    let backend = Arc::new(NoEventPendingBackend::new(1, None));
    let mint = create_pending_test_mint(backend).await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let request = create_test_melt_request(&proofs, &quote);
    let lock = mint.melt_quote_lock(&quote.id).await;
    let _guard = lock.lock().await;
    // Poll the entry point through admission, keeping the caller alive but
    // unpolled while the mint stops.
    let mut melt = Box::pin(mint.melt(&request));
    assert!(futures::poll!(&mut melt).is_pending());
    let report = mint.stop_with_timeout(Duration::ZERO).await.unwrap();
    assert_eq!(report.aborted, 1);
    assert!(matches!(melt.await, Err(Error::ShuttingDown)));
    assert!(mint
        .localstore()
        .get_melt_saga_by_quote_id(&quote.id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn stop_times_out_stalled_processor_and_can_retry() {
    let backend = Arc::new(NoEventPendingBackend::new(1, None));
    let mint = create_pending_test_mint(backend.clone()).await.unwrap();
    backend.stall_stop.store(true, Ordering::SeqCst);
    tokio::time::pause();
    let result = tokio::time::timeout(Duration::from_secs(10), mint.stop()).await;
    assert!(result.expect("processor shutdown is bounded").is_err());
    assert!(mint.start().await.is_err());
    backend.release_stop.notify_one();
    mint.stop().await.unwrap();
    tokio::time::resume();
    mint.start().await.unwrap();
    mint.stop().await.unwrap();
}
