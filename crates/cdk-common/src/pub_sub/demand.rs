//! What this process wants to receive, for a bus that has to ask for it.
//!
//! A broadcast transport receives every peer's event regardless of what is
//! subscribed locally, so it never reads this. A transport that negotiates with
//! the far side does, and it needs the current set rather than a stream of
//! changes: on reconnect it has to re-subscribe to everything, and a change it
//! already consumed is gone.
//!
//! The set is derived from the subscriber index rather than counted separately.
//! A topic is demanded exactly while that index holds an entry for it, so
//! [`Pubsub`](super::Pubsub) updates this under the same write lock that
//! mutates the index, and the two can never disagree.

use std::collections::BTreeSet;
use std::sync::Arc;

use tokio::sync::watch;

use super::Spec;

/// Demanded topics, owned by a [`Pubsub`](super::Pubsub) that has a bus.
///
/// Absent when no bus is installed, so the in-process path pays nothing for it.
#[allow(missing_debug_implementations)]
pub struct DemandRegistry<S>
where
    S: Spec + 'static,
{
    topics: watch::Sender<Arc<BTreeSet<S::Topic>>>,
}

impl<S> DemandRegistry<S>
where
    S: Spec + 'static,
{
    /// Start with nothing demanded.
    pub(super) fn new() -> Self {
        Self {
            topics: watch::Sender::new(Arc::new(BTreeSet::new())),
        }
    }

    /// A handle a bus can read the set through.
    pub(super) fn handle(&self) -> DemandHandle<S> {
        DemandHandle {
            topics: self.topics.subscribe(),
        }
    }

    /// Record that these topics now have a local subscriber.
    ///
    /// `Arc::make_mut` copies only while a bus holds a snapshot, so the steady
    /// state mutates in place and a snapshot taken mid-change stays coherent.
    pub(super) fn added(&self, topics: &[S::Topic]) {
        if topics.is_empty() {
            return;
        }

        self.topics.send_modify(|set| {
            let set = Arc::make_mut(set);
            for topic in topics {
                set.insert(topic.clone());
            }
        });
    }

    /// Record that these topics no longer have any local subscriber.
    pub(super) fn removed(&self, topics: &[S::Topic]) {
        if topics.is_empty() {
            return;
        }

        self.topics.send_modify(|set| {
            let set = Arc::make_mut(set);
            for topic in topics {
                set.remove(topic);
            }
        });
    }
}

/// Reads the topics this process is subscribed to.
///
/// Each clone tracks changes on its own, so a reconnecting listener and a
/// polling loop can hold one each.
#[allow(missing_debug_implementations)]
pub struct DemandHandle<S>
where
    S: Spec + 'static,
{
    topics: watch::Receiver<Arc<BTreeSet<S::Topic>>>,
}

impl<S> Clone for DemandHandle<S>
where
    S: Spec + 'static,
{
    fn clone(&self) -> Self {
        Self {
            topics: self.topics.clone(),
        }
    }
}

impl<S> DemandHandle<S>
where
    S: Spec + 'static,
{
    /// Every topic currently demanded: what a freshly opened connection
    /// subscribes to, and what a poll iteration asks about.
    pub fn topics(&self) -> Arc<BTreeSet<S::Topic>> {
        self.topics.borrow().clone()
    }

    /// Whether anything is demanded at all, so a bus can stay disconnected
    /// until a subscriber asks for something.
    pub fn is_idle(&self) -> bool {
        self.topics.borrow().is_empty()
    }

    /// Wait for the set to change, then return it.
    ///
    /// `None` once the owning [`Pubsub`](super::Pubsub) is gone, which is a
    /// bus's signal to stop.
    pub async fn changed(&mut self) -> Option<Arc<BTreeSet<S::Topic>>> {
        self.topics.changed().await.ok()?;
        Some(self.topics.borrow_and_update().clone())
    }

    /// Wait until at least one topic is demanded.
    ///
    /// `false` once the owning [`Pubsub`](super::Pubsub) is gone. Lets a bus
    /// open no connection while nothing is subscribed, rather than polling an
    /// empty set.
    pub async fn wait_for_demand(&mut self) -> bool {
        loop {
            if !self.topics.borrow_and_update().is_empty() {
                return true;
            }

            if self.topics.changed().await.is_err() {
                return false;
            }
        }
    }
}
