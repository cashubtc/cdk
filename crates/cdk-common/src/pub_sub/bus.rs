//! The seam between publishing an event and fanning it out.
//!
//! Distribution is a cross-cutting concern, so it sits behind one trait rather
//! than at each of the publish call sites. The default is no bus at all, which
//! is the in-process behavior every release has had; a bus is opted into
//! through [`Pubsub::builder`](super::Pubsub::builder).
//!
//! Local fan-out is deliberately not a bus concern.
//! [`Pubsub::publish`](super::Pubsub::publish) delivers to this process's
//! subscribers whether or not a bus is installed, so an implementation cannot
//! break local delivery, and none of them repeat it. A bus is asked only about
//! the half it owns: handing an event to peers, and injecting peers' events
//! back through [`LocalDelivery`].

use std::sync::Arc;

use tokio::sync::watch;

use super::demand::DemandHandle;
use super::latest::LatestPerTopic;
use super::pubsub::{Pubsub, TopicTree};
use super::Spec;

/// Carries locally published events to peer instances.
///
/// The implementation owns its connection, wire format, reconnects and payload
/// limits. It is built from a [`BusContext`], which is where the handles it
/// needs come from.
pub trait Bus<S>: Send + Sync
where
    S: Spec + 'static,
{
    /// Hand an event published on this instance to peers.
    ///
    /// Called synchronously inside
    /// [`Pubsub::publish`](super::Pubsub::publish), so an implementation
    /// enqueues and returns rather than awaiting the wire; enqueuing in the
    /// calling thread is what fixes the order peers observe for this origin.
    ///
    /// Forwarding nothing by default, for an ingress-only bus whose far side
    /// never receives anything from this process.
    fn forward(&self, _event: &S::Event) {}
}

/// Handles a [`Bus`] is built with.
///
/// They only exist once the subscriber index does, which is why a bus is built
/// through a closure rather than passed in already constructed. A bus spawns
/// its own tasks at that point.
#[allow(missing_debug_implementations)]
pub struct BusContext<S>
where
    S: Spec + 'static,
{
    delivery: LocalDelivery<S>,
    demand: DemandHandle<S>,
    shutdown: ShutdownSignal,
}

impl<S> BusContext<S>
where
    S: Spec + 'static,
{
    /// Assemble a context for a bus under construction.
    pub(super) fn new(
        delivery: LocalDelivery<S>,
        demand: DemandHandle<S>,
        shutdown: ShutdownSignal,
    ) -> Self {
        Self {
            delivery,
            demand,
            shutdown,
        }
    }

    /// Sink for events arriving from peers.
    pub fn delivery(&self) -> LocalDelivery<S> {
        self.delivery.clone()
    }

    /// What this process is subscribed to, for a bus that has to ask the far
    /// side for it.
    pub fn demand(&self) -> DemandHandle<S> {
        self.demand.clone()
    }

    /// Resolves when the owning [`Pubsub`] is dropped, to pass to
    /// [`SupervisedStream::supervise`](crate::stream::SupervisedStream::supervise).
    pub fn shutdown(&self) -> ShutdownSignal {
        self.shutdown.clone()
    }
}

/// Resolves when the [`Pubsub`] a bus belongs to goes away.
#[derive(Debug, Clone)]
pub struct ShutdownSignal {
    stop: watch::Receiver<bool>,
}

impl ShutdownSignal {
    /// Pair a signal with the sender whose drop fires it.
    pub(super) fn new() -> (watch::Sender<bool>, Self) {
        let (sender, stop) = watch::channel(false);
        (sender, Self { stop })
    }

    /// Wait for shutdown.
    ///
    /// The sender going away is itself the signal, so a closed channel ends the
    /// wait exactly like a flag set to true.
    pub async fn wait(mut self) {
        while self.stop.changed().await.is_ok() {
            if *self.stop.borrow() {
                return;
            }
        }
    }
}

/// Delivers an event into this process's subscriber set.
///
/// Peer events and locally published events reach subscribers through this one
/// fan-out, so nothing downstream can tell them apart. Cheap to clone: it wraps
/// the shared subscriber index.
#[allow(missing_debug_implementations)]
pub struct LocalDelivery<S>
where
    S: Spec + 'static,
{
    listeners_topics: TopicTree<S>,
    latest: Option<Arc<LatestPerTopic<S>>>,
}

impl<S> Clone for LocalDelivery<S>
where
    S: Spec + 'static,
{
    fn clone(&self) -> Self {
        Self {
            listeners_topics: self.listeners_topics.clone(),
            latest: self.latest.clone(),
        }
    }
}

impl<S> LocalDelivery<S>
where
    S: Spec + 'static,
{
    /// Bind a handle to one subscriber index.
    pub(super) fn new(
        listeners_topics: TopicTree<S>,
        latest: Option<Arc<LatestPerTopic<S>>>,
    ) -> Self {
        Self {
            listeners_topics,
            latest,
        }
    }

    /// Fan an event out to matching in-process subscribers.
    pub fn deliver(&self, event: S::Event) {
        Pubsub::<S>::publish_internal(event, &self.listeners_topics, self.latest.as_deref());
    }
}
