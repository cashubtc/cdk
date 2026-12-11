//! Specific Subscription for the cdk crate

use std::collections::HashMap;
use std::future::Future;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::Duration;

use cdk_common::common::PaymentProcessorKey;
use cdk_common::database::mint::{MintStateChange, MintStateChanges};
use cdk_common::database::DynMintDatabase;
use cdk_common::mint::{MeltQuote, MintQuote};
use cdk_common::nut17::NotificationId;
use cdk_common::payment::DynMintPayment;
use cdk_common::pub_sub::{Pubsub, Spec, Subscriber};
use cdk_common::subscription::SubId;
use cdk_common::{
    Amount, BlindSignature, CurrencyUnit, MeltQuoteBolt11Response, MeltQuoteBolt12Response,
    MeltQuoteOnchainResponse, MeltQuoteResponse, MeltQuoteState, MintQuoteBolt11Response,
    MintQuoteBolt12Response, MintQuoteCustomResponse, MintQuoteOnchainResponse, MintQuoteState,
    NotificationPayload, ProofState, PublicKey, QuoteId, State,
};
use cdk_signatory::signatory::Signatory;
use futures::StreamExt;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::Mint;
use crate::event::MintEvent;

/// Mint subtopics
#[derive(Clone)]
#[allow(missing_debug_implementations)]
pub struct MintPubSubSpec {
    db: DynMintDatabase,
    payment_processors: Arc<HashMap<PaymentProcessorKey, DynMintPayment>>,
    signatory: Arc<dyn Signatory + Send + Sync>,
    // The manager owns this spec; a strong reference back would retain both forever.
    pubsub_manager: Weak<PubSubManager>,
    connections: super::tasks::Operations,
}

