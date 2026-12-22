//! Origin tagging and the envelope every wire bus puts an event in.
//!
//! A broadcast transport hands a publisher its own event back: Postgres echoes
//! a `NOTIFY` to the session that sent it, and a Redis connection that both
//! publishes and subscribes sees its own message. Suppressing that echo is a
//! rule every broadcast bus has to follow, so the tag it turns on and the
//! decision it drives live here rather than in each backend.

use std::fmt;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Identifies the process that published an event.
///
/// Globally unique rather than process-local, because two instances sharing a
/// channel must never collide and silently discard each other's events as their
/// own.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Origin(String);

impl Origin {
    /// Mint a fresh origin for this process.
    pub fn new() -> Self {
        Self(Uuid::new_v4().to_string())
    }

    /// The tag as it travels on the wire.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for Origin {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Envelope written to the wire, borrowing the event to avoid a clone.
#[derive(Serialize)]
struct OutEnvelope<'a, E> {
    origin: &'a str,
    event: &'a E,
}

/// Envelope read back off the wire.
#[derive(Deserialize)]
struct InEnvelope<E> {
    origin: String,
    event: E,
}

/// What to do with an inbound wire payload.
#[derive(Debug)]
pub enum Inbound<E> {
    /// A peer's event, to deliver locally.
    Deliver(E),
    /// This instance's own event handed back by the transport.
    SelfEcho,
    /// Undecodable payload, carrying the error so a listener can say why a
    /// peer's event was dropped.
    Malformed(serde_json::Error),
}

/// Why an event cannot go on the wire at all.
#[derive(Debug)]
pub enum Unsendable {
    /// Envelope past the transport's payload limit.
    Oversized(usize),
    /// Envelope that does not serialize as JSON.
    Serialize(serde_json::Error),
}

impl fmt::Display for Unsendable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Oversized(len) => write!(f, "envelope of {len} bytes exceeds the payload limit"),
            Self::Serialize(err) => write!(f, "failed to serialize event: {err}"),
        }
    }
}

impl std::error::Error for Unsendable {}

/// Decode an inbound payload and decide what to do with it.
///
/// Pure, so the self-echo and malformed branches are testable without a live
/// connection.
pub fn classify<E>(payload: &str, ours: &Origin) -> Inbound<E>
where
    E: DeserializeOwned,
{
    match serde_json::from_str::<InEnvelope<E>>(payload) {
        Ok(envelope) if envelope.origin == ours.as_str() => Inbound::SelfEcho,
        Ok(envelope) => Inbound::Deliver(envelope.event),
        Err(err) => Inbound::Malformed(err),
    }
}

/// Serialize one event for the wire, or say why it cannot be forwarded.
///
/// JSON rather than CBOR, because cashu types do not round-trip through CBOR.
/// Reporting a rejection is left to the caller so a skip is aggregated like any
/// other drop instead of costing a log line per event.
pub fn encode<E>(origin: &Origin, event: &E, max_bytes: usize) -> Result<String, Unsendable>
where
    E: Serialize,
{
    let payload = serde_json::to_string(&OutEnvelope {
        origin: origin.as_str(),
        event,
    })
    .map_err(Unsendable::Serialize)?;

    if payload.len() > max_bytes {
        return Err(Unsendable::Oversized(payload.len()));
    }

    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_origins_never_collide() {
        assert_ne!(Origin::new(), Origin::new());
    }

    #[test]
    fn a_peer_event_is_delivered() {
        let peer = Origin::new();
        let ours = Origin::new();
        let payload = encode(&peer, &"hello".to_string(), 1024).expect("encodes");

        match classify::<String>(&payload, &ours) {
            Inbound::Deliver(event) => assert_eq!(event, "hello"),
            other => panic!("expected delivery, got {other:?}"),
        }
    }

    #[test]
    fn our_own_echo_is_discarded() {
        let ours = Origin::new();
        let payload = encode(&ours, &"hello".to_string(), 1024).expect("encodes");

        assert!(matches!(
            classify::<String>(&payload, &ours),
            Inbound::SelfEcho
        ));
    }

    #[test]
    fn garbage_is_malformed_not_delivered() {
        assert!(matches!(
            classify::<String>("{not json", &Origin::new()),
            Inbound::Malformed(_)
        ));
    }

    #[test]
    fn an_envelope_past_the_limit_is_refused() {
        let event = "x".repeat(256);

        match encode(&Origin::new(), &event, 64) {
            Err(Unsendable::Oversized(len)) => assert!(len > 64),
            other => panic!("expected oversized, got {other:?}"),
        }
    }
}
