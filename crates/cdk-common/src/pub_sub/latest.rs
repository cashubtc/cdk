//! Latest event per topic, for a [`Spec`] whose truth lives elsewhere.
//!
//! The mint reads authoritative state in [`Spec::fetch_events`] and does not
//! need this. A wallet has no local store, so without it a second subscriber to
//! a topic sees nothing until the next live event, however long that is. What
//! the last subscriber was told is the best backfill available.
//!
//! Entries are dropped once a topic has no subscriber left, so a new subscriber
//! is never handed a state that may have moved on while nobody was listening.

use std::collections::HashMap;

use parking_lot::RwLock;

use super::Spec;

/// Remembers the last event delivered for each subscribed topic.
#[allow(missing_debug_implementations)]
pub struct LatestPerTopic<S>
where
    S: Spec + 'static,
{
    events: RwLock<HashMap<S::Topic, S::Event>>,
}

impl<S> LatestPerTopic<S>
where
    S: Spec + 'static,
{
    /// Start empty.
    pub(super) fn new() -> Self {
        Self {
            events: RwLock::new(HashMap::new()),
        }
    }

    /// Remember `event` for each topic it was actually delivered on.
    ///
    /// Only delivered topics, so an event matching several topics does not
    /// cache itself under one nobody is subscribed to.
    pub(super) fn record(&self, topics: &[S::Topic], event: &S::Event) {
        if topics.is_empty() {
            return;
        }

        let mut events = self.events.write();
        for topic in topics {
            events.insert(topic.clone(), event.clone());
        }
    }

    /// What a new subscriber to these topics should be told first.
    pub(super) fn backfill(&self, topics: &[S::Topic]) -> Vec<S::Event> {
        let events = self.events.read();

        topics
            .iter()
            .filter_map(|topic| events.get(topic).cloned())
            .collect()
    }

    /// Forget these topics, called as each loses its last subscriber.
    pub(super) fn forget(&self, topics: &[S::Topic]) {
        if topics.is_empty() {
            return;
        }

        let mut events = self.events.write();
        for topic in topics {
            events.remove(topic);
        }
    }
}
