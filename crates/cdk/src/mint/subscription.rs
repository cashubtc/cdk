//! Specific Subscription for the cdk crate

use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::sync::Arc;

use cdk_common::common::PaymentProcessorKey;
use cdk_common::database::DynMintDatabase;
use cdk_common::mint::{MeltQuote, MintQuote};
use cdk_common::nut17::NotificationId;
use cdk_common::payment::DynMintPayment;
use cdk_common::pub_sub::{Pubsub, Spec, Subscriber};
use cdk_common::subscription::SubId;
use cdk_common::{
    Amount, BlindSignature, CurrencyUnit, MeltQuoteBolt11Response, MeltQuoteBolt12Response,
    MeltQuoteOnchainResponse, MeltQuoteState, MintQuoteBolt11Response, MintQuoteBolt12Response,
    MintQuoteCustomResponse, MintQuoteOnchainResponse, MintQuoteState, NotificationPayload,
    ProofState, PublicKey, QuoteId,
};
use tokio::sync::Semaphore;

use super::Mint;
use crate::event::MintEvent;

/// Maximum number of subscription backfills running concurrently on a mint.
const MAX_CONCURRENT_BACKFILLS: usize = 32;

/// Mint subtopics
#[derive(Clone)]
#[allow(missing_debug_implementations)]
pub struct MintPubSubSpec {
    db: DynMintDatabase,
    payment_processors: Arc<HashMap<PaymentProcessorKey, DynMintPayment>>,
    backfill_permits: Arc<Semaphore>,
}

fn deduplicate_topics(request: &[NotificationId<QuoteId>]) -> Vec<NotificationId<QuoteId>> {
    let mut seen = HashSet::with_capacity(request.len());
    request
        .iter()
        .filter(|topic| seen.insert((*topic).clone()))
        .cloned()
        .collect()
}

fn unique_mint_quote_ids(request: &[NotificationId<QuoteId>]) -> Vec<QuoteId> {
    let mut seen = HashSet::new();
    request
        .iter()
        .filter_map(|idx| match idx {
            NotificationId::MintQuoteBolt11(uuid)
            | NotificationId::MintQuoteBolt12(uuid)
            | NotificationId::MintQuoteOnchain(uuid)
                if seen.insert(uuid.clone()) =>
            {
                Some(uuid.clone())
            }
            _ => None,
        })
        .collect()
}

fn melt_quote_event(
    idx: &NotificationId<QuoteId>,
    melt_quote: MeltQuote,
) -> Option<MintEvent<QuoteId>> {
    match idx {
        NotificationId::MeltQuoteBolt11(_) => {
            let response: MeltQuoteBolt11Response<QuoteId> = melt_quote.into();
            Some(response.into())
        }
        NotificationId::MeltQuoteBolt12(_) => {
            let response: MeltQuoteBolt12Response<QuoteId> = melt_quote.into();
            Some(response.into())
        }
        NotificationId::MeltQuoteOnchain(_) => {
            let response: MeltQuoteOnchainResponse<QuoteId> = melt_quote.into();
            Some(response.into())
        }
        _ => None,
    }
}

fn mint_quote_event(
    idx: &NotificationId<QuoteId>,
    mint_quote: MintQuote,
) -> Option<MintEvent<QuoteId>> {
    match idx {
        NotificationId::MintQuoteBolt11(_) => {
            let response: MintQuoteBolt11Response<QuoteId> = mint_quote.into();
            Some(response.into())
        }
        NotificationId::MintQuoteBolt12(_) => {
            let response: MintQuoteBolt12Response<QuoteId> = mint_quote.try_into().ok()?;
            Some(response.into())
        }
        NotificationId::MintQuoteOnchain(_) => {
            let response: MintQuoteOnchainResponse<QuoteId> = mint_quote.try_into().ok()?;
            Some(response.into())
        }
        _ => None,
    }
}

