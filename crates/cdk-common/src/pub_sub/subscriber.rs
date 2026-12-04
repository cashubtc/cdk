//! Active subscription
use std::collections::HashSet;
use std::fmt::Debug;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use parking_lot::RwLock;
use tokio::sync::mpsc;

use super::pubsub::{topic_has_subscriber, Shared, SubReceiver};
use super::{Error, Event, Spec};

/// Subscription request
pub trait SubscriptionRequest {
    /// Topics
    type Topic;

    /// Subscription Id
    type SubscriptionId;

    /// Try to get topics from the request
    fn try_get_topics(&self) -> Result<Vec<Self::Topic>, Error>;

    /// Get the subscription name
    fn subscription_name(&self) -> Arc<Self::SubscriptionId>;
}

/// Active Subscription
#[allow(missing_debug_implementations)]
pub struct ActiveSubscription<S>
where
    S: Spec + 'static,
{
    id: usize,
    name: Arc<S::SubscriptionId>,
    shared: Arc<Shared<S>>,
    subscribed_to: Vec<S::Topic>,
    receiver: Option<SubReceiver<S>>,
}

impl<S> ActiveSubscription<S>
where
    S: Spec + 'static,
{
    /// Creates a new instance
    pub(super) fn new(
        id: usize,
        name: Arc<S::SubscriptionId>,
        shared: Arc<Shared<S>>,
        subscribed_to: Vec<S::Topic>,
        receiver: Option<SubReceiver<S>>,
    ) -> Self {
        Self {
            id,
            name,
            shared,
            subscribed_to,
            receiver,
        }
    }

    /// Receives the next event
    pub async fn recv(&mut self) -> Option<S::Event> {
        self.receiver.as_mut()?.recv().await.map(|(_, event)| event)
    }

    /// Try receive an event or return None right away
    pub fn try_recv(&mut self) -> Option<S::Event> {
        self.receiver
            .as_mut()?
            .try_recv()
            .ok()
            .map(|(_, event)| event)
    }

    /// Get the subscription name
    pub fn name(&self) -> &S::SubscriptionId {
        &self.name
    }
}

impl<S> Drop for ActiveSubscription<S>
where
    S: Spec + 'static,
{
    fn drop(&mut self) {
        let track = self.shared.tracks_topics();
        let mut undemanded = Vec::new();

        {
            let mut topics = self.shared.topics.write();
            for index in self.subscribed_to.drain(..) {
                topics.remove(&(index.clone(), self.id));

                if track && !topic_has_subscriber::<S>(&topics, &index) {
                    undemanded.push(index);
                }
            }

            self.shared.retire_topics(&topics, &undemanded);
        }

        self.shared
            .active_subscribers
            .fetch_sub(1, Ordering::Relaxed);
    }
}

/// Last event handed to a subscriber, and whether it reached the channel.
///
/// An event a full channel refused is offered again rather than deduplicated
/// away, and never counts as delivered.
#[derive(Debug)]
struct LastSend<E> {
    event: E,
    reached: bool,
}

/// Lightweight sink used by producers to send events to subscribers.
///
/// You usually do not construct a `Subscriber` directly — it is provided to you in
/// the [`Spec::fetch_events`] callback so you can backfill a new subscription.
#[derive(Debug)]
pub struct Subscriber<S>
where
    S: Spec + 'static,
{
    subscription: Arc<S::SubscriptionId>,
    inner: mpsc::Sender<(Arc<S::SubscriptionId>, S::Event)>,
    latest: Arc<Mutex<Option<LastSend<S::Event>>>>,
    /// Topics a live event has reached the subscriber on, so a slow backfill
    /// cannot overwrite current state with the state it read before. Per topic
    /// because one subscription covers many, and a live event for one quote
    /// says nothing about whether another quote's backfill is stale.
    live_delivered: Arc<RwLock<HashSet<S::Topic>>>,
    /// Whether this handle carries backfill rather than live events.
    backfill: bool,
}

impl<S> Clone for Subscriber<S>
where
    S: Spec + 'static,
{
    fn clone(&self) -> Self {
        Self {
            subscription: self.subscription.clone(),
            inner: self.inner.clone(),
            latest: self.latest.clone(),
            live_delivered: self.live_delivered.clone(),
            backfill: self.backfill,
        }
    }
}

impl<S> Subscriber<S>
where
    S: Spec + 'static,
{
    /// Create a new instance
    pub fn new(
        subscription: Arc<S::SubscriptionId>,
        inner: &mpsc::Sender<(Arc<S::SubscriptionId>, S::Event)>,
    ) -> Self {
        Self {
            inner: inner.clone(),
            subscription,
            latest: Arc::new(Mutex::new(None)),
            live_delivered: Arc::new(RwLock::new(HashSet::new())),
            backfill: false,
        }
    }

    /// A handle whose sends are dropped, per topic, once live delivery has
    /// reached that topic.
    ///
    /// [`Spec::fetch_events`] may read a database and ping a payment backend,
    /// so it can finish after a live event has already been delivered; sending
    /// its older full state then would present as a state regression.
    pub(super) fn for_backfill(&self) -> Self {
        Self {
            backfill: true,
            ..self.clone()
        }
    }

    /// Send a message
    pub fn send(&self, event: S::Event) {
        let topics = event.get_topics();

        if self.backfill && self.superseded(&topics) {
            return;
        }

        if self.deliver(event) && !self.backfill {
            self.live_delivered.write().extend(topics);
        }
    }

    /// Whether a live event already told the subscriber about one of these
    /// topics, which makes an earlier read of them stale.
    ///
    /// Any rather than all: an event covering several topics is one state, so
    /// live delivery on one of them dates the whole read. The cost is that a
    /// topic on the same event which is not stale loses its backfill too, and
    /// an event cannot be split to keep it.
    fn superseded(&self, topics: &[S::Topic]) -> bool {
        let delivered = self.live_delivered.read();
        topics.iter().any(|topic| delivered.contains(topic))
    }

    /// Hand the event to the subscriber, reporting whether it now holds that
    /// state: either this send reached the channel, or an identical event
    /// already reached it.
    fn deliver(&self, event: S::Event) -> bool {
        let mut latest = if let Ok(reader) = self.latest.lock() {
            reader
        } else {
            return self.try_send(event);
        };

        if let Some(last) = latest.as_ref() {
            if last.reached && last.event == event {
                return true;
            }
        }

        let reached = self.try_send(event.clone());
        *latest = Some(LastSend { event, reached });

        reached
    }

    fn try_send(&self, event: S::Event) -> bool {
        self.inner
            .try_send((self.subscription.to_owned(), event))
            .is_ok()
    }
}
