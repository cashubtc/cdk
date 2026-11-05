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
//!
//! Each topic carries the epoch of the demand it is under. Two changes can
//! reach the set before a bus wakes, so a topic that lost its last subscriber
//! and gained a new one looks like a topic that stayed demanded. The new
//! subscriber was given none of what the retired one was told. The far side may
//! never send another event, so a bus must ask for that topic again.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::watch;

use super::Spec;

/// Every demanded topic with the epoch of the demand it is under.
type Demanded<S> = Arc<BTreeMap<<S as Spec>::Topic, u64>>;

/// Demanded topics, owned by a [`Pubsub`](super::Pubsub) that has a bus.
///
/// Absent when no bus is installed, so the in-process path pays nothing for it.
#[allow(missing_debug_implementations)]
pub struct DemandRegistry<S>
where
    S: Spec + 'static,
{
    /// Taken by [`DemandRegistry::close`], so a bus can tell the end of demand
    /// from a set that is merely empty.
    topics: Mutex<Option<watch::Sender<Demanded<S>>>>,
    /// Kept so [`DemandRegistry::handle`] does not need the sender, which the
    /// close may already have taken.
    reader: watch::Receiver<Demanded<S>>,
    next_epoch: AtomicU64,
}

impl<S> DemandRegistry<S>
where
    S: Spec + 'static,
{
    /// Start with nothing demanded.
    pub(super) fn new() -> Self {
        let (sender, reader) = watch::channel(Arc::new(BTreeMap::new()));

        Self {
            topics: Mutex::new(Some(sender)),
            reader,
            next_epoch: AtomicU64::new(0),
        }
    }

    /// A handle a bus can read the set through.
    pub(super) fn handle(&self) -> DemandHandle<S> {
        DemandHandle {
            topics: self.reader.clone(),
        }
    }

    /// Release every bus that waits on the set, because the owning
    /// [`Pubsub`](super::Pubsub) is gone.
    ///
    /// A retained [`ActiveSubscription`](super::ActiveSubscription) keeps this
    /// registry alive past that drop, so the sender must go on command and not
    /// with the last handle.
    pub(super) fn close(&self) {
        self.topics.lock().take();
    }

    /// Record that these topics now have a local subscriber.
    ///
    /// A topic reaches this only as it gains its first subscriber, so each
    /// insert takes an epoch that no earlier demand used. `Arc::make_mut`
    /// copies only while a bus holds a snapshot, so the steady state mutates in
    /// place and a snapshot taken mid-change stays coherent.
    pub(super) fn added(&self, topics: &[S::Topic]) {
        if topics.is_empty() {
            return;
        }

        let guard = self.topics.lock();
        let Some(sender) = guard.as_ref() else {
            return;
        };

        sender.send_modify(|demanded| {
            let demanded = Arc::make_mut(demanded);
            for topic in topics {
                demanded.insert(
                    topic.clone(),
                    self.next_epoch.fetch_add(1, Ordering::Relaxed),
                );
            }
        });
    }

    /// Record that these topics no longer have any local subscriber.
    pub(super) fn removed(&self, topics: &[S::Topic]) {
        if topics.is_empty() {
            return;
        }

        let guard = self.topics.lock();
        let Some(sender) = guard.as_ref() else {
            return;
        };

        sender.send_modify(|demanded| {
            let demanded = Arc::make_mut(demanded);
            for topic in topics {
                demanded.remove(topic);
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
    topics: watch::Receiver<Demanded<S>>,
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
    /// Every topic currently demanded, with the epoch of its current demand:
    /// what a freshly opened connection subscribes to, and what a poll
    /// iteration asks about.
    ///
    /// A topic whose epoch moved is a different demand from the one a bus
    /// already answered, and has to be asked for again.
    pub fn topics(&self) -> Arc<BTreeMap<S::Topic, u64>> {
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
    pub async fn changed(&mut self) -> Option<Arc<BTreeMap<S::Topic, u64>>> {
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
