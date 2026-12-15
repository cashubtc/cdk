//! Single-node bodies every bus has to satisfy.
//!
//! Whatever the bus, an event published on a node reaches that node's own
//! subscribers. A bus that forwards to peers has the extra obligations in
//! [`peer`](super::peer).

use crate::pub_sub::test::fixture::{CustomPubSub, Message, SubscriptionReq};
use crate::pub_sub::Pubsub;

/// A published event reaches a local subscriber on the matching topic.
pub async fn publish_reaches_local_subscriber(pubsub: Pubsub<CustomPubSub>) {
    let mut subscriber = pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();

    pubsub.publish(Message { foo: 2, bar: 7 });

    assert_eq!(subscriber.recv().await.map(|m| m.bar), Some(7));
}

/// A single published event fans out to every subscriber on the topic.
pub async fn publish_reaches_all_matching_subscribers(pubsub: Pubsub<CustomPubSub>) {
    let mut first = pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();
    let mut second = pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();

    pubsub.publish(Message { foo: 2, bar: 7 });

    assert_eq!(first.recv().await.map(|m| m.bar), Some(7));
    assert_eq!(second.recv().await.map(|m| m.bar), Some(7));
}

/// A subscriber only receives events on its own topic.
///
/// Publishing a non-matching event then a matching one, the subscriber sees
/// only the matching event, whichever order the two deliveries are scheduled
/// in.
pub async fn publish_skips_non_matching_topic(pubsub: Pubsub<CustomPubSub>) {
    let mut subscriber = pubsub.subscribe(SubscriptionReq::Foo(3)).unwrap();

    pubsub.publish(Message { foo: 2, bar: 1 });
    pubsub.publish(Message { foo: 3, bar: 2 });

    assert_eq!(subscriber.recv().await.map(|m| m.bar), Some(2));
    assert!(subscriber.try_recv().is_none());
}

/// Dropping the subscriber unregisters it, and publishing afterwards with no
/// subscribers left is a no-op rather than a panic.
pub async fn dropped_subscriber_stops_delivery(pubsub: Pubsub<CustomPubSub>) {
    let subscriber = pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();
    assert_eq!(pubsub.active_subscribers(), 1);

    drop(subscriber);
    assert_eq!(pubsub.active_subscribers(), 0);

    pubsub.publish(Message { foo: 2, bar: 7 });
    tokio::task::yield_now().await;
    assert_eq!(pubsub.active_subscribers(), 0);
}
