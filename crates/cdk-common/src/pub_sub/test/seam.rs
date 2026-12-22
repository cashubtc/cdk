//! Tests for the seam itself rather than for any one bus.
//!
//! Demand, the latest-event cache and the shutdown signal are shared
//! machinery, so a backend inherits them tested rather than reimplementing
//! them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use tokio::sync::{mpsc, Notify};
use tokio::time::timeout;

use super::fixture::{CustomPubSub, FailingSubscriptionReq, IndexTest, Message, SubscriptionReq};
use crate::pub_sub::{ActiveSubscription, Bus, DemandHandle, Pubsub, ShutdownSignal, Spec};

const PATIENCE: Duration = Duration::from_secs(10);

/// A bus that records what it was asked to forward and sends it nowhere.
struct RecordingBus {
    forwarded: Arc<Mutex<Vec<Message>>>,
}

impl Bus<CustomPubSub> for RecordingBus {
    fn forward(&self, event: &Message) {
        self.forwarded.lock().unwrap().push(event.clone());
    }
}

/// A `Pubsub` with a recording bus, plus the handles that bus was given.
struct Harness {
    pubsub: Pubsub<CustomPubSub>,
    demand: DemandHandle<CustomPubSub>,
    shutdown: ShutdownSignal,
    forwarded: Arc<Mutex<Vec<Message>>>,
}

impl Harness {
    fn new(latest_cache: bool) -> Self {
        let forwarded = Arc::new(Mutex::new(Vec::new()));
        let observed: Arc<OnceLock<(DemandHandle<CustomPubSub>, ShutdownSignal)>> =
            Arc::new(OnceLock::new());

        let mut builder = Pubsub::builder(CustomPubSub::new_instance(()));
        if latest_cache {
            builder = builder.with_latest_cache();
        }

        let pubsub = builder
            .with_bus({
                let forwarded = forwarded.clone();
                let observed = observed.clone();
                move |context| {
                    let _ = observed.set((context.demand(), context.shutdown()));
                    Arc::new(RecordingBus { forwarded })
                }
            })
            .build();

        let (demand, shutdown) = observed.get().expect("the bus was built").clone();

        Self {
            pubsub,
            demand,
            shutdown,
            forwarded,
        }
    }

    fn demanded(&self) -> Vec<IndexTest> {
        self.demand.topics().keys().cloned().collect()
    }

