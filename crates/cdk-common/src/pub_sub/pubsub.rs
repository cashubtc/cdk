//! Pub-sub producer

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

use parking_lot::{RwLock, RwLockWriteGuard};
use tokio::sync::{mpsc, watch};

use super::builder::PubsubBuilder;
use super::bus::Bus;
use super::demand::DemandRegistry;
use super::latest::LatestPerTopic;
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

/// Subscriber index as held while mutating it.
type IndexGuard<'a, S> = RwLockWriteGuard<'a, BTreeMap<(<S as Spec>::Topic, usize), Subscriber<S>>>;

/// State a live subscription keeps reaching for after the [`Pubsub`] that
/// created it may already be gone.
#[allow(missing_debug_implementations)]
pub(super) struct Shared<S>
where
    S: Spec + 'static,
{
    pub(super) topics: TopicTree<S>,
    /// Present only alongside a bus, since nothing else reads demand and
    /// maintaining it costs a range query per subscribed topic.
    pub(super) demand: Option<DemandRegistry<S>>,
    pub(super) latest: Option<Arc<LatestPerTopic<S>>>,
    pub(super) active_subscribers: AtomicUsize,
}

impl<S> Shared<S>
where
    S: Spec + 'static,
{
    /// Whether a topic losing or gaining its last subscriber is worth
    /// computing, so the plain in-process path does not pay for it.
    pub(super) fn tracks_topics(&self) -> bool {
        self.demand.is_some() || self.latest.is_some()
    }

    /// Drop every trace of topics that just lost their last subscriber, while
    /// the index lock is held.
    ///
    /// Released first, a drop could erase a topic that a subscribe arriving
    /// behind it had just re-demanded and re-cached. What is remembered goes
    /// with the last subscriber because the state may move on while nobody is
    /// listening, and the next subscriber must not be handed the stale copy.
    pub(super) fn retire_topics(&self, _index_locked: &IndexGuard<'_, S>, topics: &[S::Topic]) {
        if let Some(latest) = self.latest.as_deref() {
            latest.forget(topics);
        }

        if let Some(demand) = self.demand.as_ref() {
            demand.removed(topics);
        }
    }
}

/// Whether any subscriber is registered for `topic`.
///
/// A topic is demanded exactly while the index holds an entry for it, so this
/// is the one definition of demand and nothing counts it separately.
pub(super) fn topic_has_subscriber<S>(
    index: &BTreeMap<(S::Topic, usize), Subscriber<S>>,
    topic: &S::Topic,
) -> bool
where
    S: Spec + 'static,
{
    index
        .range((topic.clone(), 0)..)
        .next()
        .is_some_and(|((candidate, _), _)| candidate == topic)
}

/// Manager
#[allow(missing_debug_implementations)]
pub struct Pubsub<S>
where
    S: Spec + 'static,
{
    inner: Arc<S>,
    shared: Arc<Shared<S>>,
    bus: Option<Arc<dyn Bus<S>>>,
    unique_subscription_counter: AtomicUsize,
    /// Dropped with this instance, which is what fires every
    /// [`ShutdownSignal`](super::ShutdownSignal) a bus is holding.
    _shutdown: watch::Sender<bool>,
}