impl MintPubSubSpec {
    /// Call Mint::check_mint_quote_payments to update quotes by pinging the payment backend
    #[cfg(test)]
    async fn get_mint_quotes(
        &self,
        quote_ids: &[QuoteId],
    ) -> Result<HashMap<QuoteId, MintQuote>, cdk_common::Error> {
        if quote_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let mut quotes = HashMap::new();

        for mut quote in self
            .db
            .get_mint_quotes_by_ids(quote_ids)
            .await?
            .into_iter()
            .flatten()
        {
            Mint::check_mint_quote_payments(
                self.db.clone(),
                self.payment_processors.clone(),
                None,
                &mut quote,
            )
            .await?;

            quotes.insert(quote.id.clone(), quote);
        }

        Ok(quotes)
    }

    #[cfg(test)]
    async fn get_events_from_db(
        &self,
        request: &[NotificationId<QuoteId>],
    ) -> Result<Vec<MintEvent<QuoteId>>, String> {
        let request = deduplicate_topics(request);
        let mut to_return = vec![];
        let mut public_keys: Vec<PublicKey> = Vec::new();
        let mint_quote_ids = unique_mint_quote_ids(&request);
        let mint_quotes = self
            .get_mint_quotes(&mint_quote_ids)
            .await
            .map_err(|e| e.to_string())?;

        for idx in request.iter() {
            match idx {
                NotificationId::ProofState(pk) => public_keys.push(*pk),
                NotificationId::MeltQuoteBolt11(uuid)
                | NotificationId::MeltQuoteBolt12(uuid)
                | NotificationId::MeltQuoteOnchain(uuid) => {
                    // TODO: In the HTTP handler, we check with the payment backend if a payment is in a pending quote state to resolve stuck payments.
                    // Implement similar logic here for WebSocket-only wallets.
                    if let Some(melt_quote) = self
                        .db
                        .get_melt_quote(uuid)
                        .await
                        .map_err(|e| e.to_string())?
                    {
                        if let Some(event) = melt_quote_event(idx, melt_quote) {
                            to_return.push(event);
                        }
                    }
                }
                NotificationId::MintQuoteBolt11(uuid)
                | NotificationId::MintQuoteBolt12(uuid)
                | NotificationId::MintQuoteOnchain(uuid) => {
                    if let Some(mint_quote) = mint_quotes.get(uuid).cloned() {
                        if let Some(event) = mint_quote_event(idx, mint_quote) {
                            to_return.push(event);
                        }
                    }
                }
                NotificationId::MintQuoteCustom(_, _) | NotificationId::MeltQuoteCustom(_, _) => {
                    continue;
                }
            }
        }

        if !public_keys.is_empty() {
            to_return.extend(
                self.db
                    .get_proofs_states(public_keys.as_slice())
                    .await
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .enumerate()
                    .filter_map(|(idx, state)| state.map(|state| (public_keys[idx], state).into()))
                    .map(|state: ProofState| state.into()),
            );
        }

        Ok(to_return)
    }

