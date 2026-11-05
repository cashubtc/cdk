//! Assembling a [`Pubsub`] with a bus, a latest-event cache, or neither.

use std::sync::Arc;

use super::bus::{Bus, BusContext, LocalDelivery, ShutdownSignal};
use super::demand::DemandRegistry;
use super::latest::LatestPerTopic;
use super::pubsub::{Shared, TopicTree};
use super::{Pubsub, Spec};

/// Builds a bus once the subscriber index it delivers into exists.
type BuildBus<S> = Box<dyn FnOnce(BusContext<S>) -> Arc<dyn Bus<S>>>;

/// Configures a [`Pubsub`] before anything can subscribe to it.
#[allow(missing_debug_implementations)]
pub struct PubsubBuilder<S>
where
    S: Spec + 'static,
{
    inner: Arc<S>,
    bus: Option<BuildBus<S>>,
    latest_cache: bool,
}

impl<S> PubsubBuilder<S>
where
    S: Spec + 'static,
{
    /// Start from the defaults: everything in-process, no cache.
    pub(super) fn new(inner: Arc<S>) -> Self {
        Self {
            inner,
            bus: None,
            latest_cache: false,
        }
    }

    /// Distribute published events through a bus.
    ///
    /// `build` is a closure rather than a ready bus because the handles in
    /// [`BusContext`] only exist once the subscriber index does, and a bus that
    /// talks to peers spawns its own tasks at that point.
    pub fn with_bus<F>(mut self, build: F) -> Self
    where
        F: FnOnce(BusContext<S>) -> Arc<dyn Bus<S>> + 'static,
    {
        self.bus = Some(Box::new(build));
        self
    }

    /// Remember the latest event per subscribed topic and replay it to a new
    /// subscriber.
    ///
    /// For a [`Spec`] with no authoritative store to read in
    /// [`Spec::fetch_events`]; one that has a store should read it there
    /// instead.
    pub fn with_latest_cache(mut self) -> Self {
        self.latest_cache = true;
        self
    }

    /// Build it.
    pub fn build(self) -> Pubsub<S> {
        let latest = self
            .latest_cache
            .then(|| Arc::new(LatestPerTopic::<S>::new()));
        let topics: TopicTree<S> = Default::default();
        let (shutdown_sender, shutdown) = ShutdownSignal::new();

        let (demand, bus) = match self.bus {
            Some(build) => {
                let registry = DemandRegistry::new();
                let context = BusContext::new(
                    LocalDelivery::new(topics.clone(), latest.clone()),
                    registry.handle(),
                    shutdown,
                );
                (Some(registry), Some(build(context)))
            }
            None => (None, None),
        };

        let shared = Arc::new(Shared {
            topics,
            demand,
            latest,
            active_subscribers: 0.into(),
        });

        Pubsub::from_parts(self.inner, shared, bus, shutdown_sender)
    }
}
