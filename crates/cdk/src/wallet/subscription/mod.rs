//! Client for subscriptions
//!
//! Mint servers can send notifications to clients about changes in the state,
//! according to NUT-17, using the WebSocket protocol. This module subscribes to
//! those notifications from several mints at once, over WebSocket where the
//! mint serves one and over the HTTP quote endpoints otherwise.
//!
//! Each mint gets one [`Pubsub`], fed by a bus that owns the connection. Many
//! local subscribers to the same topic therefore cost one upstream
//! subscription, and the connection is dropped once nothing is subscribed.

mod bus;
mod poll;
mod stream;

use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::Arc;

use cdk_common::nut17::NotificationId;
use cdk_common::parking_lot::RwLock;
use cdk_common::pub_sub::{Error as PubsubError, Pubsub, Spec, Subscriber};
use cdk_common::subscription::WalletParams;

use self::bus::MintBus;
use crate::event::MintEvent;
use crate::mint_url::MintUrl;
use crate::wallet::MintConnector;

/// Notification Payload
pub type NotificationPayload = crate::nuts::NotificationPayload<String>;

/// A live subscription to one mint's notifications.
///
/// Dropping it unsubscribes, and drops the mint's connection once it was the
/// last subscriber.
pub type ActiveSubscription = cdk_common::pub_sub::ActiveSubscription<MintSubTopics>;

/// Subscription manager
///
/// This structure should be instantiated once per wallet at most. It is
/// cloneable since all its members are Arcs.
///
/// The main goal is to provide a single interface to manage multiple
/// subscriptions to many servers to subscribe to events. If supported, the
/// WebSocket method is used to subscribe to server-side events. Otherwise, a
/// poll-based system is used, where a background task fetches information about
/// the resource every few seconds and notifies subscribers of any change
/// upstream.
///
/// The subscribers have a simple-to-use interface, receiving an
/// ActiveSubscription struct, which can be used to receive updates and to
/// unsubscribe from updates automatically on the drop.
#[derive(Clone)]
pub struct SubscriptionManager {
    all_connections: Arc<RwLock<HashMap<MintUrl, Arc<Pubsub<MintSubTopics>>>>>,
    http_client: Arc<dyn MintConnector + Send + Sync>,
    prefer_http: bool,
}

impl Debug for SubscriptionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Subscription Manager connected to {:?}",
            self.all_connections
                .read()
                .keys()
                .cloned()
                .collect::<Vec<_>>()
        )
    }
}

impl SubscriptionManager {
    /// Create a new subscription manager
    pub fn new(http_client: Arc<dyn MintConnector + Send + Sync>, prefer_http: bool) -> Self {
        Self {
            all_connections: Arc::new(RwLock::new(HashMap::new())),
            http_client,
            prefer_http,
        }
    }

    /// Subscribe to updates from a mint server with a given filter
    pub fn subscribe(
        &self,
        mint_url: MintUrl,
        filter: WalletParams,
    ) -> Result<ActiveSubscription, PubsubError> {
        self.all_connections
            .write()
            .entry(mint_url.clone())
            .or_insert_with(|| Arc::new(self.connect(mint_url)))
            .subscribe(filter)
    }

    /// One mint's notifications, behind a bus that owns the connection to it.
    ///
    /// The latest-event cache is what backfills a new subscriber: a wallet has
    /// no authoritative store to read at subscribe time, so the last event
    /// delivered on a topic is the best state available until the next one
    /// arrives.
    fn connect(&self, mint_url: MintUrl) -> Pubsub<MintSubTopics> {
        let bus = Arc::new(MintBus {
            connector: self.http_client.clone(),
            mint_url,
        });
        let prefer_http = self.prefer_http;

        Pubsub::builder(MintSubTopics::new_instance(()))
            .with_latest_cache()
            .with_bus(move |context| bus.connect(prefer_http, context))
            .build()
    }
}

/// The wallet's pub/sub type bundle for a mint's NUT-17 notifications.
#[derive(Clone, Default, Debug)]
pub struct MintSubTopics {}

#[async_trait::async_trait]
impl Spec for MintSubTopics {
    type SubscriptionId = String;

    type Event = MintEvent<String>;

    type Topic = NotificationId<String>;

    type Context = ();

    fn new_instance(_context: Self::Context) -> Arc<Self>
    where
        Self: Sized,
    {
        Arc::new(Self {})
    }

    /// Nothing to read: the mint holds the authoritative state, and a new
    /// subscriber is backfilled from the latest-event cache instead.
    async fn fetch_events(self: &Arc<Self>, _topics: Vec<Self::Topic>, _reply_to: Subscriber<Self>)
    where
        Self: Sized,
    {
    }
}