    async fn stream_events_from_db(
        &self,
        request: &[NotificationId<QuoteId>],
        reply_to: &Subscriber<Self>,
    ) -> Result<(), String> {
        if reply_to.is_closed() {
            return Ok(());
        }

        let request = deduplicate_topics(request);
        let mint_quote_ids = unique_mint_quote_ids(&request);
        let mut mint_quotes = HashMap::new();

        if !mint_quote_ids.is_empty() {
            let db_quotes = tokio::select! {
                biased;
                _ = reply_to.closed() => return Ok(()),
                res = self.db.get_mint_quotes_by_ids(&mint_quote_ids) => {
                    res.map_err(|e| e.to_string())?
                }
            };

            for mut quote in db_quotes.into_iter().flatten() {
                if reply_to.is_closed() {
                    return Ok(());
                }

                // Do not cancel an in-flight payment check once started: it may
                // have claimed `last_checked` and be responsible for updating
                // quote state for other or reconnecting subscribers.
                Mint::check_mint_quote_payments(
                    self.db.clone(),
                    self.payment_processors.clone(),
                    None,
                    &mut quote,
                )
                .await
                .map_err(|e| e.to_string())?;

                mint_quotes.insert(quote.id.clone(), quote);
            }
        }

        let mut public_keys: Vec<PublicKey> = Vec::new();

        for idx in request.iter() {
            if reply_to.is_closed() {
                return Ok(());
            }

            match idx {
                NotificationId::ProofState(pk) => public_keys.push(*pk),
                NotificationId::MeltQuoteBolt11(uuid)
                | NotificationId::MeltQuoteBolt12(uuid)
                | NotificationId::MeltQuoteOnchain(uuid) => {
                    // TODO: In the HTTP handler, we check with the payment backend if a payment is in a pending quote state to resolve stuck payments.
                    // Implement similar logic here for WebSocket-only wallets.
                    let melt_quote = tokio::select! {
                        biased;
                        _ = reply_to.closed() => return Ok(()),
                        res = self.db.get_melt_quote(uuid) => res.map_err(|e| e.to_string())?,
                    };
                    if let Some(melt_quote) = melt_quote {
                        if let Some(event) = melt_quote_event(idx, melt_quote) {
                            reply_to.send(event);
                        }
                    }
                }
                NotificationId::MintQuoteBolt11(uuid)
                | NotificationId::MintQuoteBolt12(uuid)
                | NotificationId::MintQuoteOnchain(uuid) => {
                    if let Some(mint_quote) = mint_quotes.get(uuid).cloned() {
                        if let Some(event) = mint_quote_event(idx, mint_quote) {
                            reply_to.send(event);
                        }
                    }
                }
                NotificationId::MintQuoteCustom(_, _) | NotificationId::MeltQuoteCustom(_, _) => {
                    continue;
                }
            }
        }

        if !public_keys.is_empty() {
            let states = tokio::select! {
                biased;
                _ = reply_to.closed() => return Ok(()),
                res = self.db.get_proofs_states(public_keys.as_slice()) => {
                    res.map_err(|e| e.to_string())?
                }
            };

            for (idx, state) in states.into_iter().enumerate() {
                if reply_to.is_closed() {
                    return Ok(());
                }
                if let Some(state) = state {
                    let state: ProofState = (public_keys[idx], state).into();
                    reply_to.send(state.into());
                }
            }
        }

        Ok(())
    }
}

#[async_trait::async_trait]
impl Spec for MintPubSubSpec {
    type SubscriptionId = SubId;

    type Topic = NotificationId<QuoteId>;

    type Event = MintEvent<QuoteId>;

    type Context = (
        DynMintDatabase,
        Arc<HashMap<PaymentProcessorKey, DynMintPayment>>,
    );

    fn new_instance(context: Self::Context) -> Arc<Self> {
        Arc::new(Self {
            db: context.0,
            payment_processors: context.1,
            backfill_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_BACKFILLS)),
        })
    }

    async fn fetch_events(self: &Arc<Self>, topics: Vec<Self::Topic>, reply_to: Subscriber<Self>) {
        let _backfill_slot = tokio::select! {
            biased;
            _ = reply_to.closed() => return,
            slot = self.backfill_permits.acquire() => match slot {
                Ok(slot) => slot,
                Err(_) => return,
            },
        };

        if let Err(err) = self.stream_events_from_db(&topics, &reply_to).await {
            tracing::error!("Error reading events from db {err:?}");
        }
    }
}

/// PubsubManager
#[allow(missing_debug_implementations)]
pub struct PubSubManager(Pubsub<MintPubSubSpec>);

impl PubSubManager {
    /// Create a new instance
    pub fn new(
        context: (
            DynMintDatabase,
            Arc<HashMap<PaymentProcessorKey, DynMintPayment>>,
        ),
    ) -> Arc<Self> {
        Arc::new(Self(Pubsub::new(MintPubSubSpec::new_instance(context))))
    }

