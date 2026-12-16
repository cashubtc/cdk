# Pub/sub

`Pubsub` fans an event out to the subscribers in this process. A `Bus` carries that event to other processes. In-process delivery is the absence of a bus, which is what every release has shipped.

## Architecture

```mermaid
flowchart TD
    PUB["Pubsub::publish"]
    BUS["Bus::forward"]
    LD["LocalDelivery::deliver"]
    IDX[("subscriber index")]
    SUB["ActiveSubscription::recv"]
    FETCH["Spec::fetch_events"]
    DR["DemandRegistry"]
    DH["DemandHandle"]
    WIRE(("wire"))
    ECHO{"own origin?"}

    PUB -->|"calling thread"| BUS
    PUB -->|"calling thread"| IDX
    LD --> IDX
    IDX --> SUB
    FETCH -->|"snapshots, spawned"| SUB
    IDX -->|"under the index write lock"| DR
    DR --> DH
    DH -->|"what to subscribe to"| BUS
    BUS -->|"encode"| WIRE
    WIRE -->|"classify"| ECHO
    ECHO -->|"yes"| DROP["dropped as self echo"]
    ECHO -->|"no"| LD
```

A peer's event and a locally published event reach subscribers through the same fan-out, so nothing downstream can tell them apart.

| Piece | Owns |
|---|---|
| `Pubsub` | the subscriber index, local fan-out, demand, the latest-event cache |
| `Bus` | the link to peers: egress through `forward`, ingress through `LocalDelivery`, its own connection and reconnects |
| `Spec` | the `Topic`, `Event` and `SubscriptionId` types, and the authoritative backfill in `fetch_events` |
| `PubsubBuilder` | whether there is a bus, and whether there is a latest-event cache |

What the design prioritizes:

- **Request coalescing**: many local subscribers to one topic demand it once, so a bus that negotiates with its far side opens a single upstream subscription.
- **Latest on subscribe**: a new subscription is backfilled before it streams, from the store through `Spec::fetch_events` or from the last event seen through `PubsubBuilder::with_latest_cache`.
- **Backpressure**: delivery is a `try_send` on a bounded channel, so a subscriber that stops reading loses events instead of stalling the publisher.
- **Resilience**: correctness never depends on the bus. State is reconciled from the store on every subscribe, so a transport is a latency optimization for the live push and never the source of truth.

## One process

A caller implements `Event` for the thing it publishes and `Spec` for the bundle around it.

```rust,ignore
impl Event for Payment {
    type Topic = Topic;

    fn get_topics(&self) -> Vec<Self::Topic> {
        vec![Topic::Quote(self.quote.clone())]
    }
}

#[async_trait::async_trait]
impl Spec for Payments {
    type Topic = Topic;
    type Event = Payment;
    type SubscriptionId = String;
    type Context = Arc<Database>;

    fn new_instance(db: Self::Context) -> Arc<Self> {
        Arc::new(Self { db })
    }

    async fn fetch_events(self: &Arc<Self>, topics: Vec<Topic>, reply_to: Subscriber<Self>) {
        for topic in topics {
            if let Some(event) = self.db.read(&topic).await {
                reply_to.send_snapshot(event);
            }
        }
    }
}
```

Publishing and subscribing need nothing further:

```rust,ignore
let pubsub = Pubsub::new(Payments::new_instance(db));

pubsub.publish(Payment { quote, state });

let mut subscription = pubsub.subscribe(request)?;
while let Some(event) = subscription.recv().await {
    handle(event);
}
```

The `request` is any type implementing `SubscriptionRequest`, which resolves to the topics to watch through `try_get_topics` and names the subscription through `subscription_name`.

What a caller depends on:

- The subscription channel holds `DEFAULT_CHANNEL_SIZE` events and delivery is a `try_send`, so a subscriber that stops reading drops events and the publisher never blocks.
- `Subscriber::send` suppresses an event identical to the one it sent before, so repeated full-state notifications collapse into one.
- `publish` delivers in the calling thread, so an operation that has returned has already handed its events to its subscribers. `publish_many` does the same for a batch under one index lock.
- `publish_now` is `publish` without the bus: it stays in-process, so peers never see it.
- `PubsubBuilder::with_latest_cache` replays the last event per topic to a new subscriber. It is for a `Spec` with nothing authoritative to read in `fetch_events`; a `Spec` with a store reads it there instead.
- Dropping the `Pubsub` closes every subscription channel. An `ActiveSubscription` that outlives it hands over the events it already holds, and then `recv` returns `None`.

## Subscribe lifecycle

1. `subscribe` opens a channel and calls `subscribe_with`, which takes the index write lock.
2. The subscriber is registered against every topic the request resolved to, and the topics that had no subscriber until now are collected.
3. Still under that lock, the latest-event cache replays into the new subscriber and the new topics are announced to the demand registry. Replaying after the lock is released would let a live event land between registering and backfilling, leaving the subscriber on the older full state; announcing after it would let a subscribe and the drop behind it reach the registry out of order, leaving a topic demanded that nobody wants.
4. The lock is released and the future from `Spec::backfill`, built in the calling thread, runs on a spawned task. A snapshot it sends is dropped on every topic a live event has already reached the subscriber on, so a slow read of the store cannot present older state as current.
5. Dropping the `ActiveSubscription` removes its index entries. A topic that just lost its last subscriber is forgotten by the cache and removed from demand, because the state may move on while nobody is listening. A subscribe behind that drop demands the topic again under a new epoch, which is what a bus sees when the two coalesce before it wakes.
6. Dropping the `Pubsub` clears the index, which retires those topics the same way. It owns the publish path, so nothing can deliver after it, and a retained `ActiveSubscription` holds the index that owns the sender for its own receiver: without this its `recv` waits on a publisher that cannot exist.

