//! Shared pub/sub test suite.
//!
//! The bodies here are written once and run against every bus, the way the
//! generic database tests in [`crate::database::mint::test`] are run against
//! every storage backend. A backend supplies a factory and calls
//! [`bus_test!`](crate::bus_test) for the single-node contract, and
//! [`peer_bus_test!`](crate::peer_bus_test) as well if it forwards to peers.
//!
//! Gated by `#[cfg(any(test, feature = "test"))]` so cdk-common's own
//! `cargo test` sees it without the feature, while a backend crate opts in
//! through `cdk-common/test`.
#![allow(clippy::unwrap_used, clippy::missing_panics_doc)]

pub mod fixture;
pub mod memory;
pub mod peer;
pub mod suite;

pub use self::fixture::{
    CustomPubSub, FailingSubscriptionReq, IndexTest, Message, StorelessPubSub, SubscriptionReq,
};
pub use self::memory::{MemoryBus, MemoryHub};
pub use self::peer::{
    one_origin_order_survives, origin_discards_its_own_echo, peer_event_skips_non_matching_topic,
    peer_sees_published_event,
};
pub use self::suite::{
    dropped_subscriber_stops_delivery, publish_reaches_all_matching_subscribers,
    publish_reaches_local_subscriber, publish_skips_non_matching_topic,
};

/// Emit one `#[tokio::test]` per single-node body for a backend.
///
/// `$make_fn` is an `async fn(String) -> Pubsub<CustomPubSub>` that builds a
/// `Pubsub` around the bus under test. The `String` is a unique per-test id a
/// stateful backend can isolate itself with, such as a `LISTEN`/`NOTIFY`
/// channel name; a purely in-process bus ignores it.
#[macro_export]
macro_rules! bus_test {
    ($make_fn:ident) => {
        $crate::bus_test!(
            $make_fn,
            publish_reaches_local_subscriber,
            publish_reaches_all_matching_subscribers,
            publish_skips_non_matching_topic,
            dropped_subscriber_stops_delivery,
        );
    };
    ($make_fn:ident, $($name:ident),+ $(,)?) => {
        $(
            #[tokio::test]
            async fn $name() {
                $crate::pub_sub::test::$name(
                    $make_fn($crate::pub_sub::test::unique_id(stringify!($name))).await,
                )
                .await;
            }
        )+
    };
}

/// Emit one `#[tokio::test]` per cross-instance body for a backend.
///
/// `$make_fn` is an `async fn(String, usize) -> Vec<Pubsub<CustomPubSub>>` that
/// returns that many nodes joined to one instance of the bus under test. Only
/// for a bus that forwards to peers: a bus with none cannot satisfy these.
#[macro_export]
macro_rules! peer_bus_test {
    ($make_fn:ident) => {
        $crate::peer_bus_test!(
            $make_fn,
            peer_sees_published_event,
            origin_discards_its_own_echo,
            one_origin_order_survives,
            peer_event_skips_non_matching_topic,
        );
    };
    ($make_fn:ident, $($name:ident),+ $(,)?) => {
        $(
            #[tokio::test]
            async fn $name() {
                $crate::pub_sub::test::$name(
                    $make_fn($crate::pub_sub::test::unique_id(stringify!($name)), 2).await,
                )
                .await;
            }
        )+
    };
}

/// An id no concurrent test shares, for a backend that needs to isolate itself.
pub fn unique_id(name: &str) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time went backwards");

    format!("test_{}_{name}", now.as_nanos())
}

#[cfg(test)]
mod seam;

#[cfg(test)]
mod in_process {
    use super::CustomPubSub;
    use crate::pub_sub::{Pubsub, Spec};

    /// No bus at all, which is what every release has shipped. The peer bodies
    /// do not apply: an instance with no bus has no peers.
    async fn provide_in_process(_test_id: String) -> Pubsub<CustomPubSub> {
        Pubsub::new(CustomPubSub::new_instance(()))
    }

    crate::bus_test!(provide_in_process);
}

#[cfg(test)]
mod memory_hub {
    use super::{CustomPubSub, MemoryHub};
    use crate::pub_sub::{Pubsub, Spec};

    /// Several nodes joined to one in-process hub, which is the reference
    /// implementation of the peer contract.
    async fn provide_memory_hub(_test_id: String, nodes: usize) -> Vec<Pubsub<CustomPubSub>> {
        let hub = MemoryHub::new();

        (0..nodes)
            .map(|_| {
                let hub = hub.clone();
                Pubsub::builder(CustomPubSub::new_instance(()))
                    .with_bus(move |context| hub.bus(context))
                    .build()
            })
            .collect()
    }

    /// One node on a hub, so the single-node bodies run against a real bus and
    /// not only against the no-bus path.
    async fn provide_one_node(test_id: String) -> Pubsub<CustomPubSub> {
        provide_memory_hub(test_id, 1)
            .await
            .pop()
            .expect("one node")
    }

    crate::bus_test!(provide_one_node);
    crate::peer_bus_test!(provide_memory_hub);
}