impl MintPubSubSpec {
    /// Call Mint::check_mint_quote_payments to update quotes by pinging the payment backend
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
                self.pubsub_manager.upgrade(),
                &mut quote,
            )
            .await?;

            quotes.insert(quote.id.clone(), quote);
        }

        Ok(quotes)
    }

    async fn get_melt_quote_response(
        &self,
        quote_id: &QuoteId,
        committed_state: Option<MeltQuoteState>,
    ) -> Result<Option<MeltQuoteResponse<QuoteId>>, String> {
        let mut quote = match Mint::load_melt_quote_for_response(&self.db, quote_id)
            .await
            .map_err(|e| e.to_string())?
        {
            Some(quote) => quote,
            None => return Ok(None),
        };
        if let Some(state) = committed_state {
            quote.state = state;
            if state != MeltQuoteState::Paid {
                quote.payment_proof = None;
            }
        }
        let change = if committed_state.is_some_and(|state| state != MeltQuoteState::Paid)
            || matches!(
                quote.state,
                MeltQuoteState::Pending | MeltQuoteState::Unknown
            ) {
            None
        } else {
            Mint::load_quote_change_with_dleq(&self.db, &self.signatory, quote_id)
                .await
                .map_err(|e| e.to_string())?
        };
        Ok(Some(quote.into_response(change)))
    }

    async fn get_events_from_db(
        &self,
        request: &[NotificationId<QuoteId>],
    ) -> Result<Vec<MintEvent<QuoteId>>, String> {
        let mut to_return = vec![];
        let mut public_keys: Vec<PublicKey> = Vec::new();
        let mint_quote_ids = request
            .iter()
            .filter_map(|idx| match idx {
                NotificationId::MintQuoteBolt11(uuid)
                | NotificationId::MintQuoteBolt12(uuid)
                | NotificationId::MintQuoteOnchain(uuid)
                | NotificationId::MintQuoteCustom(_, uuid) => Some(uuid.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let mint_quotes = self
            .get_mint_quotes(&mint_quote_ids)
            .await
            .map_err(|e| e.to_string())?;

        for idx in request.iter() {
            match idx {
                NotificationId::ProofState(pk) => public_keys.push(*pk),
                NotificationId::MeltQuoteBolt11(uuid)
                | NotificationId::MeltQuoteBolt12(uuid)
                | NotificationId::MeltQuoteOnchain(uuid)
                | NotificationId::MeltQuoteCustom(_, uuid) => {
                    // TODO: Check pending payments with the backend, as the HTTP handler does.
                    if let Some(response) = self.get_melt_quote_response(uuid, None).await? {
                        let event: MintEvent<QuoteId> = match (idx, response) {
                            (NotificationId::MeltQuoteBolt11(_), MeltQuoteResponse::Bolt11(r)) => {
                                r.into()
                            }
                            (NotificationId::MeltQuoteBolt12(_), MeltQuoteResponse::Bolt12(r)) => {
                                r.into()
                            }
                            (
                                NotificationId::MeltQuoteOnchain(_),
                                MeltQuoteResponse::Onchain(r),
                            ) => r.into(),
                            (
                                NotificationId::MeltQuoteCustom(method, _),
                                MeltQuoteResponse::Custom((
                                    cdk_common::PaymentMethod::Custom(stored_method),
                                    response,
                                )),
                            ) if method == &stored_method => {
                                NotificationPayload::CustomMeltQuoteResponse(
                                    stored_method,
                                    response,
                                )
                                .into()
                            }
                            _ => continue,
                        };
                        to_return.push(event);
                    }
                }
                NotificationId::MintQuoteBolt11(uuid)
                | NotificationId::MintQuoteBolt12(uuid)
                | NotificationId::MintQuoteOnchain(uuid)
                | NotificationId::MintQuoteCustom(_, uuid) => {
                    if let Some(mint_quote) = mint_quotes.get(uuid).cloned() {
                        let mint_quote = match idx {
                            NotificationId::MintQuoteBolt11(_)
                                if mint_quote.payment_method.is_bolt11() =>
                            {
                                let response: MintQuoteBolt11Response<QuoteId> = mint_quote.into();
                                response.into()
                            }
                            NotificationId::MintQuoteBolt12(_)
                                if mint_quote.payment_method.is_bolt12() =>
                            {
                                match mint_quote.try_into() {
                                    Ok(response) => {
                                        let response: MintQuoteBolt12Response<QuoteId> = response;
                                        response.into()
                                    }
                                    Err(_) => continue,
                                }
                            }
                            NotificationId::MintQuoteOnchain(_)
                                if mint_quote.payment_method.is_onchain() =>
                            {
                                match mint_quote.try_into() {
                                    Ok(response) => {
                                        let response: MintQuoteOnchainResponse<QuoteId> = response;
                                        response.into()
                                    }
                                    Err(_) => continue,
                                }
                            }
                            NotificationId::MintQuoteCustom(method, _)
                                if mint_quote.payment_method
                                    == cdk_common::PaymentMethod::Custom(method.clone()) =>
                            {
                                match MintQuoteCustomResponse::try_from(mint_quote) {
                                    Ok(response) => NotificationPayload::CustomMintQuoteResponse(
                                        method.clone(),
                                        response,
                                    )
                                    .into(),
                                    Err(_) => continue,
                                }
                            }
                            _ => continue,
                        };

                        to_return.push(mint_quote);
                    }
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
                    // Use the same default for missing states as `check_state`.
                    .map(|(idx, state)| {
                        let state: ProofState =
                            (public_keys[idx], state.unwrap_or(State::Unspent)).into();
                        state.into()
                    }),
            );
        }

        Ok(to_return)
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
        Arc<dyn Signatory + Send + Sync>,
    );

    fn new_instance(context: Self::Context) -> Arc<Self> {
        Arc::new(Self {
            db: context.0,
            payment_processors: context.1,
            signatory: context.2,
            pubsub_manager: Weak::new(),
            connections: super::tasks::Operations::new(),
        })
    }

    async fn fetch_events(self: &Arc<Self>, topics: Vec<Self::Topic>, reply_to: Subscriber<Self>) {
        for event in self
            .get_events_from_db(&topics)
            .await
            .inspect_err(|err| tracing::error!("Error reading events from db {err:?}"))
            .unwrap_or_default()
        {
            reply_to.send_snapshot(event);
        }
    }

    /// Ties the backfill to the lifecycle the subscription was made in
    ///
    /// A stopped mint has closed its connections, and its caller may have
    /// closed the database. The backfill is counted from here on, before its
    /// task first runs, so a stop waits for it and a later start cannot
    /// overtake it. It ends when the mint closes its connections, and a
    /// subscription made on a stopped mint gets none.
    fn backfill(
        self: &Arc<Self>,
        topics: Vec<Self::Topic>,
        reply_to: Subscriber<Self>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let permit = match self.connections.admit() {
            Ok(permit) => permit,
            Err(_) => {
                tracing::debug!("Mint is stopped, skipping subscription backfill");
                return Box::pin(async {});
            }
        };
        let spec = Arc::clone(self);
        Box::pin(async move {
            let closing = permit.closing();
            tokio::select! {
                biased;
                _ = closing.cancelled() => {}
                _ = spec.fetch_events(topics, reply_to) => {}
            }
        })
    }
}

/// PubsubManager
#[allow(missing_debug_implementations)]
pub struct PubSubManager {
    local: Pubsub<MintPubSubSpec>,
    spec: Arc<MintPubSubSpec>,
    database_status: watch::Sender<Option<bool>>,
}

/// Database notification listener owned by a running mint.
///
/// Stopping or dropping it marks the notifications as unavailable, so open
/// WebSocket connections close and a later `start()` listens again.
pub(super) struct DatabaseNotificationTask {
    handle: JoinHandle<()>,
    status: watch::Sender<Option<bool>>,
}

impl DatabaseNotificationTask {
    pub(super) async fn stop(mut self) {
        self.handle.abort();
        let _ = (&mut self.handle).await;
    }
}

impl Drop for DatabaseNotificationTask {
    fn drop(&mut self) {
        self.handle.abort();
        self.status.send_replace(Some(false));
    }
}

impl PubSubManager {
    /// Create a new instance
    pub fn new(
        context: (
            DynMintDatabase,
            Arc<HashMap<PaymentProcessorKey, DynMintPayment>>,
            Arc<dyn Signatory + Send + Sync>,
        ),
    ) -> Arc<Self> {
        Self::with_connections(context, super::tasks::Operations::new())
    }

    /// Create a new instance whose initial subscription backfills are tracked
    /// by `connections`.
    pub(super) fn with_connections(
        context: (
            DynMintDatabase,
            Arc<HashMap<PaymentProcessorKey, DynMintPayment>>,
            Arc<dyn Signatory + Send + Sync>,
        ),
        connections: super::tasks::Operations,
    ) -> Arc<Self> {
        Arc::new_cyclic(|manager| {
            let spec = Arc::new(MintPubSubSpec {
                db: context.0,
                payment_processors: context.1,
                signatory: context.2,
                pubsub_manager: manager.clone(),
                connections,
            });
            Self {
                local: Pubsub::new(spec.clone()),
                spec,
                database_status: watch::channel(None).0,
            }
        })
    }

    /// Deliver notifications from committed database state in a replicated mint.
    ///
    /// Configure this before starting the mint. The database must support
    /// state subscriptions and use a session-capable connection.
    pub fn enable_database_notifications(&self) {
        self.database_status.send_replace(Some(false));
    }

    /// Monitor availability of database notifications, when enabled.
    pub fn database_notification_status(&self) -> watch::Receiver<Option<bool>> {
        self.database_status.subscribe()
    }

    pub(super) async fn start_database_notifications(
        self: &Arc<Self>,
    ) -> Result<Option<DatabaseNotificationTask>, cdk_common::Error> {
        if self.database_status.borrow().is_none() {
            return Ok(None);
        }
        let changes = self
            .spec
            .db
            .subscribe_to_state_changes()
            .await?
            .ok_or(cdk_common::Error::Internal)?;
        self.database_status.send_replace(Some(true));
        let manager = Arc::downgrade(self);
        let db = self.spec.db.clone();
        let status = self.database_status.clone();
        let task_status = status.clone();
        let handle = tokio::spawn(async move {
            let mut changes = changes;
            loop {
                if let Err(err) = Self::forward_changes(&manager, &mut changes).await {
                    tracing::warn!("Mint state notification stream ended: {err}");
                }
                task_status.send_replace(Some(false));
                let mut backoff = Duration::from_secs(1);
                let max_backoff = Duration::from_secs(30);
                loop {
                    tokio::time::sleep(backoff).await;
                    if manager.strong_count() == 0 {
                        return;
                    }
                    match db.subscribe_to_state_changes().await {
                        Ok(Some(stream)) => {
                            changes = stream;
                            task_status.send_replace(Some(true));
                            break;
                        }
                        Ok(None) => return,
                        Err(err) => {
                            tracing::warn!("Could not reconnect mint state notifications: {err}");
                            backoff = (backoff * 2).min(max_backoff);
                        }
                    }
                }
            }
        });
        Ok(Some(DatabaseNotificationTask { handle, status }))
    }

    async fn forward_changes(
        manager: &Weak<Self>,
        changes: &mut MintStateChanges,
    ) -> Result<(), cdk_common::Error> {
        while let Some(change) = changes.next().await {
            let Some(manager) = manager.upgrade() else {
                break;
            };
            if let Some(event) = manager.event_from_change(change?).await? {
                let _ = manager.local.publish_now(event);
            }
        }
        Ok(())
    }

    async fn event_from_change(
        &self,
        change: MintStateChange,
    ) -> Result<Option<MintEvent<QuoteId>>, cdk_common::Error> {
        use cdk_common::nut00::KnownMethod;
        use cdk_common::PaymentMethod;

        if self.local.active_subscribers() == 0 {
            return Ok(None);
        }
        let event = match change {
            MintStateChange::Proof(key, state) => MintEvent::from(ProofState::from((key, state))),
            MintStateChange::MintQuote(id, amount_paid, amount_issued) => {
                let Some(quote) = self.spec.db.get_mint_quote(&id).await? else {
                    return Ok(None);
                };
                let converted: Result<MintEvent<QuoteId>, String> =
                    match quote.payment_method.clone() {
                        PaymentMethod::Known(KnownMethod::Bolt11) => {
                            let mut response = MintQuoteBolt11Response::from(quote);
                            response.state =
                                MintQuote::state_from_totals(amount_paid, amount_issued);
                            response.amount_paid = amount_paid;
                            response.amount_issued = amount_issued;
                            Ok(response.into())
                        }
                        PaymentMethod::Known(KnownMethod::Bolt12) => {
                            MintQuoteBolt12Response::<QuoteId>::try_from(quote)
                                .map(|mut response| {
                                    response.amount_paid = amount_paid;
                                    response.amount_issued = amount_issued;
                                    response.into()
                                })
                                .map_err(|err| err.to_string())
                        }
                        PaymentMethod::Known(KnownMethod::Onchain) => {
                            MintQuoteOnchainResponse::<QuoteId>::try_from(quote)
                                .map(|mut response| {
                                    response.amount_paid = amount_paid;
                                    response.amount_issued = amount_issued;
                                    response.into()
                                })
                                .map_err(|err| err.to_string())
                        }
                        PaymentMethod::Custom(method) => {
                            MintQuoteCustomResponse::<QuoteId>::try_from(quote)
                                .map(|mut response| {
                                    response.amount_paid = amount_paid;
                                    response.amount_issued = amount_issued;
                                    NotificationPayload::CustomMintQuoteResponse(method, response)
                                        .into()
                                })
                                .map_err(|err| err.to_string())
                        }
                    };
                match converted {
                    Ok(event) => event,
                    Err(err) => {
                        // The quote cannot be represented in a notification, and
                        // reconnecting would not change that. Local publishing
                        // skips such quotes too.
                        tracing::warn!("Skipping notification for mint quote {}: {}", id, err);
                        return Ok(None);
                    }
                }
            }
            MintStateChange::MeltQuote(id, state) => {
                let Some(response) = self
                    .spec
                    .get_melt_quote_response(&id, Some(state))
                    .await
                    .map_err(|err| {
                        cdk_common::Error::Database(cdk_common::database::Error::Internal(err))
                    })?
                else {
                    return Ok(None);
                };
                match response {
                    MeltQuoteResponse::Bolt11(response) => response.into(),
                    MeltQuoteResponse::Bolt12(response) => response.into(),
                    MeltQuoteResponse::Onchain(response) => response.into(),
                    MeltQuoteResponse::Custom((PaymentMethod::Custom(method), response)) => {
                        NotificationPayload::CustomMeltQuoteResponse(method, response).into()
                    }
                    MeltQuoteResponse::Custom(_) => return Ok(None),
                }
            }
        };
        Ok(Some(event))
    }

    /// Publish a local change when the mint is using process-local subscriptions.
    pub fn publish<E: Into<MintEvent<QuoteId>>>(&self, event: E) {
        if self.database_status.borrow().is_none() {
            self.local.publish(event);
        }
    }

    /// Publish a batch of local changes when the mint is using process-local
    /// subscriptions.
    ///
    /// With database notifications enabled, the committed changes reach
    /// subscribers through the database instead, so publishing them here
    /// would deliver every event twice.
    pub fn publish_many<I, E>(&self, events: I)
    where
        I: IntoIterator<Item = E>,
        E: Into<MintEvent<QuoteId>>,
    {
        if self.database_status.borrow().is_none() {
            self.local.publish_many(events);
        }
    }

    /// Helper function to emit a ProofState status
    pub fn proof_state<E>(&self, event: E)
    where
        E: Into<ProofState>,
    {
        self.publish(Into::<ProofState>::into(event));
    }

    /// Helper function to emit a batch of ProofState statuses
    ///
    /// Delivers the whole batch inline and in order under a single index lock.
    /// Does nothing when there are no active subscribers.
    pub fn proof_states<I, E>(&self, events: I)
    where
        I: IntoIterator<Item = E>,
        E: Into<ProofState>,
    {
        self.publish_many(events.into_iter().map(Into::<ProofState>::into));
    }

    /// Helper function to publish even of a mint quote being paid
    pub fn mint_quote_issue(&self, mint_quote: &MintQuote, total_issued: Amount<CurrencyUnit>) {
        if self.active_subscribers() == 0 {
            return;
        }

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
        if self.active_subscribers() == 0 {
            return;
        }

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
        if self.active_subscribers() == 0 {
            return;
        }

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
        if self.active_subscribers() == 0 {
            return;
        }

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
        if self.active_subscribers() == 0 {
            return;
        }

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
        &self.local
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use cdk_common::database::DynMintDatabase;
    use cdk_common::mint::MintQuote;
    use cdk_common::payment::{
        self, CreateIncomingPaymentResponse, Event, IncomingPaymentOptions, MakePaymentResponse,
        MintPayment, OutgoingPaymentOptions, PaymentIdentifier, PaymentQuoteResponse,
        SettingsResponse, WaitPaymentResponse,
    };
    use cdk_common::subscription::Params;
    use cdk_common::QuoteId;
    use futures::Stream;
    use tokio::sync::Notify;
    use tokio::time::timeout;

    use super::*;
    use crate::mint::tests::{rotated_snapshots, MockSignatory};

    fn bolt11_quote(id: QuoteId, amount: u64) -> MintQuote {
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
            cdk_common::PaymentMethod::Known(cdk_common::nut00::KnownMethod::Bolt11),
            0,
            0,
            vec![],
            vec![],
            None,
        )
    }

    async fn add_mint_quote(db: &DynMintDatabase, quote: MintQuote) {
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

    #[tokio::test]
    async fn get_events_from_db_batches_multiple_mint_quote_filters() {
        let db: DynMintDatabase = Arc::new(
            cdk_sqlite::mint::memory::empty()
                .await
                .expect("in-memory mint database"),
        );
        let first_quote_id = QuoteId::new();
        let second_quote_id = QuoteId::new();
        add_mint_quote(&db, bolt11_quote(first_quote_id.clone(), 21)).await;
        add_mint_quote(&db, bolt11_quote(second_quote_id.clone(), 34)).await;

        let snaps = rotated_snapshots(1).await;
        let signatory = MockSignatory::new(snaps[0].clone());

        let spec =
            MintPubSubSpec::new_instance((db, Arc::new(HashMap::new()), Arc::new(signatory)));
        let events = spec
            .get_events_from_db(&[
                NotificationId::MintQuoteBolt11(first_quote_id.clone()),
                NotificationId::MintQuoteBolt11(second_quote_id.clone()),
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

    fn melt_quote(method: cdk_common::PaymentMethod, state: MeltQuoteState) -> MeltQuote {
        use cdk_common::mint::MeltPaymentRequest;
        use cdk_common::nut00::KnownMethod;

        let request = match &method {
            cdk_common::PaymentMethod::Known(KnownMethod::Bolt11) => MeltPaymentRequest::Bolt11 {
                bolt11: cdk_fake_wallet::create_fake_invoice(21_000, "backfill".to_owned()),
            },
            cdk_common::PaymentMethod::Known(KnownMethod::Bolt12) => {
                let key = cdk_common::SecretKey::generate().public_key();
                let offer = lightning::offers::offer::OfferBuilder::new(
                    bitcoin::secp256k1::PublicKey::from_slice(&key.to_bytes()).expect("public key"),
                )
                .build()
                .expect("offer");
                MeltPaymentRequest::Bolt12 {
                    offer: Box::new(offer),
                }
            }
            cdk_common::PaymentMethod::Known(KnownMethod::Onchain) => MeltPaymentRequest::Onchain {
                address: "bcrt1qtest".to_owned(),
            },
            cdk_common::PaymentMethod::Custom(method) => MeltPaymentRequest::Custom {
                method: method.clone(),
                request: "custom-payment".to_owned(),
            },
        };
        let mut quote = MeltQuote::new(
            None,
            request,
            CurrencyUnit::Sat,
            Amount::new(21, CurrencyUnit::Sat),
            Amount::new(2, CurrencyUnit::Sat),
            0,
            None,
            None,
            method,
            None,
            Some(1),
        );
        quote.state = state;
        if state == MeltQuoteState::Paid {
            quote.payment_proof = Some("payment-proof".to_owned());
        }
        quote
    }

    async fn add_melt_quote(
        db: &DynMintDatabase,
        quote: MeltQuote,
        with_change: bool,
    ) -> Option<Vec<BlindSignature>> {
        let mut tx = db.begin_transaction().await.expect("begin transaction");
        tx.add_melt_quote(quote.clone())
            .await
            .expect("add melt quote");
        let change = if with_change {
            let signature = BlindSignature {
                amount: 2.into(),
                keyset_id: "009a1f293253e41e".parse().expect("keyset id"),
                c: cdk_common::SecretKey::generate().public_key(),
                dleq: None,
            };
            let signatures = vec![signature];
            tx.add_blind_signatures(
                &[cdk_common::SecretKey::generate().public_key()],
                &signatures,
                Some(quote.id),
            )
            .await
            .expect("add change signatures");
            Some(signatures)
        } else {
            None
        };
        tx.commit().await.expect("commit transaction");
        change
    }

    #[tokio::test]
    async fn melt_snapshot_stays_pending_until_finalization_commits() {
        use cdk_common::nut00::KnownMethod;
        use cdk_common::PaymentMethod;

        let snaps = rotated_snapshots(1).await;
        let signatory = MockSignatory::new(snaps[0].clone());
        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("database"));
        let spec = MintPubSubSpec::new_instance((
            db.clone(),
            Arc::new(HashMap::new()),
            Arc::new(signatory),
        ));
        for method in [
            PaymentMethod::Known(KnownMethod::Bolt11),
            PaymentMethod::Known(KnownMethod::Bolt12),
            PaymentMethod::Known(KnownMethod::Onchain),
            PaymentMethod::Custom("test_method".to_owned()),
        ] {
            let quote = melt_quote(method, MeltQuoteState::Paid);
            add_melt_quote(&db, quote.clone(), false).await;
            let mut tx = db.begin_transaction().await.unwrap();
            tx.add_melt_request(
                &quote.id,
                Amount::new(23, CurrencyUnit::Sat),
                Amount::new(0, CurrencyUnit::Sat),
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();

            let response = spec
                .get_melt_quote_response(&quote.id, None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(response.state(), MeltQuoteState::Pending);
            assert!(response.change().is_none());

            // Zero-change finalization is complete once cleanup commits too.
            let mut tx = db.begin_transaction().await.unwrap();
            tx.delete_melt_request(&quote.id).await.unwrap();
            tx.commit().await.unwrap();
            let response = spec
                .get_melt_quote_response(&quote.id, None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(response.state(), MeltQuoteState::Paid);
            assert!(response.change().is_none());
        }
    }

    #[tokio::test]
    async fn get_events_from_db_returns_persisted_melt_change() {
        use cdk_common::nut00::KnownMethod;

        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("database"));
        let snaps = rotated_snapshots(1).await;
        let signatory = MockSignatory::new(snaps[0].clone());
        let spec = MintPubSubSpec::new_instance((
            db.clone(),
            Arc::new(HashMap::new()),
            Arc::new(signatory),
        ));
        for method in [
            KnownMethod::Bolt11,
            KnownMethod::Bolt12,
            KnownMethod::Onchain,
        ] {
            for (state, with_change) in [
                (MeltQuoteState::Paid, true),
                (MeltQuoteState::Paid, false),
                (MeltQuoteState::Pending, true),
            ] {
                let quote = melt_quote(cdk_common::PaymentMethod::Known(method), state);
                let stored_change = add_melt_quote(&db, quote.clone(), with_change).await;
                let topic = match method {
                    KnownMethod::Bolt11 => NotificationId::MeltQuoteBolt11(quote.id.clone()),
                    KnownMethod::Bolt12 => NotificationId::MeltQuoteBolt12(quote.id.clone()),
                    KnownMethod::Onchain => NotificationId::MeltQuoteOnchain(quote.id.clone()),
                };
                let events = spec.get_events_from_db(&[topic]).await.expect("backfill");
                assert_eq!(events.len(), 1);
                let (id, actual_state, change) = match events[0].inner() {
                    NotificationPayload::MeltQuoteBolt11Response(r) => {
                        assert_eq!(r.payment_preimage, quote.payment_proof);
                        (&r.quote, r.state, &r.change)
                    }
                    NotificationPayload::MeltQuoteBolt12Response(r) => {
                        assert_eq!(r.payment_preimage, quote.payment_proof);
                        (&r.quote, r.state, &r.change)
                    }
                    NotificationPayload::MeltQuoteOnchainResponse(r) => {
                        (&r.quote, r.state, &r.change)
                    }
                    payload => panic!("unexpected payload: {payload:?}"),
                };
                assert_eq!(id, &quote.id);
                assert_eq!(actual_state, state);
                let expected = if state == MeltQuoteState::Paid {
                    stored_change
                } else {
                    None
                };
                assert_eq!(change, &expected);
            }
        }
    }

    #[tokio::test]
    async fn get_events_from_db_reports_unseen_proof_as_unspent() {
        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("database"));
        let snaps = rotated_snapshots(1).await;
        let signatory = MockSignatory::new(snaps[0].clone());
        let spec =
            MintPubSubSpec::new_instance((db, Arc::new(HashMap::new()), Arc::new(signatory)));
        let first = cdk_common::nuts::SecretKey::generate().public_key();
        let second = cdk_common::nuts::SecretKey::generate().public_key();
        let events = spec
            .get_events_from_db(&[
                NotificationId::ProofState(first),
                NotificationId::ProofState(second),
            ])
            .await
            .expect("backfill");
        let states = events
            .into_iter()
            .map(|event| match event.into_inner() {
                NotificationPayload::ProofState(state) => (state.y, state.state),
                payload => panic!("unexpected payload: {payload:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            states,
            vec![(first, State::Unspent), (second, State::Unspent)]
        );
    }

    #[tokio::test]
    async fn get_events_from_db_backfills_custom_mint_quotes() {
        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("database"));
        let method = "test_method".to_owned();
        let mut quote = bolt11_quote(QuoteId::new(), 21);
        quote.payment_method = cdk_common::PaymentMethod::Custom(method.clone());
        quote.extra_json = Some(serde_json::json!({"receipt": "mint-receipt"}));
        add_mint_quote(&db, quote.clone()).await;
        // Model a recently checked payment; no backend call is needed for this snapshot.
        assert!(db
            .try_update_mint_quote_last_checked(&quote.id, cdk_common::util::unix_time(), 0)
            .await
            .expect("record payment check"));
        let snaps = rotated_snapshots(1).await;
        let signatory = MockSignatory::new(snaps[0].clone());
        let spec =
            MintPubSubSpec::new_instance((db, Arc::new(HashMap::new()), Arc::new(signatory)));
        let events = spec
            .get_events_from_db(&[
                NotificationId::MintQuoteCustom(method.clone(), quote.id.clone()),
                NotificationId::MintQuoteCustom("wrong_method".to_owned(), quote.id.clone()),
                NotificationId::MintQuoteCustom(method.clone(), QuoteId::new()),
            ])
            .await
            .expect("backfill");
        assert_eq!(events.len(), 1);
        match events[0].inner() {
            NotificationPayload::CustomMintQuoteResponse(actual_method, response) => {
                assert_eq!(actual_method, &method);
                assert_eq!(response.quote, quote.id);
                assert_eq!(response.method, quote.payment_method);
                assert_eq!(response.amount_paid, Amount::from(21));
                assert_eq!(response.amount_issued, Amount::ZERO);
                assert_eq!(response.extra, quote.extra_json.expect("extra fields"));
            }
            payload => panic!("unexpected payload: {payload:?}"),
        }
    }

    #[tokio::test]
    async fn get_events_from_db_skips_mint_quotes_of_another_method() {
        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("database"));
        let pubkey = cdk_common::SecretKey::generate().public_key();

        // Both quotes carry a NUT-20 pubkey, so every known response type can be built from
        // them and only the payment method tells them apart.
        let mut bolt11 = bolt11_quote(QuoteId::new(), 21);
        bolt11.pubkey = Some(pubkey);
        let mut bolt12 = bolt11_quote(QuoteId::new(), 34);
        bolt12.pubkey = Some(pubkey);
        bolt12.payment_method =
            cdk_common::PaymentMethod::Known(cdk_common::nut00::KnownMethod::Bolt12);

        for quote in [&bolt11, &bolt12] {
            add_mint_quote(&db, quote.clone()).await;
            assert!(db
                .try_update_mint_quote_last_checked(&quote.id, cdk_common::util::unix_time(), 0)
                .await
                .expect("record payment check"));
        }

        let snaps = rotated_snapshots(1).await;
        let signatory = MockSignatory::new(snaps[0].clone());

        let spec =
            MintPubSubSpec::new_instance((db, Arc::new(HashMap::new()), Arc::new(signatory)));

        let events = spec
            .get_events_from_db(&[
                NotificationId::MintQuoteBolt12(bolt11.id.clone()),
                NotificationId::MintQuoteOnchain(bolt11.id.clone()),
                NotificationId::MintQuoteBolt11(bolt12.id.clone()),
                NotificationId::MintQuoteOnchain(bolt12.id.clone()),
            ])
            .await
            .expect("backfill");
        assert!(events.is_empty(), "unexpected events: {events:?}");

        let events = spec
            .get_events_from_db(&[
                NotificationId::MintQuoteBolt11(bolt11.id.clone()),
                NotificationId::MintQuoteBolt12(bolt12.id.clone()),
            ])
            .await
            .expect("backfill");
        assert_eq!(events.len(), 2);
        match events[0].inner() {
            NotificationPayload::MintQuoteBolt11Response(response) => {
                assert_eq!(response.quote, bolt11.id);
            }
            payload => panic!("unexpected payload: {payload:?}"),
        }
        match events[1].inner() {
            NotificationPayload::MintQuoteBolt12Response(response) => {
                assert_eq!(response.quote, bolt12.id);
            }
            payload => panic!("unexpected payload: {payload:?}"),
        }
    }

    #[tokio::test]
    async fn get_events_from_db_backfills_custom_melt_quotes() {
        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("database"));
        let method = "test_method".to_owned();
        let mut quote = melt_quote(
            cdk_common::PaymentMethod::Custom(method.clone()),
            MeltQuoteState::Paid,
        );
        quote.extra_json = Some(serde_json::json!({"receipt": "melt-receipt"}));
        let change = add_melt_quote(&db, quote.clone(), true).await;
        let snaps = rotated_snapshots(1).await;
        let signatory = MockSignatory::new(snaps[0].clone());
        let spec =
            MintPubSubSpec::new_instance((db, Arc::new(HashMap::new()), Arc::new(signatory)));
        let events = spec
            .get_events_from_db(&[
                NotificationId::MeltQuoteCustom(method.clone(), quote.id.clone()),
                NotificationId::MeltQuoteCustom("wrong_method".to_owned(), quote.id.clone()),
                NotificationId::MeltQuoteCustom(method.clone(), QuoteId::new()),
            ])
            .await
            .expect("backfill");
        assert_eq!(events.len(), 1);
        match events[0].inner() {
            NotificationPayload::CustomMeltQuoteResponse(actual_method, response) => {
                assert_eq!(actual_method, &method);
                assert_eq!(response.quote, quote.id);
                assert_eq!(response.method, quote.payment_method);
                assert_eq!(response.state, MeltQuoteState::Paid);
                assert_eq!(response.payment_preimage, quote.payment_proof);
                assert_eq!(response.change, change);
                assert_eq!(response.extra, quote.extra_json.expect("extra fields"));
            }
            payload => panic!("unexpected payload: {payload:?}"),
        }
    }

    #[derive(Default)]
    struct BlockingPaymentBackend {
        entered: Notify,
        release: Notify,
        checks: AtomicUsize,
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
            self.release.notified().await;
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
    async fn backfill_payment_transition_notifies_concurrent_subscriber() {
        use cdk_common::nut00::KnownMethod;
        use cdk_common::nut17::Kind;
        use cdk_common::PaymentMethod;

        for (method, kind) in [
            (
                PaymentMethod::Known(KnownMethod::Bolt11),
                Kind::Bolt11MintQuote,
            ),
            (
                PaymentMethod::Custom("test_method".to_owned()),
                Kind::Custom("test_method_mint_quote".to_owned()),
            ),
        ] {
            timeout(Duration::from_secs(5), async {
                let db: DynMintDatabase =
                    Arc::new(cdk_sqlite::mint::memory::empty().await.expect("database"));
                let mut quote = bolt11_quote(QuoteId::new(), 21);
                quote.payment_method = method.clone();
                let mut tx = db.begin_transaction().await.expect("transaction");
                tx.add_mint_quote(quote.clone())
                    .await
                    .expect("unpaid quote");
                tx.commit().await.expect("commit");

                let backend = Arc::new(BlockingPaymentBackend::default());
                let processors = HashMap::from([(
                    PaymentProcessorKey::new(CurrencyUnit::Sat, method),
                    backend.clone() as DynMintPayment,
                )]);
                let snaps = rotated_snapshots(1).await;
                let signatory = MockSignatory::new(snaps[0].clone());
                let manager =
                    PubSubManager::new((db.clone(), Arc::new(processors), Arc::new(signatory)));
                let params = Params {
                    kind,
                    filters: vec![quote.id.to_string()],
                    id: Arc::new(SubId::from("first")),
                };
                let mut first = manager
                    .subscribe(params.clone())
                    .expect("first subscription");
                backend.entered.notified().await;

                let mut second = manager
                    .subscribe(Params {
                        id: Arc::new(SubId::from("second")),
                        ..params
                    })
                    .expect("second subscription");
                let initial = second.recv().await.expect("unpaid backfill");
                match initial.inner() {
                    NotificationPayload::MintQuoteBolt11Response(r) => {
                        assert_eq!(r.state, MintQuoteState::Unpaid)
                    }
                    NotificationPayload::CustomMintQuoteResponse(_, r) => {
                        assert_eq!(r.amount_paid, Amount::ZERO)
                    }
                    payload => panic!("unexpected payload: {payload:?}"),
                }
                assert_eq!(backend.checks.load(Ordering::Relaxed), 1);

                backend.release.notify_one();
                for subscriber in [&mut first, &mut second] {
                    let event = subscriber.recv().await.expect("paid notification");
                    match event.inner() {
                        NotificationPayload::MintQuoteBolt11Response(r) => {
                            assert_eq!(r.quote, quote.id);
                            assert_eq!(r.state, MintQuoteState::Paid);
                        }
                        NotificationPayload::CustomMintQuoteResponse(method, r) => {
                            assert_eq!(method, "test_method");
                            assert_eq!(r.quote, quote.id);
                            assert_eq!(r.amount_paid, Amount::from(21));
                            assert_eq!(r.amount_issued, Amount::ZERO);
                        }
                        payload => panic!("unexpected payload: {payload:?}"),
                    }
                    let stored = db
                        .get_mint_quote(&quote.id)
                        .await
                        .expect("read quote")
                        .expect("quote");
                    assert_eq!(stored.amount_paid(), Amount::new(21, CurrencyUnit::Sat));
                }
                assert_eq!(backend.checks.load(Ordering::Relaxed), 1);
            })
            .await
            .expect("both subscribers must observe the committed payment");
        }
    }

    #[tokio::test]
    async fn pubsub_manager_does_not_retain_its_database() {
        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("database"));
        let db_weak = Arc::downgrade(&db);
        let snaps = rotated_snapshots(1).await;
        let signatory = MockSignatory::new(snaps[0].clone());
        let manager = PubSubManager::new((db, Arc::new(HashMap::new()), Arc::new(signatory)));
        let manager_weak = Arc::downgrade(&manager);
        drop(manager);
        assert!(manager_weak.upgrade().is_none());
        assert!(db_weak.upgrade().is_none());
    }

    /// The check a backfill has claimed is the only one made for the quote
    /// until the claim expires, so it has to finish for whoever else is
    /// watching the quote, including the same wallet reconnecting.
    #[tokio::test]
    async fn dropped_subscription_backfill_still_notifies_a_resubscriber() {
        timeout(Duration::from_secs(5), async {
            let connections = crate::mint::tasks::Operations::new();
            let (manager, backend, params) = parked_backfill_manager(connections.clone()).await;

            let first = manager.subscribe(params.clone()).expect("subscribe");
            backend.entered.notified().await;
            assert_eq!(connections.active(), 1);
            drop(first);

            let mut second = manager
                .subscribe(Params {
                    id: Arc::new(SubId::from("reconnected")),
                    ..params
                })
                .expect("resubscribe");
            match second.recv().await.expect("unpaid backfill").inner() {
                NotificationPayload::MintQuoteBolt11Response(r) => {
                    assert_eq!(r.state, MintQuoteState::Unpaid)
                }
                payload => panic!("unexpected payload: {payload:?}"),
            }
            assert_eq!(backend.checks.load(Ordering::Relaxed), 1);

            backend.release.notify_one();
            match second.recv().await.expect("paid notification").inner() {
                NotificationPayload::MintQuoteBolt11Response(r) => {
                    assert_eq!(r.state, MintQuoteState::Paid)
                }
                payload => panic!("unexpected payload: {payload:?}"),
            }
            connections.wait_idle().await;
            assert_eq!(backend.checks.load(Ordering::Relaxed), 1);
        })
        .await
        .expect("the resubscriber must observe the payment");
    }

    /// Builds a manager over one unpaid quote whose backfill parks in the
    /// payment backend.
    async fn parked_backfill_manager(
        connections: crate::mint::tasks::Operations,
    ) -> (Arc<PubSubManager>, Arc<BlockingPaymentBackend>, Params) {
        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("database"));
        let quote = bolt11_quote(QuoteId::new(), 21);
        let mut tx = db.begin_transaction().await.expect("transaction");
        tx.add_mint_quote(quote.clone())
            .await
            .expect("unpaid quote");
        tx.commit().await.expect("commit");

        let backend = Arc::new(BlockingPaymentBackend::default());
        let processors = HashMap::from([(
            PaymentProcessorKey::new(
                CurrencyUnit::Sat,
                cdk_common::PaymentMethod::Known(cdk_common::nut00::KnownMethod::Bolt11),
            ),
            backend.clone() as DynMintPayment,
        )]);
        let snaps = rotated_snapshots(1).await;
        let signatory = MockSignatory::new(snaps[0].clone());
        let manager = PubSubManager::with_connections(
            (db, Arc::new(processors), Arc::new(signatory)),
            connections,
        );
        let params = Params {
            kind: cdk_common::nut17::Kind::Bolt11MintQuote,
            filters: vec![quote.id.to_string()],
            id: Arc::new(SubId::from("backfill")),
        };
        (manager, backend, params)
    }

    #[tokio::test]
    async fn closing_connections_ends_a_running_backfill() {
        let connections = crate::mint::tasks::Operations::new();
        let (manager, backend, params) = parked_backfill_manager(connections.clone()).await;

        let _subscription = manager.subscribe(params).expect("subscribe");
        backend.entered.notified().await;
        assert_eq!(connections.active(), 1);

        // The subscription is still held, as an SDK caller would hold it
        // across a stop.
        connections.close();
        timeout(Duration::from_secs(1), connections.wait_idle())
            .await
            .expect("a backfill must end when the connections close");
    }

    #[tokio::test]
    async fn backfill_does_not_start_once_connections_are_closed() {
        let connections = crate::mint::tasks::Operations::new();
        let (manager, backend, params) = parked_backfill_manager(connections.clone()).await;

        // Subscribed while the mint runs, but the stop gets in before the
        // backfill task has been polled.
        let _before = manager.subscribe(params.clone()).expect("subscribe");
        connections.close();
        // Subscribed on the stopped mint.
        let _after = manager
            .subscribe(Params {
                id: Arc::new(SubId::from("after-stop")),
                ..params
            })
            .expect("subscribe");

        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(connections.active(), 0);
        assert_eq!(backend.checks.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn backfill_does_not_start_in_the_next_lifecycle() {
        let connections = crate::mint::tasks::Operations::new();
        let (manager, backend, params) = parked_backfill_manager(connections.clone()).await;

        // The subscription is held across a stop and a start, and its
        // backfill task has not run before the stop.
        let _subscription = manager.subscribe(params).expect("subscribe");
        assert_eq!(connections.active(), 1);
        connections.close();
        timeout(Duration::from_secs(1), connections.wait_idle())
            .await
            .expect("the stop waits for the backfill, which ends unstarted");
        connections.open();

        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(connections.active(), 0);
        assert_eq!(backend.checks.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn proof_states_delivers_single_topic_batch_in_order() {
        use cdk_common::nut17::Kind;
        use cdk_common::nuts::State;
        use cdk_common::SecretKey;

        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("database"));
        let snaps = rotated_snapshots(1).await;
        let signatory = MockSignatory::new(snaps[0].clone());
        let manager = PubSubManager::new((db, Arc::new(HashMap::new()), Arc::new(signatory)));

        let y1 = SecretKey::generate().public_key();
        let y2 = SecretKey::generate().public_key();
        let mut sub = manager
            .subscribe(Params {
                kind: Kind::ProofState,
                filters: vec![y1.to_string(), y2.to_string()],
                id: Arc::new(SubId::from("proof-batch")),
            })
            .expect("subscribe");

        manager.proof_states([(y1, State::Pending), (y2, State::Pending)]);
        manager.proof_states([(y1, State::Spent), (y2, State::Spent)]);

        let mut received = Vec::new();
        while let Some(event) = sub.try_recv() {
            let NotificationPayload::ProofState(ps) = event.into_inner() else {
                panic!("expected ProofState notification");
            };
            received.push((ps.y, ps.state));
        }

        assert_eq!(
            received,
            vec![
                (y1, State::Pending),
                (y2, State::Pending),
                (y1, State::Spent),
                (y2, State::Spent),
            ]
        );
    }

    #[tokio::test]
    async fn live_proof_state_suppresses_unseen_backfill_snapshot() {
        use cdk_common::nut17::Kind;
        use cdk_common::SecretKey;

        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("database"));
        let snaps = rotated_snapshots(1).await;
        let signatory = MockSignatory::new(snaps[0].clone());
        let connections = crate::mint::tasks::Operations::new();
        let manager = PubSubManager::with_connections(
            (db, Arc::new(HashMap::new()), Arc::new(signatory)),
            connections.clone(),
        );

        let spent = SecretKey::generate().public_key();
        let untouched = SecretKey::generate().public_key();
        let mut sub = manager
            .subscribe(Params {
                kind: Kind::ProofState,
                filters: vec![spent.to_string(), untouched.to_string()],
                id: Arc::new(SubId::from("proof-backfill")),
            })
            .expect("subscribe");

        // Delivered inline before the spawned backfill task runs; backfill must
        // skip `spent` instead of following SPENT with UNSPENT, while still
        // reporting `untouched` as UNSPENT.
        manager.proof_state((spent, State::Spent));
        timeout(Duration::from_secs(5), connections.wait_idle())
            .await
            .expect("backfill finishes");

        let mut received = Vec::new();
        while let Some(event) = sub.try_recv() {
            let NotificationPayload::ProofState(ps) = event.into_inner() else {
                panic!("expected ProofState notification");
            };
            received.push((ps.y, ps.state));
        }

        assert_eq!(
            received,
            vec![(spent, State::Spent), (untouched, State::Unspent)]
        );
    }

    #[tokio::test]
    async fn live_mint_quote_update_suppresses_stale_backfill_snapshot() {
        use cdk_common::nut17::Kind;

        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("database"));
        let updated = bolt11_quote(QuoteId::new(), 21);
        let untouched = bolt11_quote(QuoteId::new(), 34);
        let mut tx = db.begin_transaction().await.expect("transaction");
        tx.add_mint_quote(updated.clone())
            .await
            .expect("add updated quote");
        tx.add_mint_quote(untouched.clone())
            .await
            .expect("add untouched quote");
        tx.commit().await.expect("commit");
        for quote in [&updated, &untouched] {
            assert!(db
                .try_update_mint_quote_last_checked(&quote.id, cdk_common::util::unix_time(), 0)
                .await
                .expect("record payment check"));
        }

        let snaps = rotated_snapshots(1).await;
        let signatory = MockSignatory::new(snaps[0].clone());
        let connections = crate::mint::tasks::Operations::new();
        let manager = PubSubManager::with_connections(
            (db, Arc::new(HashMap::new()), Arc::new(signatory)),
            connections.clone(),
        );

        let mut sub = manager
            .subscribe(Params {
                kind: Kind::Bolt11MintQuote,
                filters: vec![updated.id.to_string(), untouched.id.to_string()],
                id: Arc::new(SubId::from("mint-quote-backfill")),
            })
            .expect("subscribe");

        // Delivered inline before backfill finishes; backfill must suppress the
        // stale UNPAID snapshot for `updated` while still sending `untouched`.
        manager.mint_quote_payment(&updated, Amount::new(21, CurrencyUnit::Sat));
        timeout(Duration::from_secs(5), connections.wait_idle())
            .await
            .expect("backfill finishes");

        let mut received = Vec::new();
        while let Some(event) = sub.try_recv() {
            let NotificationPayload::MintQuoteBolt11Response(resp) = event.into_inner() else {
                panic!("expected MintQuoteBolt11Response notification");
            };
            received.push((resp.quote, resp.state));
        }

        assert_eq!(
            received,
            vec![
                (updated.id, MintQuoteState::Paid),
                (untouched.id, MintQuoteState::Unpaid),
            ]
        );
    }

    #[tokio::test]
    async fn live_bolt12_mint_quote_update_suppresses_stale_backfill_and_keeps_streaming() {
        use cdk_common::nut00::KnownMethod;
        use cdk_common::nut17::Kind;
        use cdk_common::PaymentMethod;

        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("database"));
        let pubkey = cdk_common::SecretKey::generate().public_key();
        let mut updated = bolt11_quote(QuoteId::new(), 21);
        updated.payment_method = PaymentMethod::Known(KnownMethod::Bolt12);
        updated.pubkey = Some(pubkey);
        let mut untouched = bolt11_quote(QuoteId::new(), 34);
        untouched.payment_method = PaymentMethod::Known(KnownMethod::Bolt12);
        untouched.pubkey = Some(pubkey);

        let mut tx = db.begin_transaction().await.expect("transaction");
        tx.add_mint_quote(updated.clone())
            .await
            .expect("add updated quote");
        tx.add_mint_quote(untouched.clone())
            .await
            .expect("add untouched quote");
        tx.commit().await.expect("commit");
        for quote in [&updated, &untouched] {
            assert!(db
                .try_update_mint_quote_last_checked(&quote.id, cdk_common::util::unix_time(), 0)
                .await
                .expect("record payment check"));
        }

        let snaps = rotated_snapshots(1).await;
        let signatory = MockSignatory::new(snaps[0].clone());
        let connections = crate::mint::tasks::Operations::new();
        let manager = PubSubManager::with_connections(
            (db, Arc::new(HashMap::new()), Arc::new(signatory)),
            connections.clone(),
        );

        let mut sub = manager
            .subscribe(Params {
                kind: Kind::Bolt12MintQuote,
                filters: vec![updated.id.to_string(), untouched.id.to_string()],
                id: Arc::new(SubId::from("bolt12-mint-quote-backfill")),
            })
            .expect("subscribe");

        manager.mint_quote_payment(&updated, Amount::new(21, CurrencyUnit::Sat));
        timeout(Duration::from_secs(5), connections.wait_idle())
            .await
            .expect("backfill finishes");

        // Multi-payment quotes continue delivering later live payments normally.
        manager.mint_quote_payment(&updated, Amount::new(55, CurrencyUnit::Sat));

        let mut received = Vec::new();
        while let Some(event) = sub.try_recv() {
            let NotificationPayload::MintQuoteBolt12Response(resp) = event.into_inner() else {
                panic!("expected MintQuoteBolt12Response notification");
            };
            received.push((resp.quote, resp.amount_paid));
        }

        assert_eq!(
            received,
            vec![
                (updated.id.clone(), Amount::from(21)),
                (untouched.id, Amount::ZERO),
                (updated.id, Amount::from(55)),
            ]
        );
    }

    #[tokio::test]
    async fn live_melt_quote_update_suppresses_stale_backfill_snapshot() {
        use cdk_common::nut00::KnownMethod;
        use cdk_common::nut17::Kind;
        use cdk_common::PaymentMethod;

        let db: DynMintDatabase =
            Arc::new(cdk_sqlite::mint::memory::empty().await.expect("database"));
        let updated = melt_quote(
            PaymentMethod::Known(KnownMethod::Bolt11),
            MeltQuoteState::Unpaid,
        );
        let untouched = melt_quote(
            PaymentMethod::Known(KnownMethod::Bolt11),
            MeltQuoteState::Unpaid,
        );
        add_melt_quote(&db, updated.clone(), false).await;
        add_melt_quote(&db, untouched.clone(), false).await;

        let snaps = rotated_snapshots(1).await;
        let signatory = MockSignatory::new(snaps[0].clone());
        let connections = crate::mint::tasks::Operations::new();
        let manager = PubSubManager::with_connections(
            (db, Arc::new(HashMap::new()), Arc::new(signatory)),
            connections.clone(),
        );

        let mut sub = manager
            .subscribe(Params {
                kind: Kind::Bolt11MeltQuote,
                filters: vec![updated.id.to_string(), untouched.id.to_string()],
                id: Arc::new(SubId::from("melt-quote-backfill")),
            })
            .expect("subscribe");

        manager.melt_quote_status(
            &updated,
            Some("preimage".to_owned()),
            None,
            MeltQuoteState::Paid,
        );
        timeout(Duration::from_secs(5), connections.wait_idle())
            .await
            .expect("backfill finishes");

        let mut received = Vec::new();
        while let Some(event) = sub.try_recv() {
            let NotificationPayload::MeltQuoteBolt11Response(resp) = event.into_inner() else {
                panic!("expected MeltQuoteBolt11Response notification");
            };
            received.push((resp.quote, resp.state));
        }

        assert_eq!(
            received,
            vec![
                (updated.id, MeltQuoteState::Paid),
                (untouched.id, MeltQuoteState::Unpaid),
            ]
        );
    }
}