    #[cfg(test)]
    fn with_backfill_limit(
        context: (
            DynMintDatabase,
            Arc<HashMap<PaymentProcessorKey, DynMintPayment>>,
        ),
        max_concurrent_backfills: usize,
    ) -> Arc<Self> {
        Arc::new(Self(Pubsub::new(Arc::new(MintPubSubSpec {
            db: context.0,
            payment_processors: context.1,
            backfill_permits: Arc::new(Semaphore::new(max_concurrent_backfills)),
        }))))
    }

    /// Helper function to emit a ProofState status
    pub fn proof_state<E: Into<ProofState>>(&self, event: E) {
        self.publish(event.into());
    }

    /// Helper function to publish even of a mint quote being paid
    pub fn mint_quote_issue(&self, mint_quote: &MintQuote, total_issued: Amount<CurrencyUnit>) {
        match mint_quote.payment_method {
            cdk_common::PaymentMethod::Known(cdk_common::nut00::KnownMethod::Bolt11) => {
                self.mint_quote_bolt11_status(mint_quote.clone(), MintQuoteState::Issued);
            }
            cdk_common::PaymentMethod::Known(cdk_common::nut00::KnownMethod::Bolt12) => {
                self.mint_quote_bolt12_status(
                    mint_quote.clone(),
                    mint_quote.amount_paid().into(),
                    total_issued.into(),
                );
            }
            cdk_common::PaymentMethod::Custom(ref method) => {
                if let Ok(response) = MintQuoteCustomResponse::try_from(mint_quote.clone()) {
                    self.publish(NotificationPayload::CustomMintQuoteResponse(
                        method.clone(),
                        response,
                    ));
                }
            }
            cdk_common::PaymentMethod::Known(cdk_common::nut00::KnownMethod::Onchain) => {
                if let Ok(res) = mint_quote.clone().try_into() {
                    let res: MintQuoteOnchainResponse<QuoteId> = res;
                    self.publish(NotificationPayload::MintQuoteOnchainResponse(res));
                }
            }
        }
    }

    /// Helper function to publish even of a mint quote being paid
    pub fn mint_quote_payment(&self, mint_quote: &MintQuote, total_paid: Amount<CurrencyUnit>) {
        match mint_quote.payment_method {
            cdk_common::PaymentMethod::Known(cdk_common::nut00::KnownMethod::Bolt11) => {
                self.mint_quote_bolt11_status(mint_quote.clone(), MintQuoteState::Paid);
            }
            cdk_common::PaymentMethod::Known(cdk_common::nut00::KnownMethod::Bolt12) => {
                self.mint_quote_bolt12_status(
                    mint_quote.clone(),
                    total_paid.into(),
                    mint_quote.amount_issued().into(),
                );
            }
            cdk_common::PaymentMethod::Custom(ref method) => {
                if let Ok(response) = MintQuoteCustomResponse::try_from(mint_quote.clone()) {
                    self.publish(NotificationPayload::CustomMintQuoteResponse(
                        method.clone(),
                        response,
                    ));
                }
            }
            cdk_common::PaymentMethod::Known(cdk_common::nut00::KnownMethod::Onchain) => {
                if let Ok(res) = mint_quote.clone().try_into() {
                    let res: MintQuoteOnchainResponse<QuoteId> = res;
                    self.publish(NotificationPayload::MintQuoteOnchainResponse(res));
                }
            }
        }
    }

    /// Helper function to emit a MintQuoteBolt11Response status
    pub fn mint_quote_bolt11_status<E: Into<MintQuoteBolt11Response<QuoteId>>>(
        &self,
        quote: E,
        new_state: MintQuoteState,
    ) {
        let mut event = quote.into();
        event.state = new_state;

        self.publish(event);
    }

    /// Helper function to emit a MintQuoteBolt11Response status
    pub fn mint_quote_bolt12_status<E: TryInto<MintQuoteBolt12Response<QuoteId>>>(
        &self,
        quote: E,
        amount_paid: Amount,
        amount_issued: Amount,
    ) {
        if let Ok(mut event) = quote.try_into() {
            event.amount_paid = amount_paid;
            event.amount_issued = amount_issued;

            self.publish(event);
        } else {
            tracing::warn!("Could not convert quote to MintQuoteResponse");
        }
    }

