//! Types the shared pub/sub suite is written against.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::pub_sub::{Error, Event, Spec, Subscriber, SubscriptionRequest};

/// Event used by the shared test suite.
#[derive(Clone, Debug, Serialize, Eq, PartialEq, Deserialize)]
pub struct Message {
    /// First topic key.
    pub foo: u64,
    /// Second topic key.
    pub bar: u64,
}

/// Topic index for [`Message`].
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Deserialize, Serialize)]
pub enum IndexTest {
    /// Matches [`Message::foo`].
    Foo(u64),
    /// Matches [`Message::bar`].
    Bar(u64),
}

impl Event for Message {
    type Topic = IndexTest;

    fn get_topics(&self) -> Vec<Self::Topic> {
        vec![IndexTest::Foo(self.foo), IndexTest::Bar(self.bar)]
    }
}

/// Minimal [`Spec`] backing the shared suite.
///
/// Keeps the latest value per topic in memory so `fetch_events` has something
/// to backfill a new subscription from.
#[derive(Debug)]
pub struct CustomPubSub {
    /// Latest value seen per topic.
    pub storage: Arc<RwLock<HashMap<IndexTest, Message>>>,
    /// Parks `fetch_events` between reading the store and replying, so a test
    /// can publish a live event while a backfill is in flight.
    pub backfill_gate: Option<(Notify, Notify)>,
}

#[async_trait::async_trait]
impl Spec for CustomPubSub {
    type Topic = IndexTest;

    type Event = Message;

    type SubscriptionId = String;

    type Context = ();

    fn new_instance(_context: Self::Context) -> Arc<Self>
    where
        Self: Sized,
    {
        Arc::new(Self {
            storage: Default::default(),
            backfill_gate: None,
        })
    }

    async fn fetch_events(
        self: &Arc<Self>,
        topics: Vec<<Self::Event as Event>::Topic>,
        reply_to: Subscriber<Self>,
    ) where
        Self: Sized,
    {
        let snapshots = {
            let storage = self.storage.read().unwrap();
            topics
                .into_iter()
                .filter_map(|topic| storage.get(&topic).cloned())
                .collect::<Vec<_>>()
        };

        if let Some((ready, resume)) = &self.backfill_gate {
            ready.notify_one();
            resume.notified().await;
        }

        for value in snapshots {
            reply_to.send_snapshot(value);
        }
    }
}

/// A [`Spec`] with nothing to backfill from, like a wallet subscribed to a
/// remote mint.
#[derive(Debug)]
pub struct StorelessPubSub;

#[async_trait::async_trait]
impl Spec for StorelessPubSub {
    type Topic = IndexTest;

    type Event = Message;

    type SubscriptionId = String;

    type Context = ();

    fn new_instance(_context: Self::Context) -> Arc<Self>
    where
        Self: Sized,
    {
        Arc::new(Self)
    }

    async fn fetch_events(
        self: &Arc<Self>,
        _topics: Vec<<Self::Event as Event>::Topic>,
        _reply_to: Subscriber<Self>,
    ) where
        Self: Sized,
    {
    }
}

/// Subscription request over [`IndexTest`].
#[derive(Debug, Clone)]
pub enum SubscriptionReq {
    /// Subscribe to an [`IndexTest::Foo`] topic.
    Foo(u64),
    /// Subscribe to an [`IndexTest::Bar`] topic.
    Bar(u64),
    /// Subscribe to several [`IndexTest::Foo`] topics at once, the way a
    /// wallet watches a batch of quotes under one subscription.
    Foos(Vec<u64>),
    /// Subscribe to one topic of each kind, so an event can match a
    /// subscription twice.
    Both(u64, u64),
}

impl SubscriptionRequest for SubscriptionReq {
    type Topic = IndexTest;

    type SubscriptionId = String;

    fn try_get_topics(&self) -> Result<Vec<Self::Topic>, Error> {
        Ok(match self {
            SubscriptionReq::Bar(n) => vec![IndexTest::Bar(*n)],
            SubscriptionReq::Foo(n) => vec![IndexTest::Foo(*n)],
            SubscriptionReq::Foos(ns) => ns.iter().copied().map(IndexTest::Foo).collect(),
            SubscriptionReq::Both(foo_key, bar_key) => {
                vec![IndexTest::Foo(*foo_key), IndexTest::Bar(*bar_key)]
            }
        })
    }

    fn subscription_name(&self) -> Arc<Self::SubscriptionId> {
        Arc::new("test".to_owned())
    }
}

/// Subscription request whose topic resolution always fails, for the
/// error-path tests.
#[derive(Debug, Clone)]
pub struct FailingSubscriptionReq;

impl SubscriptionRequest for FailingSubscriptionReq {
    type Topic = IndexTest;

    type SubscriptionId = String;

    fn try_get_topics(&self) -> Result<Vec<Self::Topic>, Error> {
        Err(Error::ParsingError("intentional failure".to_string()))
    }

    fn subscription_name(&self) -> Arc<Self::SubscriptionId> {
        Arc::new("failing-sub".to_owned())
    }
}
