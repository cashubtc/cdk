//! In-process multi-instance bus, the reference implementation of the peer
//! contract.
//!
//! A [`Pubsub`](crate::pub_sub::Pubsub) with no bus has no peers, so it exercises only the half of the
//! [`Bus`] contract that does not involve them. [`MemoryHub`] joins several
//! instances inside one process and holds them to the same rules a wire
//! transport has to meet: every event is tagged with the origin that published
//! it, the hub hands it to every node including that origin, and a node
//! discards what carries its own tag.
//!
//! It encodes through the same [`encode`]/[`classify`] envelope a wire bus
//! uses, so the shared half of a backend is tested here rather than once per
//! backend. It is still a test double, not a transport: the hub lives in this
//! process, so its nodes are tasks, never separate mints.

use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::RwLock;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

use crate::pub_sub::{classify, encode, Bus, BusContext, Inbound, LocalDelivery, Origin, Spec};
use crate::task::spawn;

/// Bound on what one node can have queued for it, matching a wire bus's
/// forward queue so a flood behaves the same way on both.
const HUB_QUEUE: usize = 1024;

/// Payload limit when none is set, high enough that nothing hits it by
/// accident.
const NO_PAYLOAD_LIMIT: usize = usize::MAX;

/// Fan-out point shared by every [`MemoryBus`] built from it.
///
/// Build one hub, then one bus per [`Pubsub`](crate::pub_sub::Pubsub) that should see
/// the others' events.
#[allow(missing_debug_implementations)]
pub struct MemoryHub<S>
where
    S: Spec + 'static,
{
    nodes: RwLock<HashMap<u64, mpsc::Sender<Arc<str>>>>,
    next_node: AtomicU64,
    payload_limit: usize,
    dropped: AtomicU64,
    self_echoes_skipped: AtomicU64,
    malformed: AtomicU64,
    unsendable: AtomicU64,
    _spec: PhantomData<fn() -> S>,
}

impl<S> MemoryHub<S>
where
    S: Spec + 'static,
{
    /// Create an empty hub.
    pub fn new() -> Arc<Self> {
        Self::with_payload_limit(NO_PAYLOAD_LIMIT)
    }

    /// Create an empty hub that refuses envelopes past `payload_limit`, the way
    /// `NOTIFY`'s cap makes a Postgres bus refuse an oversized event.
    pub fn with_payload_limit(payload_limit: usize) -> Arc<Self> {
        Arc::new(Self {
            nodes: RwLock::new(HashMap::new()),
            next_node: AtomicU64::new(0),
            payload_limit,
            dropped: AtomicU64::new(0),
            self_echoes_skipped: AtomicU64::new(0),
            malformed: AtomicU64::new(0),
            unsendable: AtomicU64::new(0),
            _spec: PhantomData,
        })
    }

    /// Join a subscriber set to this hub, returning the bus to hand
    /// [`PubsubBuilder::with_bus`](crate::pub_sub::PubsubBuilder::with_bus).
    ///
    /// Spawns the node's inbound task, which ends when the returned bus is
    /// dropped.
    pub fn bus(self: &Arc<Self>, context: BusContext<S>) -> Arc<dyn Bus<S>> {
        let node = self.next_node.fetch_add(1, Ordering::Relaxed);
        let origin = Origin::new();
        let (sender, receiver) = mpsc::channel(HUB_QUEUE);
        self.nodes.write().insert(node, sender);

        spawn(Self::inbound(
            self.clone(),
            receiver,
            context.delivery(),
            origin.clone(),
        ));

        Arc::new(MemoryBus {
            hub: self.clone(),
            node,
            origin,
        })
    }

    /// Deliver what the hub hands this node, discarding its own echo.
    async fn inbound(
        hub: Arc<Self>,
        mut receiver: mpsc::Receiver<Arc<str>>,
        delivery: LocalDelivery<S>,
        origin: Origin,
    ) {
        while let Some(payload) = receiver.recv().await {
            match classify::<S::Event>(&payload, &origin) {
                Inbound::Deliver(event) => delivery.deliver(event),
                Inbound::SelfEcho => {
                    hub.self_echoes_skipped.fetch_add(1, Ordering::Relaxed);
                }
                Inbound::Malformed(err) => {
                    hub.malformed.fetch_add(1, Ordering::Relaxed);
                    tracing::debug!("memory bus node {origin} got an undecodable payload: {err}");
                }
            }
        }
    }

    /// Nodes currently joined.
    pub fn connected(&self) -> usize {
        self.nodes.read().len()
    }

    /// Events a full node queue cost, over the hub's life.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Own-origin events nodes have discarded, proving the echo path runs.
    pub fn self_echoes_skipped(&self) -> u64 {
        self.self_echoes_skipped.load(Ordering::Relaxed)
    }

    /// Payloads a node could not decode.
    pub fn malformed(&self) -> u64 {
        self.malformed.load(Ordering::Relaxed)
    }

    /// Events that never reached the wire, because they would not encode or
    /// were past the payload limit.
    pub fn unsendable(&self) -> u64 {
        self.unsendable.load(Ordering::Relaxed)
    }

    /// Queue a payload for every node, the publishing one included.
    fn broadcast(&self, payload: Arc<str>) {
        let mut closed = Vec::new();

        {
            let nodes = self.nodes.read();
            for (node, sender) in nodes.iter() {
                match sender.try_send(payload.clone()) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                        tracing::debug!(
                            "memory bus queue for node {node} is full; dropped {dropped} events so far"
                        );
                    }
                    Err(TrySendError::Closed(_)) => closed.push(*node),
                }
            }
        }

        if !closed.is_empty() {
            let mut nodes = self.nodes.write();
            for node in closed {
                nodes.remove(&node);
                tracing::debug!("memory bus node {node} stopped reading; unregistered it");
            }
        }
    }

    fn remove(&self, node: u64) {
        self.nodes.write().remove(&node);
    }
}

/// One instance's view of a [`MemoryHub`].
#[allow(missing_debug_implementations)]
pub struct MemoryBus<S>
where
    S: Spec + 'static,
{
    hub: Arc<MemoryHub<S>>,
    node: u64,
    origin: Origin,
}

impl<S> Bus<S> for MemoryBus<S>
where
    S: Spec + 'static,
{
    /// Queues the event for every node synchronously, which is what fixes the
    /// order peers see for this origin.
    fn forward(&self, event: &S::Event) {
        match encode(&self.origin, event, self.hub.payload_limit) {
            Ok(payload) => self.hub.broadcast(payload.into()),
            Err(err) => {
                self.hub.unsendable.fetch_add(1, Ordering::Relaxed);
                tracing::debug!("memory bus cannot forward an event: {err}");
            }
        }
    }
}

impl<S> Drop for MemoryBus<S>
where
    S: Spec + 'static,
{
    fn drop(&mut self) {
        self.hub.remove(self.node);
    }
}