    /// Helper function to emit a MeltQuoteBolt11Response status
    pub fn melt_quote_status(
        &self,
        quote: &MeltQuote,
        payment_proof: Option<String>,
        change: Option<Vec<BlindSignature>>,
        new_state: MeltQuoteState,
    ) {
        match quote.payment_method {
            cdk_common::PaymentMethod::Known(cdk_common::nut00::KnownMethod::Bolt11) => {
                let mut event: MeltQuoteBolt11Response<QuoteId> = quote.clone().into();
                event.state = new_state;
                event.payment_preimage = payment_proof;
                event.change = change;
                self.publish(NotificationPayload::MeltQuoteBolt11Response(event));
            }
            cdk_common::PaymentMethod::Known(cdk_common::nut00::KnownMethod::Bolt12) => {
                let mut event: MeltQuoteBolt12Response<QuoteId> = quote.clone().into();
                event.state = new_state;
                event.payment_preimage = payment_proof;
                event.change = change;
                self.publish(NotificationPayload::MeltQuoteBolt12Response(event));
            }
            cdk_common::PaymentMethod::Custom(ref method) => {
                let mut response: cdk_common::nuts::MeltQuoteCustomResponse<QuoteId> =
                    quote.clone().into();
                response.state = new_state;
                response.payment_preimage = payment_proof;
                response.change = change;

                self.publish(NotificationPayload::CustomMeltQuoteResponse(
                    method.clone(),
                    response,
                ));
            }
            cdk_common::PaymentMethod::Known(cdk_common::nut00::KnownMethod::Onchain) => {
                let mut event: MeltQuoteOnchainResponse<QuoteId> = quote.clone().into();
                event.state = new_state;
                event.change = change;
                self.publish(NotificationPayload::MeltQuoteOnchainResponse(event));
            }
        }
    }
}

impl Deref for PubSubManager {
    type Target = Pubsub<MintPubSubSpec>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use cdk_common::database::DynMintDatabase;
    use cdk_common::mint::MintQuote;
    use cdk_common::nut00::KnownMethod;
    use cdk_common::nut17::Kind;
    use cdk_common::payment::{
        self, CreateIncomingPaymentResponse, Event, IncomingPaymentOptions, MakePaymentResponse,
        MintPayment, OutgoingPaymentOptions, PaymentIdentifier, PaymentQuoteResponse,
        SettingsResponse, WaitPaymentResponse,
    };
    use cdk_common::subscription::Params;
    use cdk_common::{PaymentMethod, QuoteId};
    use futures::Stream;
    use tokio::sync::Notify;
    use tokio::time::timeout;

    use super::*;

    fn unpaid_bolt11_quote(id: QuoteId, amount: u64) -> MintQuote {
        MintQuote::new(
            Some(id),
            format!("lnbc1test{amount}"),
            CurrencyUnit::Sat,
            Some(Amount::new(amount, CurrencyUnit::Sat)),
            0,
            PaymentIdentifier::CustomId(format!("lookup-{amount}")),
            None,
            Amount::new(0, CurrencyUnit::Sat),
            Amount::new(0, CurrencyUnit::Sat),
            PaymentMethod::Known(KnownMethod::Bolt11),
            0,
            0,
            vec![],
            vec![],
            None,
        )
    }

    async fn add_paid_mint_quote(db: &DynMintDatabase, quote: MintQuote) {
        let payment_amount = quote.amount.clone().expect("quote amount");
        let payment_id = format!("payment-{}", quote.id);
        let mut tx = db.begin_transaction().await.expect("begin transaction");
        let mut quote = tx.add_mint_quote(quote).await.expect("add mint quote");
        quote
            .add_payment(payment_amount, payment_id, Some(0))
            .expect("add payment");
        tx.update_mint_quote(&mut quote)
            .await
            .expect("update mint quote");
        tx.commit().await.expect("commit transaction");
    }

