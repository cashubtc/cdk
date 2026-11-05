//! Pub-sub producer

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

use parking_lot::{RwLock, RwLockWriteGuard};
use tokio::sync::{mpsc, watch};

use super::builder::PubsubBuilder;
use super::bus::{Bus, LocalDelivery};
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
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Handle that delivers an event into this instance's subscriber set.
    fn delivery(&self) -> LocalDelivery<S> {
        LocalDelivery::new(self.shared.topics.clone(), self.shared.latest.clone())
    }

    /// Publish an event to all listeners
    ///
    /// The cache is recorded while the index lock is still held, or a
    /// subscribe could take the write lock in between, backfill the value this
    /// event replaces and register too late to be delivered it, and a drop
    /// could forget a topic the publisher is about to record. Every path takes
    /// the index before the cache, so there is one order and no cycle.
    #[inline(always)]
    pub(super) fn publish_internal(
        event: S::Event,
        listeners_index: &TopicTree<S>,
        latest: Option<&LatestPerTopic<S>>,
    ) {
        let mut delivered_topics = Vec::new();
        let index_storage = listeners_index.read();

        let mut sent = HashSet::new();
        for topic in event.get_topics() {
            let mut matched = false;

            for ((subscription_index, unique_id), sender) in
                index_storage.range((topic.clone(), 0)..)
            {
                if subscription_index.cmp(&topic) != Ordering::Equal {
                    break;
                }
                matched = true;
                if sent.contains(&unique_id) {
                    continue;
                }
                sent.insert(unique_id);
                sender.send(event.clone());
            }

            if matched && latest.is_some() {
                delivered_topics.push(topic);
            }
        }

        if let Some(latest) = latest {
            latest.record(&delivered_topics, &event);
        }
    }

    /// Broadcast an event to all listeners
    ///
    /// Handed to the bus first and in the calling thread, so peers see this
    /// instance's events in the order it published them, then fanned out
    /// locally on a spawned task so a publisher never waits on a subscriber.
    #[inline(always)]
    pub fn publish<E>(&self, event: E)
    where
        E: Into<S::Event>,
    {
        let event = event.into();

        if let Some(bus) = self.bus.as_ref() {
            bus.forward(&event);
        }

        let delivery = self.delivery();
        spawn(async move {
            delivery.deliver(event);
        });
    }

    /// Broadcast an event to local listeners right away, blocking the current thread
    ///
    /// Delivers in-process only and does not reach the bus, so peers never see
    /// it. It exists for synchronous delivery in tests.
    #[inline(always)]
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
    #[inline(always)]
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
        let mut index_storage = self.shared.topics.write();
        let subscription_internal_id = self
            .unique_subscription_counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        self.shared
            .active_subscribers
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let newly_demanded = self.register(
            &mut index_storage,
            &subscribed_to,
            subscription_internal_id,
            &sender,
        );

        let backfill_sender = sender.for_backfill();
        self.open_subscription(
            &index_storage,
            &subscribed_to,
            &newly_demanded,
            &backfill_sender,
        );
        drop(index_storage);

        let inner = self.inner.clone();
        let subscribed_to_for_spawn = subscribed_to.clone();

        spawn(async move {
            inner
                .fetch_events(subscribed_to_for_spawn, backfill_sender)
                .await;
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