impl<S> Pubsub<S>
where
    S: Spec + 'static,
{
    /// Create a new instance, keeping every published event in this process.
    ///
    /// Use [`Pubsub::builder`] to distribute events across instances.
    pub fn new(inner: Arc<S>) -> Self {
        Self::builder(inner).build()
    }

    /// Configure a distribution bus, a latest-event cache, or both.
    pub fn builder(inner: Arc<S>) -> PubsubBuilder<S> {
        PubsubBuilder::new(inner)
    }

    /// Assemble an instance from a configured builder.
    pub(super) fn from_parts(
        inner: Arc<S>,
        shared: Arc<Shared<S>>,
        bus: Option<Arc<dyn Bus<S>>>,
        shutdown: watch::Sender<bool>,
    ) -> Self {
        Self {
            inner,
            shared,
            bus,
            unique_subscription_counter: 0.into(),
            _shutdown: shutdown,
        }
    }

    /// Total number of active subscribers, it is not the number of active topics being subscribed
    pub fn active_subscribers(&self) -> usize {
        self.shared
            .active_subscribers
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Deliver an event to every listener in an already locked index
    ///
    /// The cache is recorded here, while the index lock is still held, or a
    /// subscribe could take the write lock in between, backfill the value this
    /// event replaces and register too late to be delivered it, and a drop
    /// could forget a topic the publisher is about to record. Every path takes
    /// the index before the cache, so there is one order and no cycle.
    fn deliver(
        event: S::Event,
        index_storage: &BTreeMap<(S::Topic, usize), Subscriber<S>>,
        sent: &mut HashSet<usize>,
        latest: Option<&LatestPerTopic<S>>,
    ) {
        event.with_topics(|topics| {
            // `(topic, unique_id)` keys are unique in the BTreeMap, so a
            // single-topic event cannot match the same subscriber twice and
            // pays nothing for the per-event set.
            let deduplicate = topics.len() > 1;
            let mut delivered_topics = Vec::new();
            sent.clear();

            for topic in topics {
                let mut matched = false;

                for ((subscription_index, unique_id), sender) in
                    index_storage.range((topic.clone(), 0)..)
                {
                    if subscription_index.cmp(topic) != Ordering::Equal {
                        break;
                    }
                    matched = true;
                    if deduplicate && !sent.insert(*unique_id) {
                        continue;
                    }
                    sender.send_live(topics, event.clone());
                }

                if matched && latest.is_some() {
                    delivered_topics.push(topic.clone());
                }
            }

            if let Some(latest) = latest {
                latest.record(&delivered_topics, &event);
            }
        });
    }

    /// Publish an event to all listeners
    pub(super) fn publish_internal(
        event: S::Event,
        listeners_index: &TopicTree<S>,
        latest: Option<&LatestPerTopic<S>>,
    ) {
        let index_storage = listeners_index.read();

        Self::deliver(event, &index_storage, &mut HashSet::new(), latest);
    }

    /// Broadcast an event to all listeners before returning
    ///
    /// Handed to the bus first, so peers see this instance's events in the
    /// order it published them, then fanned out locally. Delivery only
    /// performs an index lookup and a non-blocking channel send, so it never
    /// waits on a subscriber. Because delivery completes in place, an
    /// operation that has finished has already handed its events to its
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
        let event = event.into();

        if let Some(bus) = self.bus.as_ref() {
            bus.forward(&event);
        }

        if self.active_subscribers() == 0 {
            // Nobody is listening, there is nothing to deliver
            return;
        }

        Self::publish_internal(event, &self.shared.topics, self.shared.latest.as_deref());
    }

    /// Broadcast a batch of events to all listeners before returning
    ///
    /// The listeners index is locked once for the whole batch: delivery only
    /// performs index lookups and non-blocking channel sends, so it never waits
    /// on a subscriber. The iterator is consumed and its items converted before
    /// the index is locked, and it is not consumed at all when there is nobody
    /// to deliver to and no bus to forward to.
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
        if self.bus.is_none() && self.active_subscribers() == 0 {
            // Nobody is listening and no peer to tell, there is nothing to do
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

        if let Some(bus) = self.bus.as_ref() {
            for event in events.iter() {
                bus.forward(event);
            }
        }

        if self.active_subscribers() == 0 {
            return;
        }

        let latest = self.shared.latest.as_deref();
        let index_storage = self.shared.topics.read();
        let mut sent = HashSet::new();

        for event in events {
            Self::deliver(event, &index_storage, &mut sent, latest);
        }
    }

    /// Broadcast an event to local listeners before returning
    ///
    /// Delivers in-process only and does not reach the bus, so peers never see
    /// it.
    pub fn publish_now<E>(&self, event: E) -> Result<(), Error>
    where
        E: Into<S::Event>,
    {
        let event = event.into();
        Self::publish_internal(event, &self.shared.topics, self.shared.latest.as_deref());
        Ok(())
    }

    /// Register one subscriber against every topic it asked for, reporting back
    /// the topics that had none until now.
    fn register(
        &self,
        index_storage: &mut IndexGuard<'_, S>,
        subscribed_to: &[S::Topic],
        subscription_internal_id: usize,
        sender: &Subscriber<S>,
    ) -> Vec<S::Topic> {
        let track = self.shared.tracks_topics();
        let mut newly_demanded = Vec::new();

        for index in subscribed_to {
            if track && !topic_has_subscriber::<S>(index_storage, index) {
                newly_demanded.push(index.clone());
            }
            index_storage.insert((index.clone(), subscription_internal_id), sender.clone());
        }

        newly_demanded
    }

    /// Replay the cache and announce new demand, both while the index lock is
    /// held.
    ///
    /// Replaying after releasing it would let a live event land between
    /// registering and backfilling, leaving the subscriber on the older full
    /// state; announcing after it would let a subscribe and the drop that
    /// follows it reach the registry out of order, leaving a topic demanded
    /// that nobody is subscribed to.
    fn open_subscription(
        &self,
        _index_locked: &IndexGuard<'_, S>,
        subscribed_to: &[S::Topic],
        newly_demanded: &[S::Topic],
        backfill: &Subscriber<S>,
    ) {
        if let Some(latest) = self.shared.latest.as_deref() {
            for event in latest.backfill(subscribed_to) {
                backfill.send(event);
            }
        }

        if let Some(demand) = self.shared.demand.as_ref() {
            demand.added(newly_demanded);
        }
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
        let mut index_storage = self.shared.topics.write();
        let subscription_internal_id = self
            .unique_subscription_counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let newly_demanded = self.register(
            &mut index_storage,
            &subscribed_to,
            subscription_internal_id,
            &sender,
        );

        self.open_subscription(&index_storage, &subscribed_to, &newly_demanded, &sender);

        // Increment with SeqCst while holding the write lock and before
        // backfill starts, so a publisher committing before backfill reads the
        // store cannot observe active_subscribers == 0 and skip delivery.
        self.shared
            .active_subscribers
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
            self.shared.clone(),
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

/// Closes every live subscription, because this instance is the publish path.
///
/// An [`ActiveSubscription`] holds the index that owns the sender for its own
/// receiver, so one that outlives this drop would hand over the events it
/// already holds and then wait on a publisher that cannot exist.
///
/// Demand closes last, so a bus reads the empty set this leaves behind before
/// it learns that nothing more can arrive.
impl<S> Drop for Pubsub<S>
where
    S: Spec + 'static,
{
    fn drop(&mut self) {
        let mut index_storage = self.shared.topics.write();

        let retired = if self.shared.tracks_topics() {
            let mut topics = index_storage
                .keys()
                .map(|(topic, _)| topic.clone())
                .collect::<Vec<_>>();
            topics.dedup();
            topics
        } else {
            Vec::new()
        };

        index_storage.clear();
        self.shared.retire_topics(&index_storage, &retired);

        if let Some(demand) = self.shared.demand.as_ref() {
            demand.close();
        }
    }
}