    #[derive(Default)]
    struct BlockingPaymentBackend {
        entered: Notify,
        release: Notify,
        finished: Notify,
        checks: AtomicUsize,
        immediate: bool,
    }

    impl BlockingPaymentBackend {
        fn immediate() -> Self {
            Self {
                immediate: true,
                ..Self::default()
            }
        }
    }

    #[async_trait::async_trait]
    impl MintPayment for BlockingPaymentBackend {
        type Err = payment::Error;

        async fn get_settings(&self) -> Result<SettingsResponse, Self::Err> {
            Err(payment::Error::UnsupportedPaymentOption)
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
            payment_identifier: &PaymentIdentifier,
        ) -> Result<Vec<WaitPaymentResponse>, Self::Err> {
            self.checks.fetch_add(1, Ordering::Relaxed);
            self.entered.notify_one();
            if !self.immediate {
                self.release.notified().await;
            }
            self.finished.notify_one();
            Ok(vec![WaitPaymentResponse {
                payment_identifier: payment_identifier.clone(),
                payment_amount: Amount::new(21, CurrencyUnit::Sat),
                payment_id: "backfill-payment".to_owned(),
            }])
        }

        async fn check_outgoing_payment(
            &self,
            _payment_identifier: &PaymentIdentifier,
        ) -> Result<MakePaymentResponse, Self::Err> {
            Err(payment::Error::UnsupportedPaymentOption)
        }
    }

