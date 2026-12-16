//! Active subscription
use std::collections::HashSet;
use std::fmt;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use parking_lot::Mutex;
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

/// Retires only the topics this subscription still holds in the index.
///
/// [`Pubsub`](super::Pubsub) clears the index in its own drop, and one request
/// can name a topic two times, so a topic that the index no longer holds is
/// already retired and must not be retired again.
impl<S> Drop for ActiveSubscription<S>
where
    S: Spec + 'static,
{
    fn drop(&mut self) {
        let track = self.shared.tracks_topics();
        let mut undemanded = Vec::new();

        let mut topics = self.shared.topics.write();
        for index in self.subscribed_to.drain(..) {
            if topics.remove(&(index.clone(), self.id)).is_none() {
                continue;
            }

            if track && !topic_has_subscriber::<S>(&topics, &index) {
                undemanded.push(index);
            }
        }

        self.shared.retire_topics(&topics, &undemanded);

        // Decrement while holding the write lock and with SeqCst so publishers
        // checking active_subscribers() synchronize with index removal.
        self.shared
            .active_subscribers
            .fetch_sub(1, Ordering::SeqCst);
    }
}

/// Lightweight sink used by producers to send events to subscribers.
///
/// You usually do not construct a `Subscriber` directly — it is provided to you in
/// the [`Spec::fetch_events`] callback so you can backfill a new subscription.
pub struct Subscriber<S>
where
    S: Spec + 'static,
{
    subscription: Arc<S::SubscriptionId>,
    inner: mpsc::Sender<(Arc<S::SubscriptionId>, S::Event)>,
    delivery: Arc<Mutex<DeliveryState<S>>>,
}

struct DeliveryState<S: Spec> {
    latest: Option<S::Event>,
    snapshot_topics: Option<HashSet<S::Topic>>,
}

impl<S> fmt::Debug for Subscriber<S>
where
    S: Spec + 'static,
    S::SubscriptionId: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subscriber")
            .field("subscription", &self.subscription)
            .finish_non_exhaustive()
    }
}

impl<S> Clone for Subscriber<S>
where
    S: Spec + 'static,
{
    fn clone(&self) -> Self {
        Self {
            subscription: self.subscription.clone(),
            inner: self.inner.clone(),
            delivery: self.delivery.clone(),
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
            delivery: Arc::new(Mutex::new(DeliveryState {
                latest: None,
                snapshot_topics: None,
            })),
        }
    }

    /// Send a message
    pub fn send(&self, event: S::Event) {
        self.enqueue(&mut self.delivery.lock(), event);
    }

    /// Queue a backfill snapshot unless it has been superseded.
    ///
    /// While the subscription is backfilling, the snapshot is dropped when a live event has
    /// already been queued for every subscribed topic it covers, so an older snapshot read
    /// concurrently cannot follow a live update.
    pub fn send_snapshot(&self, event: S::Event) {
        let mut delivery = self.delivery.lock();
        if let Some(pending) = &delivery.snapshot_topics {
            if !event.with_topics(|topics| topics.iter().any(|topic| pending.contains(topic))) {
                return;
            }
        }
        self.enqueue(&mut delivery, event);
    }

    pub(super) fn start_backfill(&self, topics: &[S::Topic]) {
        self.delivery.lock().snapshot_topics = Some(topics.iter().cloned().collect());
    }

    pub(super) fn finish_backfill(&self) {
        self.delivery.lock().snapshot_topics = None;
    }

    pub(super) fn send_live(&self, topics: &[S::Topic], event: S::Event) {
        let mut delivery = self.delivery.lock();
        if self.enqueue(&mut delivery, event) {
            if let Some(snapshot_topics) = &mut delivery.snapshot_topics {
                for topic in topics {
                    snapshot_topics.remove(topic);
                }
            }
        }
    }

    fn enqueue(&self, delivery: &mut DeliveryState<S>, event: S::Event) -> bool {
        if delivery.latest.as_ref() == Some(&event) {
            return true;
        }
        let Ok(permit) = self.inner.try_reserve() else {
            return false;
        };
        delivery.latest = Some(event.clone());
        permit.send((self.subscription.clone(), event));
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::mpsc;

    use super::Subscriber;
    use crate::pub_sub::test::{CustomPubSub, IndexTest, Message};

    #[test]
    fn deduplicated_live_event_still_marks_topics_superseded() {
        let (tx, mut rx) = mpsc::channel(8);
        let sub = Subscriber::<CustomPubSub>::new(Arc::new("sub".to_owned()), &tx);
        let current = Message { foo: 2, bar: 4 };
        let stale_bar = Message { foo: 9, bar: 4 };

        sub.start_backfill(&[IndexTest::Foo(2), IndexTest::Bar(4)]);
        sub.send_snapshot(current.clone());
        // Live publish of the same event is deduplicated against `latest`,
        // and must still supersede pending snapshots on all of its topics.
        sub.send_live(&[IndexTest::Foo(2), IndexTest::Bar(4)], current.clone());
        sub.send_snapshot(stale_bar);
        sub.finish_backfill();

        assert_eq!(rx.try_recv().ok().map(|(_, msg)| msg), Some(current));
        assert!(rx.try_recv().is_err());
    }
}
