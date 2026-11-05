//! Cross-instance bodies, for a bus that forwards to peers.
//!
//! These are the obligations that only exist once there are peers, and they are
//! the ones a backend is most likely to get wrong. Each body takes several
//! nodes joined to one backend.
//!
//! The self-echo body deliberately publishes two distinct events rather than
//! one. [`Subscriber::send`](crate::pub_sub::Subscriber::send) already
//! suppresses an event identical to the one before it, so a single event would
//! let a backend that never drops its own echo pass anyway.

use std::time::Duration;

use tokio::time::timeout;

use crate::pub_sub::test::fixture::{CustomPubSub, Message, SubscriptionReq};
use crate::pub_sub::Pubsub;

/// How long a body waits for an event to cross the backend before failing.
const PATIENCE: Duration = Duration::from_secs(10);

/// Next event on a subscription, or a failure naming what was being waited for.
macro_rules! next {
    ($subscriber:expr, $what:expr) => {
        timeout(PATIENCE, $subscriber.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {}", $what))
            .unwrap_or_else(|| panic!("subscription closed waiting for {}", $what))
    };
}

/// An event published on one instance reaches a subscriber on another.
pub async fn peer_sees_published_event(nodes: Vec<Pubsub<CustomPubSub>>) {
    let (publisher, peer) = two(&nodes);
    let mut subscriber = peer.subscribe(SubscriptionReq::Foo(2)).unwrap();

    publisher.publish(Message { foo: 2, bar: 7 });

    assert_eq!(next!(subscriber, "the peer's copy").bar, 7);
}

/// An instance does not deliver the copy of its own event that a broadcast
/// transport hands back.
///
/// Waiting for the peer to receive both events is the synchronization point:
/// once it has them the broadcast has completed, so anything the transport
/// echoed back has already been offered to the publishing instance.
pub async fn origin_discards_its_own_echo(nodes: Vec<Pubsub<CustomPubSub>>) {
    let (publisher, peer) = two(&nodes);
    let mut here = publisher.subscribe(SubscriptionReq::Foo(2)).unwrap();
    let mut there = peer.subscribe(SubscriptionReq::Foo(2)).unwrap();

    publisher.publish(Message { foo: 2, bar: 1 });
    publisher.publish(Message { foo: 2, bar: 2 });

    assert_eq!(next!(here, "the first local delivery").bar, 1);
    assert_eq!(next!(here, "the second local delivery").bar, 2);

    assert_eq!(next!(there, "the peer's first copy").bar, 1);
    assert_eq!(next!(there, "the peer's second copy").bar, 2);

    assert!(
        here.try_recv().is_none(),
        "the publishing instance delivered its own echo"
    );
}

/// Peers see one instance's events in the order that instance published them.
pub async fn one_origin_order_survives(nodes: Vec<Pubsub<CustomPubSub>>) {
    let (publisher, peer) = two(&nodes);
    let mut subscriber = peer.subscribe(SubscriptionReq::Foo(2)).unwrap();

    for bar in 1..=8 {
        publisher.publish(Message { foo: 2, bar });
    }

    for expected in 1..=8 {
        assert_eq!(
            next!(subscriber, "the peer's copies in publish order").bar,
            expected
        );
    }
}

/// A peer's event reaches only the topics it matches.
pub async fn peer_event_skips_non_matching_topic(nodes: Vec<Pubsub<CustomPubSub>>) {
    let (publisher, peer) = two(&nodes);
    let mut subscriber = peer.subscribe(SubscriptionReq::Foo(3)).unwrap();

    publisher.publish(Message { foo: 2, bar: 1 });
    publisher.publish(Message { foo: 3, bar: 2 });

    assert_eq!(next!(subscriber, "the matching peer event").bar, 2);
    assert!(subscriber.try_recv().is_none());
}

/// The first two nodes a backend handed out.
fn two(nodes: &[Pubsub<CustomPubSub>]) -> (&Pubsub<CustomPubSub>, &Pubsub<CustomPubSub>) {
    match nodes {
        [first, second, ..] => (first, second),
        _ => panic!("a peer body needs at least two nodes, got {}", nodes.len()),
    }
}