## Several instances

A bus is built through a closure, because the handles it needs only exist once the subscriber index does.

```rust,ignore
let pubsub = Pubsub::builder(spec)
    .with_bus(|context| Arc::new(MyBus::new(context)))
    .build();
```

What an implementation has to respect:

1. `forward` enqueues and returns. It runs synchronously inside `publish`, on the calling thread, which is what fixes the order peers observe for this origin; awaiting the wire there would stall every publisher.
2. A peer's events reach subscribers only through `LocalDelivery::deliver`. Local fan-out is not a bus concern: `publish` delivers in-process whether or not a bus is installed, so a bus cannot break local delivery and none of them repeat it.
3. A transport that has to tell its far side what to listen for reads `BusContext::demand`. The handle carries the current set rather than a stream of changes, because a reconnect has to re-subscribe to everything and a change already consumed is gone. Each topic comes with the epoch of its current demand, and a topic whose epoch moved has to be asked for again: it lost its last subscriber and gained a new one, and that subscriber was given none of what the retired one was told.
4. A bus ends its tasks on `BusContext::shutdown`, which resolves when the owning `Pubsub` drops.

| `BusContext` handle | Gives |
|---|---|
| `delivery()` | `LocalDelivery`, the sink for a peer's events |
| `demand()` | `DemandHandle`, with `topics()` (topic to epoch), `is_idle()`, `changed()` and `wait_for_demand()` |
| `shutdown()` | `ShutdownSignal`, resolved when the `Pubsub` goes away |

Events travel as `{"origin": "<uuid>", "event": {...}}`. `encode` writes that envelope or says why it cannot (`Unsendable::Oversized`, `Unsendable::Serialize`), and `classify` reads one back as `Inbound::Deliver`, `Inbound::SelfEcho` or `Inbound::Malformed`. The format is JSON rather than CBOR because cashu types do not round-trip through CBOR.

A broadcast transport hands a publisher its own event back, so `classify` compares the envelope's origin against this process's `Origin` and reports a self echo for a bus to drop. `Origin` is a UUID rather than a process-local counter so that two instances sharing a channel cannot collide and silently discard each other's events as their own.

```rust,ignore
impl Bus<S> for MyBus {
    fn forward(&self, event: &S::Event) {
        match encode(&self.origin, event, PAYLOAD_LIMIT) {
            Ok(payload) => {
                if let Err(err) = self.outbound.try_send(payload) {
                    tracing::debug!("dropping an event the forward queue cannot take: {err}");
                }
            }
            Err(err) => tracing::debug!("cannot forward an event: {err}"),
        }
    }
}
```

The ingress half is a task the bus spawns when it is built, holding `LocalDelivery` and its own `Origin`:

```rust,ignore
while let Some(payload) = inbound.recv().await {
    match classify::<S::Event>(&payload, &origin) {
        Inbound::Deliver(event) => delivery.deliver(event),
        Inbound::SelfEcho => {}
        Inbound::Malformed(err) => tracing::debug!("undecodable payload from a peer: {err}"),
    }
}
```

A bus whose far side never receives anything from this process implements nothing at all, since the default `forward` forwards nothing:

```rust,ignore
impl Bus<S> for IngressOnlyBus {}
```

That is the wallet's shape, in `crates/cdk/src/wallet/subscription/bus.rs`: the whole bus is its ingress task, which holds one connection to a mint, reads `DemandHandle` to know what to subscribe to there, and downgrades from the WebSocket to HTTP polling when the mint serves no stream.

What a bus does not promise:

- Order is preserved per origin, not across origins.
- Cross-instance notification is unordered full-state gossip. Its truth is the store, and `fetch_events` at subscribe time is what resynchronizes a subscriber.
- An inbound event is delivered without re-validation, so a bus is only as trustworthy as the channel it listens on.

## Testing a bus

`MemoryHub` joins several `Pubsub` instances inside one process through the same envelope a wire bus uses, so the shared half of any backend is covered without a database. It lives in `test/memory.rs`, behind `cfg(test)` and the `test` feature, and it is the reference the peer bodies run against.

| Macro | Factory | Covers |
|---|---|---|
| `bus_test!` | `async fn(String) -> Pubsub<S>` | the single-node contract: local delivery, topic matching, a dropped subscriber |
| `peer_bus_test!` | `async fn(String, usize) -> Vec<Pubsub<S>>` | peers: a peer sees the event, an origin discards its own echo, one origin's publish order survives, a peer's event skips a non-matching topic |

The `String` is an id no concurrent test shares, for a stateful backend that has to isolate itself with something like a channel name. An in-process bus ignores it. The worked factory is the `memory_hub` module in `test/mod.rs`.

A backend in another crate opts into the suite through the feature:

```toml
[dev-dependencies]
cdk-common = { workspace = true, features = ["test"] }
```
