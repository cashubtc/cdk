//! Pub-sub producer

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

use parking_lot::RwLock;
use tokio::sync::mpsc;

use super::subscriber::{ActiveSubscription, SubscriptionRequest};
use super::{Error, Event, Spec, Subscriber};
use crate::task::spawn;

/// Default channel size for subscription buffering
pub const DEFAULT_CHANNEL_SIZE: usize = 10_000;

/// Subscriber Receiver
pub type SubReceiver<S> = mpsc::Receiver<(Arc<<S as Spec>::SubscriptionId>, <S as Spec>::Event)>;

/// Internal Index Tree
pub type TopicTree<T> = Arc<
    RwLock<
        BTreeMap<
            // Index with a subscription unique ID
            (<T as Spec>::Topic, usize),
            Subscriber<T>,
        >,
    >,
>;

/// Manager
#[allow(missing_debug_implementations)]
pub struct Pubsub<S>
where
    S: Spec + 'static,
{
    inner: Arc<S>,
    listeners_topics: TopicTree<S>,
    unique_subscription_counter: AtomicUsize,
    active_subscribers: Arc<AtomicUsize>,
}

impl<S> Pubsub<S>
where
    S: Spec + 'static,
{
    /// Create a new instance
    pub fn new(inner: Arc<S>) -> Self {
        Self {
            inner,
            listeners_topics: Default::default(),
            unique_subscription_counter: 0.into(),
            active_subscribers: Arc::new(0.into()),
        }
    }

    /// Total number of active subscribers, it is not the number of active topics being subscribed
    pub fn active_subscribers(&self) -> usize {
        self.active_subscribers
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Deliver an event to every listener in an already locked index
    fn deliver(
        event: S::Event,
        index_storage: &BTreeMap<(S::Topic, usize), Subscriber<S>>,
        sent: &mut HashSet<usize>,
    ) {
        event.with_topics(|topics| {
            if topics.len() <= 1 {
                // `(topic, unique_id)` keys are unique in the BTreeMap, so a
                // single-topic event cannot match the same subscriber twice.
                let Some(topic) = topics.first() else {
                    return;
                };
                for ((subscription_index, _unique_id), sender) in
                    index_storage.range((topic.clone(), 0)..)
                {
                    if subscription_index.cmp(topic) != Ordering::Equal {
                        break;
                    }
                    sender.send_live(topics, event.clone());
                }
                return;
            }

            sent.clear();
            for topic in topics {
                for ((subscription_index, unique_id), sender) in
                    index_storage.range((topic.clone(), 0)..)
                {
                    if subscription_index.cmp(topic) != Ordering::Equal {
                        break;
                    }
                    if !sent.insert(*unique_id) {
                        continue;
                    }
                    sender.send_live(topics, event.clone());
                }
            }
        });
    }

    /// Publish an event to all listeners
    fn publish_internal(event: S::Event, listeners_index: &TopicTree<S>) {
        let index_storage = listeners_index.read();

        Self::deliver(event, &index_storage, &mut HashSet::new());
    }

    /// Broadcast an event to all listeners before returning
    ///
    /// Delivery only performs an index lookup and a non-blocking channel send,
    /// so it never waits on a subscriber. Because delivery completes in place,
    /// an operation that has finished has already handed its events to its
    /// subscribers.
    ///
    /// # Ordering
    ///
    /// Calls made one after the other deliver their events in that order.
    /// Concurrent publishers are not ordered relative to each other, and the
    /// initial events of a new subscription are sent by a separate task, so
    /// they may interleave with events published while it is being set up.
    pub fn publish<E>(&self, event: E)
    where
        E: Into<S::Event>,
    {
        if self.active_subscribers() == 0 {
            // Nobody is listening, there is nothing to deliver
            return;
        }

        Self::publish_internal(event.into(), &self.listeners_topics);
    }

    /// Broadcast a batch of events to all listeners before returning
    ///
    /// The listeners index is locked once for the whole batch: delivery only
    /// performs index lookups and non-blocking channel sends, so it never waits
    /// on a subscriber. The iterator is consumed and its items converted before
    /// the index is locked, and it is not consumed at all when there are no
    /// active subscribers.
    ///
    /// # Ordering
    ///
    /// Events within a batch are delivered in iteration order, and batches
    /// published one after the other are delivered in that order. Concurrent
    /// publishers may interleave with a batch, see [`Pubsub::publish`].
    pub fn publish_many<I, E>(&self, events: I)
    where
        I: IntoIterator<Item = E>,
        E: Into<S::Event>,
    {
        if self.active_subscribers() == 0 {
            // Nobody is listening, there is nothing to deliver
            return;
        }

        // Run the caller's iterator and conversions before taking the lock, so
        // that code we do not control never runs while the index is locked
        let events = events
            .into_iter()
            .map(Into::into)
            .collect::<Vec<S::Event>>();

        if events.is_empty() {
            return;
        }

        let index_storage = self.listeners_topics.read();
        let mut sent = HashSet::new();

        for event in events {
            Self::deliver(event, &index_storage, &mut sent);
        }
    }

    /// Broadcast an event to all listeners before returning
    pub fn publish_now<E>(&self, event: E) -> Result<(), Error>
    where
        E: Into<S::Event>,
    {
        self.publish(event);
        Ok(())
    }

    /// Subscribe proving custom sender/receiver mpsc
    pub fn subscribe_with<I>(
        &self,
        request: I,
        sender: &mpsc::Sender<(Arc<I::SubscriptionId>, S::Event)>,
        receiver: Option<SubReceiver<S>>,
    ) -> Result<ActiveSubscription<S>, Error>
    where
        I: SubscriptionRequest<
            Topic = <S::Event as Event>::Topic,
            SubscriptionId = S::SubscriptionId,
        >,
    {
        let subscription_name = request.subscription_name();
        let subscribed_to = request.try_get_topics()?;
        let sender = Subscriber::new(subscription_name.clone(), sender);
        sender.start_backfill(&subscribed_to);
        let mut index_storage = self.listeners_topics.write();
        let subscription_internal_id = self
            .unique_subscription_counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        for index in subscribed_to.iter() {
            index_storage.insert((index.clone(), subscription_internal_id), sender.clone());
        }

        // Increment with SeqCst while holding the write lock and before
        // backfill starts, so a publisher committing before backfill reads the
        // store cannot observe active_subscribers == 0 and skip delivery.
        self.active_subscribers
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        drop(index_storage);

        // The back-fill is not tied to the subscription. It may be the one
        // that learns of a state change and tells every other subscriber, so
        // it runs to its end even if this subscription is dropped first.
        let backfill = self.inner.backfill(subscribed_to.clone(), sender.clone());
        spawn(async move {
            backfill.await;
            sender.finish_backfill();
        });

        Ok(ActiveSubscription::new(
            subscription_internal_id,
            subscription_name,
            self.active_subscribers.clone(),
            self.listeners_topics.clone(),
            subscribed_to,
            receiver,
        ))
    }

    /// Subscribe
    pub fn subscribe<I>(&self, request: I) -> Result<ActiveSubscription<S>, Error>
    where
        I: SubscriptionRequest<
            Topic = <S::Event as Event>::Topic,
            SubscriptionId = S::SubscriptionId,
        >,
    {
        let (sender, receiver) = mpsc::channel(DEFAULT_CHANNEL_SIZE);
        self.subscribe_with(request, &sender, Some(receiver))
    }
}
