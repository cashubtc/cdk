//! Active subscription
use core::pin::pin;
use std::fmt::Debug;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use futures::future;
use tokio::sync::{mpsc, watch};

use super::pubsub::{SubReceiver, TopicTree};
use super::{Error, Spec};

/// Subscription request
pub trait SubscriptionRequest {
    /// Topics
    type Topic;

    /// Subscription Id
    type SubscriptionId;

    /// Try to get topics from the request
    fn try_get_topics(&self) -> Result<Vec<Self::Topic>, Error>;

    /// Get the subscription name
    fn subscription_name(&self) -> Arc<Self::SubscriptionId>;
}

/// Active Subscription
#[allow(missing_debug_implementations)]
pub struct ActiveSubscription<S>
where
    S: Spec + 'static,
{
    id: usize,
    name: Arc<S::SubscriptionId>,
    active_subscribers: Arc<AtomicUsize>,
    topics: TopicTree<S>,
    subscribed_to: Vec<S::Topic>,
    receiver: Option<SubReceiver<S>>,
    cancel: Option<watch::Sender<bool>>,
}

impl<S> ActiveSubscription<S>
where
    S: Spec + 'static,
{
    /// Creates a new instance
    pub fn new(
        id: usize,
        name: Arc<S::SubscriptionId>,
        active_subscribers: Arc<AtomicUsize>,
        topics: TopicTree<S>,
        subscribed_to: Vec<S::Topic>,
        receiver: Option<SubReceiver<S>>,
    ) -> Self {
        Self {
            id,
            name,
            active_subscribers,
            subscribed_to,
            topics,
            receiver,
            cancel: None,
        }
    }

    pub(super) fn with_cancel(mut self, cancel: watch::Sender<bool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Receives the next event
    pub async fn recv(&mut self) -> Option<S::Event> {
        self.receiver.as_mut()?.recv().await.map(|(_, event)| event)
    }

    /// Try receive an event or return None right away
    pub fn try_recv(&mut self) -> Option<S::Event> {
        self.receiver
            .as_mut()?
            .try_recv()
            .ok()
            .map(|(_, event)| event)
    }

    /// Get the subscription name
    pub fn name(&self) -> &S::SubscriptionId {
        &self.name
    }
}

impl<S> Drop for ActiveSubscription<S>
where
    S: Spec + 'static,
{
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(true);
        }

        // remove the listener
        let mut topics = self.topics.write();
        for index in self.subscribed_to.drain(..) {
            topics.remove(&(index, self.id));
        }

        // decrement the number of active subscribers
        self.active_subscribers
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Lightweight sink used by producers to send events to subscribers.
///
/// You usually do not construct a `Subscriber` directly — it is provided to you in
/// the [`Spec::fetch_events`] callback so you can backfill a new subscription.
#[derive(Debug)]
pub struct Subscriber<S>
where
    S: Spec + 'static,
{
    subscription: Arc<S::SubscriptionId>,
    inner: mpsc::Sender<(Arc<S::SubscriptionId>, S::Event)>,
    latest: Arc<Mutex<Option<S::Event>>>,
    cancelled: Option<watch::Receiver<bool>>,
}

impl<S> Clone for Subscriber<S>
where
    S: Spec + 'static,
{
    fn clone(&self) -> Self {
        Self {
            subscription: self.subscription.clone(),
            inner: self.inner.clone(),
            latest: self.latest.clone(),
            cancelled: self.cancelled.clone(),
        }
    }
}

impl<S> Subscriber<S>
where
    S: Spec + 'static,
{
    /// Create a new instance
    pub fn new(
        subscription: Arc<S::SubscriptionId>,
        inner: &mpsc::Sender<(Arc<S::SubscriptionId>, S::Event)>,
    ) -> Self {
        Self {
            inner: inner.clone(),
            subscription,
            latest: Arc::new(Mutex::new(None)),
            cancelled: None,
        }
    }

    pub(super) fn with_cancel(
        subscription: Arc<S::SubscriptionId>,
        inner: &mpsc::Sender<(Arc<S::SubscriptionId>, S::Event)>,
        cancelled: watch::Receiver<bool>,
    ) -> Self {
        Self {
            inner: inner.clone(),
            subscription,
            latest: Arc::new(Mutex::new(None)),
            cancelled: Some(cancelled),
        }
    }

    /// Whether this subscription has been cancelled or its receiver has been dropped.
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
            || self
                .cancelled
                .as_ref()
                .is_some_and(|cancelled| *cancelled.borrow())
    }

    /// Completes once this subscription is cancelled or its receiver is dropped.
    pub async fn closed(&self) {
        if self.is_closed() {
            return;
        }
        match &self.cancelled {
            Some(cancelled) => {
                let mut cancelled = cancelled.clone();
                let inner_closed = pin!(self.inner.closed());
                let sub_cancelled = pin!(async {
                    let _ = cancelled.wait_for(|done| *done).await;
                });
                let _ = future::select(inner_closed, sub_cancelled).await;
            }
            None => self.inner.closed().await,
        }
    }

    /// Send a message
    pub fn send(&self, event: S::Event) {
        let mut latest = if let Ok(reader) = self.latest.lock() {
            reader
        } else {
            let _ = self.inner.try_send((self.subscription.to_owned(), event));
            return;
        };

        if let Some(last_event) = latest.replace(event.clone()) {
            if last_event == event {
                return;
            }
        }

        let _ = self.inner.try_send((self.subscription.to_owned(), event));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::mpsc;

    use super::super::test::CustomPubSub;
    use super::Subscriber;

    #[tokio::test]
    async fn subscriber_closed_signals_on_cancel_even_when_channel_is_open() {
        let (tx, _rx) = mpsc::channel(8);
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let sub =
            Subscriber::<CustomPubSub>::with_cancel(Arc::new("sub".to_owned()), &tx, cancel_rx);

        assert!(!sub.is_closed());
        let waiter = tokio::spawn({
            let sub = sub.clone();
            async move { sub.closed().await }
        });

        let _ = cancel_tx.send(true);
        tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("closed should resolve")
            .expect("waiter join");
        assert!(sub.is_closed());
    }
}