    #[tokio::test]
    async fn get_events_from_db_batches_multiple_mint_quote_filters() {
        let db: DynMintDatabase = Arc::new(
            cdk_sqlite::mint::memory::empty()
                .await
                .expect("in-memory mint database"),
        );
        let first_quote_id = QuoteId::new();
        let second_quote_id = QuoteId::new();
        add_paid_mint_quote(&db, unpaid_bolt11_quote(first_quote_id.clone(), 21)).await;
        add_paid_mint_quote(&db, unpaid_bolt11_quote(second_quote_id.clone(), 34)).await;

        let spec = MintPubSubSpec {
            db,
            payment_processors: Arc::new(HashMap::new()),
            backfill_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_BACKFILLS)),
        };
        let events = spec
            .get_events_from_db(&[
                NotificationId::MintQuoteBolt11(first_quote_id.clone()),
                NotificationId::MintQuoteBolt11(second_quote_id.clone()),
                NotificationId::MintQuoteBolt11(first_quote_id.clone()),
            ])
            .await
            .expect("get events");

        let quote_ids = events
            .into_iter()
            .map(|event| match event.into_inner() {
                NotificationPayload::MintQuoteBolt11Response(response) => response.quote,
                payload => panic!("unexpected payload: {payload:?}"),
            })
            .collect::<Vec<_>>();

        assert_eq!(quote_ids, vec![first_quote_id, second_quote_id]);
    }

    #[tokio::test]
    async fn duplicate_mint_quote_filters_trigger_single_payment_check() {
        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("database"));
        let quote = unpaid_bolt11_quote(QuoteId::new(), 21);
        let mut tx = db.begin_transaction().await.expect("transaction");
        tx.add_mint_quote(quote.clone()).await.expect("add quote");
        tx.commit().await.expect("commit");

        let backend = Arc::new(BlockingPaymentBackend::immediate());
        let processors = HashMap::from([(
            PaymentProcessorKey::new(CurrencyUnit::Sat, PaymentMethod::Known(KnownMethod::Bolt11)),
            backend.clone() as DynMintPayment,
        )]);
        let manager = PubSubManager::new((db, Arc::new(processors)));

        let mut sub = manager
            .subscribe(Params {
                kind: Kind::Bolt11MintQuote,
                filters: vec![quote.id.to_string(); 50],
                id: Arc::new(SubId::from("dup-mint")),
            })
            .expect("subscribe");

        let event = timeout(Duration::from_secs(5), sub.recv())
            .await
            .expect("receive event")
            .expect("some event");
        match event.into_inner() {
            NotificationPayload::MintQuoteBolt11Response(resp) => assert_eq!(resp.quote, quote.id),
            other => panic!("unexpected payload: {other:?}"),
        }

        tokio::task::yield_now().await;
        assert!(sub.try_recv().is_none());
        assert_eq!(backend.checks.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn dropping_mint_quote_subscription_skips_unclaimed_remaining_quotes() {
        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("database"));
        let first = unpaid_bolt11_quote(QuoteId::new(), 21);
        let second = unpaid_bolt11_quote(QuoteId::new(), 34);
        let mut tx = db.begin_transaction().await.expect("transaction");
        tx.add_mint_quote(first.clone()).await.expect("add first");
        tx.add_mint_quote(second.clone()).await.expect("add second");
        tx.commit().await.expect("commit");

        let backend = Arc::new(BlockingPaymentBackend::default());
        let processors = HashMap::from([(
            PaymentProcessorKey::new(CurrencyUnit::Sat, PaymentMethod::Known(KnownMethod::Bolt11)),
            backend.clone() as DynMintPayment,
        )]);
        let manager = PubSubManager::new((db, Arc::new(processors)));

        let sub = manager
            .subscribe(Params {
                kind: Kind::Bolt11MintQuote,
                filters: vec![first.id.to_string(), second.id.to_string()],
                id: Arc::new(SubId::from("multi-mint")),
            })
            .expect("subscribe");

        timeout(Duration::from_secs(5), backend.entered.notified())
            .await
            .expect("first quote enters payment check");
        drop(sub);
        backend.release.notify_one();

        timeout(Duration::from_secs(5), backend.finished.notified())
            .await
            .expect("in-flight payment check finishes");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            backend.checks.load(Ordering::Relaxed),
            1,
            "second unclaimed mint quote must be skipped after drop"
        );
    }

    #[tokio::test]
    async fn backfill_concurrency_limit_drops_cancelled_waiters() {
        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("database"));
        let first = unpaid_bolt11_quote(QuoteId::new(), 21);
        let second = unpaid_bolt11_quote(QuoteId::new(), 34);
        let mut tx = db.begin_transaction().await.expect("transaction");
        tx.add_mint_quote(first.clone()).await.expect("add first");
        tx.add_mint_quote(second.clone()).await.expect("add second");
        tx.commit().await.expect("commit");

        let backend = Arc::new(BlockingPaymentBackend::default());
        let processors = HashMap::from([(
            PaymentProcessorKey::new(CurrencyUnit::Sat, PaymentMethod::Known(KnownMethod::Bolt11)),
            backend.clone() as DynMintPayment,
        )]);
        let manager = PubSubManager::with_backfill_limit((db, Arc::new(processors)), 1);

        let active = manager
            .subscribe(Params {
                kind: Kind::Bolt11MintQuote,
                filters: vec![first.id.to_string()],
                id: Arc::new(SubId::from("slot-holder")),
            })
            .expect("first subscribe");
        timeout(Duration::from_secs(5), backend.entered.notified())
            .await
            .expect("first backfill acquires the only slot");

        let queued = manager
            .subscribe(Params {
                kind: Kind::Bolt11MintQuote,
                filters: vec![second.id.to_string()],
                id: Arc::new(SubId::from("queued")),
            })
            .expect("second subscribe");
        tokio::task::yield_now().await;
        assert_eq!(backend.checks.load(Ordering::Relaxed), 1);

        // Dropping the queued subscription releases it immediately without ever
        // running its backfill once the slot frees.
        drop(queued);
        backend.release.notify_one();
        timeout(Duration::from_secs(5), backend.finished.notified())
            .await
            .expect("active backfill finishes");
        drop(active);

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(backend.checks.load(Ordering::Relaxed), 1);
    }
}
