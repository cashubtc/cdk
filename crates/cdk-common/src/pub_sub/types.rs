//! Pubsub Event definition
//!
//! The Pubsub Event defines the Topic struct and how an event can be converted to Topics.

use std::future::Future;
use std::hash::Hash;
use std::pin::Pin;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::Serialize;

use super::Subscriber;

/// Pubsub settings
#[async_trait::async_trait]
pub trait Spec: Send + Sync {
    /// Topic
    type Topic: Send
        + Sync
        + Clone
        + Eq
        + PartialEq
        + Ord
        + PartialOrd
        + Hash
        + Send
        + Sync
        + DeserializeOwned
        + Serialize;

    /// Event
    type Event: Event<Topic = Self::Topic>
        + Send
        + Sync
        + Eq
        + PartialEq
        + DeserializeOwned
        + Serialize;

    /// Subscription Id
    type SubscriptionId: Clone
        + Default
        + Eq
        + PartialEq
        + Ord
        + PartialOrd
        + Hash
        + Send
        + Sync
        + DeserializeOwned
        + Serialize;

    /// Create a new context
    type Context;

    /// Create a new instance from a given context
    fn new_instance(context: Self::Context) -> Arc<Self>
    where
        Self: Sized;

    /// Callback function that is called on new subscriptions, to back-fill optionally the previous
    /// events
    async fn fetch_events(
        self: &Arc<Self>,
        topics: Vec<<Self::Event as Event>::Topic>,
        reply_to: Subscriber<Self>,
    ) where
        Self: Sized;

    /// Builds the back-fill of a new subscription
    ///
    /// Called in place when the subscription is created, while the returned
    /// future runs later in a task of its own. An implementation that has to
    /// decide something at the time of the subscription, rather than whenever
    /// that task first runs, does so here. By default this is
    /// [`fetch_events`](Self::fetch_events).
    fn backfill(
        self: &Arc<Self>,
        topics: Vec<<Self::Event as Event>::Topic>,
        reply_to: Subscriber<Self>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>>
    where
        Self: Sized + 'static,
    {
        let spec = Arc::clone(self);
        Box::pin(async move { spec.fetch_events(topics, reply_to).await })
    }
}

/// Event trait
pub trait Event: Clone + Send + Sync + Eq + PartialEq + DeserializeOwned + Serialize {
    /// Generic Topic
    ///
    /// It should be serializable/deserializable to be stored in the database layer and it should
    /// also be sorted in a BTree for in-memory matching
    type Topic;

    /// To topics
    fn get_topics(&self) -> Vec<Self::Topic>;

    /// Visit the topics this event matches as a slice, avoiding a `Vec`
    /// allocation for single-topic events that override this method.
    fn with_topics<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&[Self::Topic]) -> R,
    {
        let topics = self.get_topics();
        f(&topics)
    }
}
