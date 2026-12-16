//! Publish/Subscribe core
//!
//! Transport-agnostic pub/sub primitives shared by the mint and the wallet.
//!
//! [`Pubsub`] owns the subscriber index and fans an event out to the
//! subscribers in this process. Whether that event also travels to other
//! processes is the one decision behind [`Bus`], so distribution is a
//! cross-cutting concern rather than a change at each publish call site. With
//! no bus, published events stay in-process, which is what every release has
//! shipped.
//!
//! `README.md`, next to this file, carries the architecture, the usage and
//! what a [`Bus`] implementation has to respect.
//!
//! Terms used throughout the module:
//! - **Event**: a domain object that maps to one or more `Topic`s via `Event::get_topics`.
//! - **Topic**: an index/type that defines storage and matching semantics.
//! - **SubscriptionRequest**: a domain-specific filter that can be converted into
//!   low-level transport messages (e.g., WebSocket subscribe frames).
//! - **Spec**: type bundle tying `Event`, `Topic`, `SubscriptionId`, and serialization.
//! - **Bus**: carries a published event to peer instances, and injects theirs
//!   back through [`LocalDelivery`].
//! - **Demand**: the topics this process is subscribed to, read by a bus that
//!   has to ask its far side for them ([`DemandHandle`]).

mod builder;
mod bus;
mod demand;
mod error;
mod latest;
mod pubsub;
mod subscriber;
#[cfg(any(test, feature = "test"))]
pub mod test;
mod types;
mod wire;

pub use self::builder::PubsubBuilder;
pub use self::bus::{Bus, BusContext, LocalDelivery, ShutdownSignal};
pub use self::demand::DemandHandle;
pub use self::error::Error;
pub use self::pubsub::Pubsub;
pub use self::subscriber::{ActiveSubscription, Subscriber, SubscriptionRequest};
pub use self::types::*;
pub use self::wire::{classify, encode, Inbound, Origin, Unsendable};