    fn forwarded(&self) -> Vec<Message> {
        self.forwarded.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn delivery_twice_realtime() {
    let pubsub = Pubsub::new(CustomPubSub::new_instance(()));

    assert_eq!(pubsub.active_subscribers(), 0);

    let mut subscriber = pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();

    assert_eq!(pubsub.active_subscribers(), 1);

    let _ = pubsub.publish_now(Message { foo: 2, bar: 1 });
    let _ = pubsub.publish_now(Message { foo: 2, bar: 2 });

    assert_eq!(subscriber.recv().await.map(|x| x.bar), Some(1));
    assert_eq!(subscriber.recv().await.map(|x| x.bar), Some(2));
    assert!(subscriber.try_recv().is_none());

    drop(subscriber);

    assert_eq!(pubsub.active_subscribers(), 0);
}

#[tokio::test]
async fn publish_many_delivers_batch_in_order() {
    let pubsub = Pubsub::new(CustomPubSub::new_instance(()));

    let mut foo = pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();
    let mut bar = pubsub.subscribe(SubscriptionReq::Bar(7)).unwrap();

    pubsub.publish_many([
        Message { foo: 2, bar: 1 },
        Message { foo: 9, bar: 7 },
        Message { foo: 2, bar: 7 },
        Message { foo: 3, bar: 3 },
    ]);

    // Delivery is inline, everything is already buffered
    assert_eq!(foo.try_recv().map(|x| x.bar), Some(1));
    assert_eq!(foo.try_recv().map(|x| x.bar), Some(7));
    assert!(foo.try_recv().is_none());

    assert_eq!(bar.try_recv().map(|x| x.foo), Some(9));
    assert_eq!(bar.try_recv().map(|x| x.foo), Some(2));
    assert!(bar.try_recv().is_none());
}

#[tokio::test]
async fn publish_many_deduplicates_per_event_and_handles_empty_batch() {
    let pubsub = Pubsub::new(CustomPubSub::new_instance(()));

    let mut both = pubsub.subscribe(SubscriptionReq::Both(2, 7)).unwrap();

    // Empty batch with active subscribers is a no-op
    pubsub.publish_many(std::iter::empty::<Message>());
    assert!(both.try_recv().is_none());

    // Matching both topics of an event delivers it once, and clearing the
    // per-event set still lets subsequent matching events through
    pubsub.publish_many([
        Message { foo: 2, bar: 7 },
        Message { foo: 2, bar: 9 },
        Message { foo: 2, bar: 7 },
    ]);

    assert_eq!(both.try_recv(), Some(Message { foo: 2, bar: 7 }));
    assert_eq!(both.try_recv(), Some(Message { foo: 2, bar: 9 }));
    assert_eq!(both.try_recv(), Some(Message { foo: 2, bar: 7 }));
    assert!(both.try_recv().is_none());
}

#[tokio::test]
async fn publish_many_consumes_batch_before_locking() {
    let pubsub = Pubsub::new(CustomPubSub::new_instance(()));

    let mut foo = pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();
    let mut dropped_mid_batch = Some(pubsub.subscribe(SubscriptionReq::Bar(1)).unwrap());

    // Dropping a subscription takes the index write lock; this would
    // deadlock if the batch was consumed while the index is locked
    pubsub.publish_many((0..2).map(|n| {
        dropped_mid_batch.take();
        Message { foo: 2, bar: n }
    }));

    assert_eq!(pubsub.active_subscribers(), 1);
    assert_eq!(foo.try_recv().map(|x| x.bar), Some(0));
    assert_eq!(foo.try_recv().map(|x| x.bar), Some(1));
    assert!(foo.try_recv().is_none());
}

#[tokio::test]
async fn publish_without_subscribers_does_no_work() {
    let pubsub = Pubsub::new(CustomPubSub::new_instance(()));

    assert_eq!(pubsub.active_subscribers(), 0);

    // The batch is never consumed when nobody is listening
    let mut consumed = 0;
    pubsub.publish_many((0..4).map(|n| {
        consumed += 1;
        Message { foo: n, bar: n }
    }));
    assert_eq!(consumed, 0);

    pubsub.publish(Message { foo: 2, bar: 1 });
    assert!(pubsub.publish_now(Message { foo: 2, bar: 1 }).is_ok());

    // Nothing was retained for a later subscriber
    let mut subscriber = pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();
    tokio::task::yield_now().await;
    assert!(subscriber.try_recv().is_none());
}

#[tokio::test]
async fn failed_subscribe_does_not_leak_active_subscribers() {
    let pubsub = Pubsub::new(CustomPubSub::new_instance(()));

    assert_eq!(pubsub.active_subscribers(), 0);

    let result = pubsub.subscribe(FailingSubscriptionReq);

    assert!(result.is_err());
    assert_eq!(pubsub.active_subscribers(), 0);
}

#[tokio::test]
async fn read_from_storage() {
    let spec = CustomPubSub::new_instance(());
    let storage = spec.storage.clone();
    let pubsub = Pubsub::new(spec);

    storage
        .write()
        .unwrap()
        .insert(IndexTest::Bar(2), Message { foo: 3, bar: 2 });

    let mut subscriber = pubsub.subscribe(SubscriptionReq::Bar(2)).unwrap();
    assert_eq!(subscriber.recv().await.map(|x| x.foo), Some(3));

    let _ = pubsub.publish_now(Message { foo: 1, bar: 2 });
    assert_eq!(subscriber.recv().await.map(|x| x.foo), Some(1));

    storage
        .write()
        .unwrap()
        .insert(IndexTest::Bar(2), Message { foo: 1, bar: 2 });

    let mut later = pubsub.subscribe(SubscriptionReq::Bar(2)).unwrap();
    assert_eq!(later.recv().await.map(|x| x.foo), Some(1));
}

#[tokio::test]
async fn nothing_is_demanded_until_someone_subscribes() {
    let harness = Harness::new(false);

    assert!(harness.demanded().is_empty());
    assert!(harness.demand.is_idle());
}

#[tokio::test]
async fn two_subscribers_on_one_topic_demand_it_once() {
    let harness = Harness::new(false);

    let first = harness.pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();
    let second = harness.pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();

    assert_eq!(harness.demanded(), vec![IndexTest::Foo(2)]);

    drop(first);
    assert_eq!(
        harness.demanded(),
        vec![IndexTest::Foo(2)],
        "a topic stays demanded while any subscriber remains"
    );

    drop(second);
    assert!(harness.demanded().is_empty());
}

/// A topic retired and re-demanded between two reads of the set looks
/// different, which is the only way a bus can tell it has to ask again.
///
/// Both changes land before any task runs, so the set alone is unchanged while
/// the cache has already forgotten what the retired subscriber was told.
#[tokio::test]
async fn a_re_demanded_topic_carries_a_new_epoch() {
    let harness = Harness::new(true);

    let first = harness.pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();
    let before = harness.demand.topics();

    drop(first);
    let _second = harness.pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();
    let after = harness.demand.topics();

    assert_eq!(
        before.keys().collect::<Vec<_>>(),
        after.keys().collect::<Vec<_>>(),
        "the demanded topics are what coalesce"
    );
    assert_ne!(before[&IndexTest::Foo(2)], after[&IndexTest::Foo(2)]);
}

/// A topic that keeps a subscriber throughout keeps its epoch, so a bus is
/// never told to re-subscribe to something it already covers.
#[tokio::test]
async fn demand_that_never_lapsed_keeps_its_epoch() {
    let harness = Harness::new(false);

    let first = harness.pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();
    let before = harness.demand.topics();

    let second = harness.pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();
    drop(first);

    assert_eq!(harness.demand.topics(), before);

    drop(second);
}

/// A handle that never saw a subscribe still reports it.
///
/// This is what a reconnecting transport does: it has to re-subscribe to
/// everything the moment it comes back, and a change it missed is gone.
#[tokio::test]
async fn a_bus_reads_current_demand_whenever_it_asks() {
    let harness = Harness::new(false);

    let subscription = harness.pubsub.subscribe(SubscriptionReq::Bar(5)).unwrap();
    let late = harness.demand.clone();

    assert_eq!(
        late.topics().keys().cloned().collect::<Vec<_>>(),
        vec![IndexTest::Bar(5)]
    );

    drop(subscription);
    assert!(late.topics().is_empty());
}

#[tokio::test]
async fn a_change_in_demand_wakes_a_waiting_bus() {
    let harness = Harness::new(false);
    let mut demand = harness.demand.clone();

    let waiting = tokio::spawn(async move { demand.wait_for_demand().await });

    let _subscription = harness.pubsub.subscribe(SubscriptionReq::Foo(9)).unwrap();

    assert!(timeout(PATIENCE, waiting)
        .await
        .expect("not woken")
        .unwrap());
}

#[tokio::test]
async fn a_bus_stops_waiting_once_the_pubsub_is_gone() {
    let harness = Harness::new(false);
    let mut demand = harness.demand.clone();

    drop(harness.pubsub);

    assert!(!timeout(PATIENCE, demand.wait_for_demand())
        .await
        .expect("not released"));
}

/// The publish path is the end of demand, so a bus must be released by that
/// drop and not by whoever holds the last subscription open.
#[tokio::test]
async fn a_retained_subscription_does_not_hold_a_bus_open() {
    let harness = Harness::new(false);
    let mut waiting = harness.demand.clone();
    let mut watching = harness.demand.clone();

    let subscription = harness.pubsub.subscribe(SubscriptionReq::Foo(9)).unwrap();

    assert!(timeout(PATIENCE, waiting.wait_for_demand())
        .await
        .expect("not woken"));
    assert!(timeout(PATIENCE, watching.changed())
        .await
        .expect("not woken")
        .is_some());

    drop(harness.pubsub);

    assert!(!timeout(PATIENCE, waiting.wait_for_demand())
        .await
        .expect("not released"));

    let last = timeout(PATIENCE, watching.changed())
        .await
        .expect("no final set")
        .expect("no final set");
    assert!(last.is_empty());
    assert!(timeout(PATIENCE, watching.changed())
        .await
        .expect("not released")
        .is_none());

    drop(subscription);
}

/// What the publish path already retired must not be retired a second time,
/// here by a subscription that outlived it and by a topic named two times.
#[tokio::test]
async fn a_subscription_dropped_last_retires_nothing() {
    let harness = Harness::new(true);
    let mut demand = harness.demand.clone();

    let subscription = harness
        .pubsub
        .subscribe(SubscriptionReq::Foos(vec![9, 9]))
        .unwrap();

    assert!(timeout(PATIENCE, demand.wait_for_demand())
        .await
        .expect("not woken"));

    drop(harness.pubsub);
    drop(subscription);

    assert!(demand.topics().is_empty());
    assert!(!timeout(PATIENCE, demand.wait_for_demand())
        .await
        .expect("not released"));
}

#[tokio::test]
async fn shutdown_fires_when_the_pubsub_is_dropped() {
    let harness = Harness::new(false);
    let shutdown = harness.shutdown.clone();

    drop(harness.pubsub);

    timeout(PATIENCE, shutdown.wait())
        .await
        .expect("shutdown did not fire");
}

/// A subscription that outlives its `Pubsub` hands over the events it already
/// holds and then ends.
///
/// It owns the index that holds the sender for its own receiver, so nothing it
/// does by itself can tell it that the publish path is gone.
#[tokio::test]
async fn a_retained_subscription_drains_and_then_ends() {
    let pubsub = Pubsub::new(CustomPubSub::new_instance(()));
    let mut subscriber = pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();

    pubsub.publish(Message { foo: 2, bar: 1 });
    pubsub.publish(Message { foo: 2, bar: 2 });

    drop(pubsub);

    assert_eq!(drained(&mut subscriber).await, Some(1));
    assert_eq!(drained(&mut subscriber).await, Some(2));
    assert_eq!(drained(&mut subscriber).await, None);
}

/// The same holds with a bus installed, where the drop also retires the demand
/// and the cached event of every topic it closes.
#[tokio::test]
async fn a_retained_subscription_ends_and_leaves_nothing_demanded() {
    let harness = Harness::new(true);
    let demand = harness.demand.clone();
    let mut subscriber = harness.pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();

    harness.pubsub.publish(Message { foo: 2, bar: 7 });

    drop(harness.pubsub);

    assert_eq!(drained(&mut subscriber).await, Some(7));
    assert_eq!(drained(&mut subscriber).await, None);
    assert!(demand.topics().is_empty());
}

/// The next event of a subscription, or `None` once it is closed, failing the
/// test rather than hanging it.
async fn drained(subscriber: &mut ActiveSubscription<CustomPubSub>) -> Option<u64> {
    timeout(PATIENCE, subscriber.recv())
        .await
        .expect("the subscription never resolved")
        .map(|message| message.bar)
}

#[tokio::test]
async fn a_published_event_reaches_the_bus_and_local_subscribers() {
    let harness = Harness::new(false);
    let mut subscriber = harness.pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();

    harness.pubsub.publish(Message { foo: 2, bar: 7 });

    assert_eq!(subscriber.recv().await.map(|m| m.bar), Some(7));
    assert_eq!(harness.forwarded(), vec![Message { foo: 2, bar: 7 }]);
}

#[tokio::test]
async fn publish_now_stays_local_and_never_reaches_the_bus() {
    let harness = Harness::new(false);
    let mut subscriber = harness.pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();

    harness
        .pubsub
        .publish_now(Message { foo: 2, bar: 7 })
        .unwrap();

    assert_eq!(subscriber.try_recv().map(|m| m.bar), Some(7));
    assert!(harness.forwarded().is_empty());
}

#[tokio::test]
async fn the_cache_replays_to_a_later_subscriber() {
    let harness = Harness::new(true);
    let first = harness.pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();

    harness.pubsub.publish(Message { foo: 2, bar: 7 });
    tokio::task::yield_now().await;

    let mut later = harness.pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();

    assert_eq!(
        timeout(PATIENCE, later.recv())
            .await
            .expect("no replay")
            .map(|m| m.bar),
        Some(7)
    );
    drop(first);
}

#[tokio::test]
async fn without_the_cache_a_later_subscriber_gets_nothing() {
    let harness = Harness::new(false);
    let first = harness.pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();

    harness.pubsub.publish(Message { foo: 2, bar: 7 });
    tokio::task::yield_now().await;

    let mut later = harness.pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();

    assert!(later.try_recv().is_none());
    drop(first);
}

/// What was remembered goes with the last subscriber, because the state may
/// have moved on while nobody was listening.
#[tokio::test]
async fn the_cache_forgets_a_topic_once_nobody_wants_it() {
    let harness = Harness::new(true);
    let subscription = harness.pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();

    harness.pubsub.publish(Message { foo: 2, bar: 7 });
    tokio::task::yield_now().await;

    drop(subscription);

    let mut later = harness.pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();

    assert!(later.try_recv().is_none());
}

/// An event matching several topics caches itself only under the ones that had
/// a subscriber, so `Message { foo: 2, bar: 9 }` leaves `Bar(9)` untouched.
#[tokio::test]
async fn the_cache_holds_no_topic_nobody_subscribed_to() {
    let harness = Harness::new(true);
    let subscribed = harness.pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();

    harness.pubsub.publish(Message { foo: 2, bar: 9 });
    tokio::task::yield_now().await;

    let mut orphan = harness.pubsub.subscribe(SubscriptionReq::Bar(9)).unwrap();

    assert!(
        orphan.try_recv().is_none(),
        "an event cached itself under a topic that had no subscriber"
    );
    drop(subscribed);
}

/// `Spec::fetch_events` may read a database and ping a payment backend, so it
/// can finish after a live event has already been delivered; its older full
/// state must not follow the newer one.
#[tokio::test]
async fn a_slow_backfill_does_not_overwrite_a_live_event() {
    let spec = CustomPubSub::new_instance(());
    let storage = spec.storage.clone();
    let pubsub = Pubsub::new(spec);

    storage
        .write()
        .unwrap()
        .insert(IndexTest::Foo(2), Message { foo: 2, bar: 1 });

    let mut subscriber = pubsub.subscribe(SubscriptionReq::Foo(2)).unwrap();
    pubsub.publish_now(Message { foo: 2, bar: 2 }).unwrap();

    assert_eq!(subscriber.recv().await.map(|m| m.bar), Some(2));

    for _ in 0..16 {
        tokio::task::yield_now().await;
    }

    assert!(
        subscriber.try_recv().is_none(),
        "a backfill delivered state older than an event already seen"
    );
}

/// One subscription covers many topics, and the mint publishes a live event
/// for one quote from inside the same task that then backfills the rest, so
/// a subscription-wide marker discarded every other quote's state.
#[tokio::test]
async fn a_live_event_spares_the_backfill_of_another_topic() {
    let spec = CustomPubSub::new_instance(());
    let storage = spec.storage.clone();
    let pubsub = Pubsub::new(spec);

    {
        let mut storage = storage.write().unwrap();
        storage.insert(IndexTest::Foo(2), Message { foo: 2, bar: 1 });
        storage.insert(IndexTest::Foo(3), Message { foo: 3, bar: 2 });
    }

    let mut subscriber = pubsub.subscribe(SubscriptionReq::Foos(vec![2, 3])).unwrap();
    pubsub.publish_now(Message { foo: 2, bar: 4 }).unwrap();

    assert_eq!(
        subscriber.recv().await.map(|m| (m.foo, m.bar)),
        Some((2, 4))
    );

    assert_eq!(
        timeout(PATIENCE, subscriber.recv())
            .await
            .expect("the topic with no live event got no backfill")
            .map(|m| m.foo),
        Some(3)
    );

    for _ in 0..16 {
        tokio::task::yield_now().await;
    }

    assert!(
        subscriber.try_recv().is_none(),
        "a backfill delivered state older than an event already seen"
    );
}

/// The same property as the test above, with the backfill parked between
/// reading the store and replying rather than left to the scheduler, so the
/// live event is guaranteed to land in the middle of it.
#[tokio::test]
async fn live_update_suppresses_only_its_own_snapshot() {
    let stale = Message { foo: 2, bar: 1 };
    let live = Message { foo: 2, bar: 3 };
    let other = Message { foo: 3, bar: 4 };
    let spec = Arc::new(CustomPubSub {
        storage: Arc::new(RwLock::new(HashMap::from([
            (IndexTest::Foo(2), stale),
            (IndexTest::Bar(4), other.clone()),
        ]))),
        backfill_gate: Some((Notify::new(), Notify::new())),
    });
    let (ready, resume) = spec.backfill_gate.as_ref().unwrap();
    let pubsub = Pubsub::new(spec.clone());
    let mut subscriber = pubsub.subscribe(SubscriptionReq::Both(2, 4)).unwrap();

    timeout(PATIENCE, async {
        ready.notified().await;
        pubsub.publish_now(live.clone()).unwrap();
        assert_eq!(subscriber.recv().await, Some(live));
        resume.notify_one();
        assert_eq!(subscriber.recv().await, Some(other));
    })
    .await
    .expect("subscription should receive the live update and the unrelated snapshot");
}

/// A live event the channel had no room for never reached the subscriber, so
/// it cannot stand in for the backfill it would otherwise discard.
#[tokio::test]
async fn a_dropped_live_event_spares_the_backfill() {
    let spec = CustomPubSub::new_instance(());
    let storage = spec.storage.clone();
    let pubsub = Pubsub::new(spec);

    storage
        .write()
        .unwrap()
        .insert(IndexTest::Foo(2), Message { foo: 2, bar: 1 });

    let (sender, receiver) = mpsc::channel(1);
    sender
        .try_send((Arc::new("test".to_owned()), Message { foo: 0, bar: 0 }))
        .unwrap();

    let mut subscriber = pubsub
        .subscribe_with(SubscriptionReq::Foo(2), &sender, Some(receiver))
        .unwrap();

    pubsub.publish_now(Message { foo: 2, bar: 9 }).unwrap();

    assert_eq!(
        subscriber.try_recv().map(|m| m.bar),
        Some(0),
        "the live event took the only slot after all"
    );

    assert_eq!(
        timeout(PATIENCE, subscriber.recv())
            .await
            .expect("a live event nobody received suppressed the backfill")
            .map(|m| m.bar),
        Some(1)
    );
}

/// The same live event published twice into a full channel reached the
/// subscriber neither time, so the second must not pass as delivery just
/// because it matches the first.
#[tokio::test]
async fn a_repeated_dropped_live_event_spares_the_backfill() {
    let spec = CustomPubSub::new_instance(());
    let storage = spec.storage.clone();
    let pubsub = Pubsub::new(spec);

    storage
        .write()
        .unwrap()
        .insert(IndexTest::Foo(2), Message { foo: 2, bar: 1 });

    let (sender, receiver) = mpsc::channel(1);
    sender
        .try_send((Arc::new("test".to_owned()), Message { foo: 0, bar: 0 }))
        .unwrap();

    let mut subscriber = pubsub
        .subscribe_with(SubscriptionReq::Foo(2), &sender, Some(receiver))
        .unwrap();

    pubsub.publish_now(Message { foo: 2, bar: 9 }).unwrap();
    pubsub.publish_now(Message { foo: 2, bar: 9 }).unwrap();

    assert_eq!(
        subscriber.try_recv().map(|m| m.bar),
        Some(0),
        "a live event took the only slot after all"
    );

    assert_eq!(
        timeout(PATIENCE, subscriber.recv())
            .await
            .expect("a live event nobody received suppressed the backfill")
            .map(|m| m.bar),
        Some(1)
    );
}

/// A live event the channel had no room for is offered again rather than
/// deduplicated away, so the subscriber still ends up on that state.
#[tokio::test]
async fn a_dropped_live_event_is_sent_again() {
    let spec = CustomPubSub::new_instance(());
    let pubsub = Pubsub::new(spec);

    let (sender, receiver) = mpsc::channel(1);
    sender
        .try_send((Arc::new("test".to_owned()), Message { foo: 0, bar: 0 }))
        .unwrap();

    let mut subscriber = pubsub
        .subscribe_with(SubscriptionReq::Foo(2), &sender, Some(receiver))
        .unwrap();

    pubsub.publish_now(Message { foo: 2, bar: 9 }).unwrap();

    assert_eq!(subscriber.try_recv().map(|m| m.bar), Some(0));

    pubsub.publish_now(Message { foo: 2, bar: 9 }).unwrap();

    assert_eq!(
        timeout(PATIENCE, subscriber.recv())
            .await
            .expect("the event the full channel refused never came back")
            .map(|m| m.bar),
        Some(9)
    );
}

/// No cached event outlives every subscriber to its topic, under churn across
/// threads.
///
/// A publish records the cache under the index read lock, so a drop cannot
/// forget a topic between delivery and the record and leave the entry behind.
/// Like the demand test below, this is the invariant and not a reproduction:
/// the gap it guards against is a few instructions wide, and hammering it on
/// blocking threads never produced one.
///
/// Native-only: cdk-common's wasm32 tokio has no `rt-multi-thread`.
#[cfg(not(target_arch = "wasm32"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn churning_subscriptions_leave_no_cached_event() {
    const TOPICS: u64 = 3;

    let harness = Arc::new(Harness::new(true));

    let churn = (0..4)
        .map(|n| {
            let harness = harness.clone();
            tokio::spawn(async move {
                for _ in 0..64 {
                    let subscription = harness
                        .pubsub
                        .subscribe(SubscriptionReq::Foo(n % TOPICS))
                        .unwrap();
                    tokio::task::yield_now().await;
                    drop(subscription);
                }
            })
        })
        .collect::<Vec<_>>();

    let publishers = (0..4)
        .map(|n| {
            let harness = harness.clone();
            tokio::spawn(async move {
                for bar in 0..64 {
                    harness
                        .pubsub
                        .publish_now(Message {
                            foo: n % TOPICS,
                            bar,
                        })
                        .unwrap();
                    tokio::task::yield_now().await;
                }
            })
        })
        .collect::<Vec<_>>();

    for task in churn.into_iter().chain(publishers) {
        task.await.expect("churn task panicked");
    }

    assert_eq!(harness.pubsub.active_subscribers(), 0);

    for topic in 0..TOPICS {
        let mut later = harness
            .pubsub
            .subscribe(SubscriptionReq::Foo(topic))
            .unwrap();

        assert!(
            later.try_recv().is_none(),
            "a cached event outlived every subscriber to Foo({topic})"
        );
    }
}

/// Demand tracks subscribers exactly, under churn across threads.
///
/// This is the invariant, not a reproduction of the ordering bug the lock in
/// `subscribe_with` guards against: that window is too narrow to hit on
/// demand, and the test passes with the update moved back outside the lock.
///
/// Native-only: cdk-common's wasm32 tokio has no `rt-multi-thread`.
#[cfg(not(target_arch = "wasm32"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn churning_subscriptions_leave_no_stale_demand() {
    let harness = Arc::new(Harness::new(true));

    let churn = (0..8)
        .map(|n| {
            let harness = harness.clone();
            tokio::spawn(async move {
                for _ in 0..64 {
                    let subscription = harness
                        .pubsub
                        .subscribe(SubscriptionReq::Foo(n % 3))
                        .unwrap();
                    tokio::task::yield_now().await;
                    drop(subscription);
                }
            })
        })
        .collect::<Vec<_>>();

    for task in churn {
        task.await.expect("churn task panicked");
    }

    assert_eq!(harness.pubsub.active_subscribers(), 0);
    assert!(
        harness.demanded().is_empty(),
        "demand outlived every subscriber: {:?}",
        harness.demanded()
    );
}
