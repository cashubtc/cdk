use core::fmt;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use cdk::mint::QuoteId;
use cdk::nuts::nut17::ws::JSON_RPC_VERSION;
use cdk::nuts::nut17::NotificationPayload;
use cdk::subscription::{Params, SubId};
use cdk::ws::{
    notification_to_ws_message, NotificationInner, WsErrorBody, WsMessageOrResponse,
    WsMethodRequest, WsRequest, WsUnsubscribeRequest,
};
use cdk_common::terminal::escape_control;
use futures::StreamExt;
use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use tokio::sync::mpsc;

use crate::MintState;

mod error;
mod subscribe;
mod unsubscribe;

pub(crate) const MAX_SUBSCRIPTIONS_PER_CONNECTION: usize = 100;
pub(crate) const MAX_FILTERS_PER_SUBSCRIPTION: usize = 1000;
pub(crate) const MAX_WS_MESSAGE_SIZE: usize = 512 * 1024;
pub(crate) const MAX_WS_FRAME_SIZE: usize = MAX_WS_MESSAGE_SIZE;

enum EnvelopeKey {
    JsonRpc,
    Method,
    Id,
    Other,
}

impl<'de> Deserialize<'de> for EnvelopeKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct KeyVisitor;

        impl Visitor<'_> for KeyVisitor {
            type Value = EnvelopeKey;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object key")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(match value {
                    "jsonrpc" => EnvelopeKey::JsonRpc,
                    "method" => EnvelopeKey::Method,
                    "id" => EnvelopeKey::Id,
                    _ => EnvelopeKey::Other,
                })
            }
        }

        deserializer.deserialize_str(KeyVisitor)
    }
}

struct JsonRpcProbe(bool);

impl<'de> Deserialize<'de> for JsonRpcProbe {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ProbeVisitor;

        impl<'de> Visitor<'de> for ProbeVisitor {
            type Value = JsonRpcProbe;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("any JSON value")
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(JsonRpcProbe(false))
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(JsonRpcProbe(false))
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(JsonRpcProbe(false))
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(JsonRpcProbe(false))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(JsonRpcProbe(value == JSON_RPC_VERSION))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(JsonRpcProbe(false))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(JsonRpcProbe(false))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(JsonRpcProbe(false))
            }
        }

        deserializer.deserialize_any(ProbeVisitor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MethodProbe {
    Subscribe,
    Unsubscribe,
    Unknown,
    Invalid,
}

impl<'de> Deserialize<'de> for MethodProbe {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ProbeVisitor;

        impl<'de> Visitor<'de> for ProbeVisitor {
            type Value = MethodProbe;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("any JSON value")
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(MethodProbe::Invalid)
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(MethodProbe::Invalid)
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(MethodProbe::Invalid)
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(MethodProbe::Invalid)
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(match value {
                    "subscribe" => MethodProbe::Subscribe,
                    "unsubscribe" => MethodProbe::Unsubscribe,
                    _ => MethodProbe::Unknown,
                })
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(MethodProbe::Invalid)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(MethodProbe::Invalid)
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(MethodProbe::Invalid)
            }
        }

        deserializer.deserialize_any(ProbeVisitor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdProbe {
    Absent,
    Valid(usize),
    Invalid,
}

impl<'de> Deserialize<'de> for IdProbe {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ProbeVisitor;

        impl<'de> Visitor<'de> for ProbeVisitor {
            type Value = IdProbe;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("any JSON value")
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(IdProbe::Invalid)
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(IdProbe::Invalid)
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                match usize::try_from(value) {
                    Ok(id) => Ok(IdProbe::Valid(id)),
                    Err(_) => Ok(IdProbe::Invalid),
                }
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(IdProbe::Invalid)
            }

            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(IdProbe::Invalid)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(IdProbe::Invalid)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(IdProbe::Invalid)
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(IdProbe::Invalid)
            }
        }

        deserializer.deserialize_any(ProbeVisitor)
    }
}

enum EnvelopeProbe {
    NonObject,
    Object {
        jsonrpc_valid: bool,
        method: Option<MethodProbe>,
        id: IdProbe,
    },
}

impl<'de> Deserialize<'de> for EnvelopeProbe {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ProbeVisitor;

        impl<'de> Visitor<'de> for ProbeVisitor {
            type Value = EnvelopeProbe;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("any JSON value")
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(EnvelopeProbe::NonObject)
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(EnvelopeProbe::NonObject)
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(EnvelopeProbe::NonObject)
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(EnvelopeProbe::NonObject)
            }

            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(EnvelopeProbe::NonObject)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(EnvelopeProbe::NonObject)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(EnvelopeProbe::NonObject)
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut jsonrpc_valid = false;
                let mut method = None;
                let mut id = IdProbe::Absent;

                while let Some(key) = map.next_key::<EnvelopeKey>()? {
                    match key {
                        EnvelopeKey::JsonRpc => {
                            jsonrpc_valid = map.next_value::<JsonRpcProbe>()?.0;
                        }
                        EnvelopeKey::Method => {
                            method = Some(map.next_value::<MethodProbe>()?);
                        }
                        EnvelopeKey::Id => {
                            id = map.next_value::<IdProbe>()?;
                        }
                        EnvelopeKey::Other => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                Ok(EnvelopeProbe::Object {
                    jsonrpc_valid,
                    method,
                    id,
                })
            }
        }

        deserializer.deserialize_any(ProbeVisitor)
    }
}

#[derive(Deserialize)]
struct ParamsEnvelope<T> {
    params: T,
}

async fn process(
    context: &mut WsContext,
    body: WsRequest,
) -> Result<serde_json::Value, serde_json::Error> {
    let response = match body.method {
        WsMethodRequest::Subscribe(sub) => subscribe::handle(context, sub).await,
        WsMethodRequest::Unsubscribe(unsub) => unsubscribe::handle(context, unsub).await,
    }
    .map_err(WsErrorBody::from);

    let response: WsMessageOrResponse = (body.id, response).into();

    serde_json::to_value(response)
}

/// Inspect the JSON-RPC envelope with a streaming visitor that skips `params`
/// and unknown fields via [`IgnoredAny`], avoiding `serde_json::Value` DOM
/// construction and flattened buffering. Only frames with a valid JSON-RPC 2.0
/// envelope and a known method proceed to deserialize `params`.
fn deserialize_request(text: &str) -> Result<WsRequest, (String, Option<usize>)> {
    let probe =
        serde_json::from_str::<EnvelopeProbe>(text).map_err(|err| (err.to_string(), None))?;

    let EnvelopeProbe::Object {
        jsonrpc_valid,
        method,
        id,
    } = probe
    else {
        return Err(("expected JSON object".to_owned(), None));
    };

    let request_id = match id {
        IdProbe::Valid(request_id) => Some(request_id),
        IdProbe::Absent | IdProbe::Invalid => None,
    };

    if !jsonrpc_valid {
        return Err(("invalid jsonrpc version".to_owned(), request_id));
    }

    let method = match method {
        Some(method @ (MethodProbe::Subscribe | MethodProbe::Unsubscribe)) => method,
        Some(MethodProbe::Unknown) => return Err(("unknown method".to_owned(), request_id)),
        None | Some(MethodProbe::Invalid) => return Err(("invalid method".to_owned(), request_id)),
    };

    let Some(request_id) = request_id else {
        return Err(("missing or invalid request id".to_owned(), None));
    };

    let method_request = match method {
        MethodProbe::Subscribe => {
            let envelope = serde_json::from_str::<ParamsEnvelope<Params>>(text)
                .map_err(|err| (err.to_string(), Some(request_id)))?;
            WsMethodRequest::Subscribe(envelope.params)
        }
        MethodProbe::Unsubscribe => {
            let envelope = serde_json::from_str::<ParamsEnvelope<WsUnsubscribeRequest>>(text)
                .map_err(|err| (err.to_string(), Some(request_id)))?;
            WsMethodRequest::Unsubscribe(envelope.params)
        }
        MethodProbe::Unknown | MethodProbe::Invalid => {
            return Err(("invalid method".to_owned(), Some(request_id)));
        }
    };

    Ok(WsRequest {
        jsonrpc: JSON_RPC_VERSION.to_owned(),
        method: method_request,
        id: request_id,
    })
}

fn error_response(
    request_id: usize,
    error: WsError,
) -> Result<serde_json::Value, serde_json::Error> {
    let response: WsMessageOrResponse = (request_id, Err(WsErrorBody::from(error))).into();
    serde_json::to_value(response)
}

pub use error::WsError;

pub struct WsContext {
    state: MintState,
    subscriptions: HashMap<Arc<SubId>, tokio::task::JoinHandle<()>>,
    publisher: mpsc::Sender<(Arc<SubId>, NotificationPayload<QuoteId>)>,
}

impl Drop for WsContext {
    fn drop(&mut self) {
        for (_, handle) in self.subscriptions.drain() {
            handle.abort();
        }
    }
}

/// Main function for websocket connections
///
/// This function will handle all incoming websocket connections and keep them in their own loop.
///
/// For simplicity sake this function will spawn tasks for each subscription and
/// keep them in a hashmap, and will have a single subscriber for all of them.
pub async fn main_websocket(mut socket: WebSocket, state: MintState) {
    let (publisher, mut subscriber) = mpsc::channel(100);
    let mut context = WsContext {
        state,
        subscriptions: HashMap::new(),
        publisher,
    };

    loop {
        tokio::select! {
            Some((sub_id, payload)) = subscriber.recv() => {
                if !context.subscriptions.contains_key(&sub_id) {
                    // It may be possible an incoming message has come from a dropped Subscriptions that has not yet been
                    // unsubscribed from the subscription manager, just ignore it.
                    continue;
                }
                let notification = notification_to_ws_message(NotificationInner {
                    sub_id,
                    payload,
                });
                let message = match serde_json::to_string(&notification) {
                    Ok(message) => message,
                    Err(err) => {
                        tracing::error!("Could not serialize notification: {}", err);
                        continue;
                    }
                };

                if let Err(err)= socket.send(Message::Text(message.into())).await {
                    tracing::error!("Could not send websocket message: {}", err);
                    break;
                }
            }

            Some(from_ws) = socket.next() => {
                let message = match from_ws {
                    Ok(message) => message,
                    Err(err) => {
                        tracing::error!("ws-error: {err}");
                        break;
                    }
                };
                let parsed = match &message {
                    Message::Text(text) => deserialize_request(text.as_str()),
                    Message::Binary(bin) => {
                        let text: Cow<'_, str> = String::from_utf8_lossy(bin);
                        deserialize_request(&text)
                    }
                    Message::Ping(_) => {
                        if let Message::Ping(payload) = message {
                            // Reply with Pong with same payload
                            if let Err(e) = socket.send(Message::Pong(payload)).await {
                                tracing::error!("failed to send pong: {e}");
                                break;
                            }
                        }
                        continue;
                    }
                    Message::Pong(_) => {
                        tracing::error!("Unexpected pong");
                        continue;
                    }
                    Message::Close(frame) => {
                        if let Some(CloseFrame { code, reason }) = frame {
                            tracing::info!(
                                "ws-close: code={code:?} reason='{}'",
                                escape_control(reason)
                            );
                        } else {
                            tracing::info!("ws-close: no frame");
                        }

                        let _ = socket.send(Message::Close(Some(CloseFrame {
                            code: axum::extract::ws::close_code::NORMAL,
                            reason: "bye!".into(),
                        }))).await;
                        break;
                    }
                };
                drop(message);

                let result = match parsed {
                    Ok(request) => process(&mut context, request).await,
                    Err((err, request_id)) => {
                        tracing::error!("Could not parse request: {}", err);
                        match request_id {
                            Some(request_id) => {
                                error_response(request_id, WsError::InvalidParams)
                            }
                            None => continue,
                        }
                    }
                };

                match result {
                    Ok(result) => {
                        if let Err(err) = socket
                            .send(Message::Text(result.to_string().into()))
                            .await
                        {
                            tracing::error!("Could not send request: {}", err);
                            break;
                        }
                    }
                    Err(err) => {
                        tracing::error!("Error serializing response: {}", err);
                        break;
                    }
                }
            }
            else =>  {
                // Unexpected, we should exit the loop
                tracing::warn!("Unexpected event, closing ws");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use cdk::mint::{Mint, QuoteId};
    use cdk::nuts::nut02::KeySetVersion;
    use cdk::nuts::nut17::{MAX_CUSTOM_KIND_LEN, MAX_SUBSCRIPTION_ID_LEN};
    use cdk::nuts::{CurrencyUnit, MintInfo};
    use cdk::subscription::{Params, SubId};
    use cdk::ws::WsUnsubscribeRequest;
    use cdk_signatory::db_signatory::DbSignatory;
    use cdk_signatory::signatory::{RotateKeyArguments, Signatory};
    use cdk_sqlite::mint::memory;

    use super::*;
    use crate::cache::HttpCache;

    #[test]
    fn oversized_subscription_fields_return_invalid_params() {
        for request in [
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "subscribe",
                "params": {
                    "kind": "bolt11_mint_quote",
                    "filters": [],
                    "subId": "a".repeat(MAX_SUBSCRIPTION_ID_LEN + 1),
                },
                "id": 1,
            }),
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "subscribe",
                "params": {
                    "kind": "a".repeat(MAX_CUSTOM_KIND_LEN + 1),
                    "filters": [],
                    "subId": "subscription",
                },
                "id": 2,
            }),
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "unsubscribe",
                "params": {
                    "subId": "a".repeat(MAX_SUBSCRIPTION_ID_LEN + 1),
                },
                "id": 3,
            }),
        ] {
            let (err, request_id) =
                deserialize_request(&request.to_string()).expect_err("oversized request");
            assert!(
                err.to_string().contains("exceeds"),
                "unexpected error: {err}"
            );

            let response = error_response(request_id.expect("request ID"), WsError::InvalidParams)
                .expect("error response");
            assert_eq!(response["error"]["code"], serde_json::json!(-32602));
            assert_eq!(
                response["error"]["message"],
                serde_json::json!("Invalid params")
            );
            assert_eq!(response["jsonrpc"], serde_json::json!("2.0"));
            assert_eq!(response["id"], request["id"]);
        }
    }

    async fn create_test_mint_with_limits(max_inputs: usize, max_outputs: usize) -> Arc<Mint> {
        let localstore = Arc::new(memory::empty().await.expect("in-memory db"));

        let seed = [0u8; 32];
        let mut supported_units = HashMap::new();
        let amounts: Vec<u64> = (0..8).map(|i| 2u64.pow(i)).collect();
        supported_units.insert(CurrencyUnit::Sat, (0u64, amounts));

        let signatory = Arc::new(
            DbSignatory::new(
                localstore.clone(),
                &seed,
                supported_units.clone(),
                HashMap::new(),
            )
            .await
            .expect("signatory"),
        );

        for (unit, (fee, amounts)) in &supported_units {
            signatory
                .rotate_keyset(RotateKeyArguments {
                    unit: unit.clone(),
                    amounts: amounts.clone(),
                    input_fee_ppk: *fee,
                    keyset_id_type: KeySetVersion::Version00,
                    final_expiry: None,
                })
                .await
                .expect("rotate keyset");
        }

        Arc::new(
            Mint::new(
                MintInfo::default(),
                signatory,
                localstore,
                HashMap::new(),
                max_inputs,
                max_outputs,
            )
            .await
            .expect("mint"),
        )
    }

    async fn create_test_mint() -> Arc<Mint> {
        create_test_mint_with_limits(1000, 1000).await
    }

    fn make_params(sub_id: &str) -> Params {
        // A non-empty filter is required so the subscription is registered in
        // the TopicTree and the internal channel stays open.  Without a filter
        // the channel closes immediately and the ActiveSubscription is dropped
        // before the test can observe the active_subscribers count.
        Params {
            kind: cdk::nuts::nut17::Kind::Bolt11MintQuote,
            filters: vec![QuoteId::new().to_string()],
            id: Arc::new(SubId::from(sub_id)),
        }
    }

    fn make_context(mint: Arc<Mint>) -> WsContext {
        let state = MintState {
            mint,
            cache: Arc::new(HttpCache::default()),
        };
        let (publisher, _receiver) = tokio::sync::mpsc::channel(100);
        WsContext {
            state,
            subscriptions: HashMap::new(),
            publisher,
        }
    }

    /// Verify that unsubscribing leaks the background task and leaves the
    /// subscription registered in the pub/sub manager.
    ///
    /// This test is expected to FAIL until the fix is applied: after an
    /// explicit unsubscribe the `active_subscribers` count must return to 0,
    /// but the current code only removes the `JoinHandle` from the map without
    /// aborting the task (which owns the `ActiveSubscription`).
    #[tokio::test]
    async fn test_unsubscribe_cleans_up_active_subscription() {
        let mint = create_test_mint().await;
        let pubsub = mint.pubsub_manager();
        let mut context = make_context(mint);

        // Subscribe
        subscribe::handle(&mut context, make_params("sub-1"))
            .await
            .expect("subscribe");

        // Give the spawned task a moment to register
        tokio::task::yield_now().await;

        assert_eq!(
            pubsub.active_subscribers(),
            1,
            "should have 1 active subscriber after subscribe"
        );

        // Unsubscribe
        unsubscribe::handle(
            &mut context,
            WsUnsubscribeRequest {
                sub_id: Arc::new(SubId::from("sub-1")),
            },
        )
        .await
        .expect("unsubscribe");

        // The task must be aborted and the ActiveSubscription dropped so the
        // pub/sub index is cleaned up.  Without the fix this will be 1.
        tokio::task::yield_now().await;
        assert_eq!(
            pubsub.active_subscribers(),
            0,
            "active_subscribers should be 0 after explicit unsubscribe"
        );
    }

    /// Verify that dropping the `WsContext` (i.e. client disconnect) leaks
    /// background tasks and leaves subscriptions registered in the pub/sub
    /// manager.
    ///
    /// This test is expected to FAIL until the fix is applied: when the
    /// context is dropped all spawned tasks must be aborted so the
    /// `ActiveSubscription` destructor cleans up the pub/sub indexes.
    #[tokio::test]
    async fn test_context_drop_cleans_up_active_subscriptions() {
        let mint = create_test_mint().await;
        let pubsub = mint.pubsub_manager();
        let mut context = make_context(mint);

        // Subscribe twice with different IDs
        subscribe::handle(&mut context, make_params("sub-A"))
            .await
            .expect("subscribe A");
        subscribe::handle(&mut context, make_params("sub-B"))
            .await
            .expect("subscribe B");

        tokio::task::yield_now().await;
        assert_eq!(
            pubsub.active_subscribers(),
            2,
            "should have 2 active subscribers"
        );

        // Simulate client disconnect by dropping the context
        drop(context);

        // All tasks must be aborted and both ActiveSubscriptions dropped.
        // Without the fix this will remain 2.
        tokio::task::yield_now().await;
        assert_eq!(
            pubsub.active_subscribers(),
            0,
            "active_subscribers should be 0 after context drop (disconnect)"
        );
    }

    #[tokio::test]
    async fn test_per_connection_subscription_count_limit() {
        let mint = create_test_mint().await;
        let pubsub = mint.pubsub_manager();
        let mut context = make_context(mint);

        for i in 0..MAX_SUBSCRIPTIONS_PER_CONNECTION {
            subscribe::handle(&mut context, make_params(&format!("sub-cap-{i}")))
                .await
                .expect("subscribe before cap should succeed");
        }

        tokio::task::yield_now().await;
        assert_eq!(
            pubsub.active_subscribers(),
            MAX_SUBSCRIPTIONS_PER_CONNECTION,
            "should have subscribers up to the per-connection cap"
        );

        let over_cap = subscribe::handle(
            &mut context,
            make_params(&format!("sub-cap-{MAX_SUBSCRIPTIONS_PER_CONNECTION}")),
        )
        .await;

        assert!(
            over_cap.is_err(),
            "subscription over the per-connection cap should be rejected"
        );
        assert_eq!(
            pubsub.active_subscribers(),
            MAX_SUBSCRIPTIONS_PER_CONNECTION,
            "rejected subscription should not allocate a pub/sub subscriber"
        );
    }

    #[tokio::test]
    async fn test_subscription_filter_count_not_tied_to_max_inputs() {
        let mint = create_test_mint_with_limits(2, 2).await;
        let mut context = make_context(mint);

        let params = Params {
            kind: cdk::nuts::nut17::Kind::Bolt11MintQuote,
            filters: (0..5).map(|_| QuoteId::new().to_string()).collect(),
            id: Arc::new(SubId::from("sub-many-filters")),
        };

        let result = subscribe::handle(&mut context, params).await;
        assert!(
            result.is_ok(),
            "subscription filter count must not be capped by mint max_inputs; got {:?}",
            result.as_ref().err()
        );
    }

    #[test]
    fn streaming_request_parser_handles_field_order_and_missing_params() {
        let reordered = r#"{"params":{"subId":"sub-1"},"id":9,"method":"unsubscribe","jsonrpc":"2.0","extra":{"nested":[1,2,3]}}"#;
        let parsed = deserialize_request(reordered).expect("reordered unsubscribe");
        assert_eq!(parsed.id, 9);
        assert!(matches!(parsed.method, WsMethodRequest::Unsubscribe(_)));

        let missing_params = r#"{"jsonrpc":"2.0","method":"subscribe","id":11}"#;
        let (_, request_id) = deserialize_request(missing_params).expect_err("missing params");
        assert_eq!(request_id, Some(11));

        let bad_version = r#"{"jsonrpc":"1.0","method":"subscribe","params":{"kind":"bolt11_mint_quote","filters":[],"subId":"s"},"id":12}"#;
        let (_, request_id) = deserialize_request(bad_version).expect_err("bad jsonrpc version");
        assert_eq!(request_id, Some(12));

        let unknown_method = r#"{"jsonrpc":"2.0","method":"resubscribe","params":{},"id":13}"#;
        let (_, request_id) = deserialize_request(unknown_method).expect_err("unknown method");
        assert_eq!(request_id, Some(13));

        for non_object in ["true", "123", "null", "\"text\"", "[1,2,3]"] {
            let (_, request_id) = deserialize_request(non_object).expect_err("non-object request");
            assert_eq!(request_id, None, "{non_object} should have no request id");
        }

        let syntax_error_in_params =
            r#"{"jsonrpc":"2.0","method":"resubscribe","id":4,"params":[1,2,"#;
        let (_, request_id) =
            deserialize_request(syntax_error_in_params).expect_err("syntax error in params");
        assert_eq!(request_id, None);
    }

    async fn read_http_response_head(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;

        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut chunk).await.expect("read response");
            assert!(n > 0, "connection closed before HTTP response headers");
            buf.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    async fn send_ws_upgrade(addr: std::net::SocketAddr) -> (tokio::net::TcpStream, String) {
        use tokio::io::AsyncWriteExt;

        let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let req = format!(
            "GET /v1/ws HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .await
            .expect("write upgrade");
        let head = read_http_response_head(&mut stream).await;
        (stream, head)
    }

    #[tokio::test]
    async fn ws_handler_rejects_oversized_messages() {
        use axum::routing::get;
        use axum::Router;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mint = create_test_mint().await;
        let state = MintState {
            mint,
            cache: Arc::new(HttpCache::default()),
        };
        let router = Router::new()
            .route("/v1/ws", get(crate::router_handlers::ws_handler))
            .with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let (mut stream, head) = send_ws_upgrade(addr).await;
        assert!(head.starts_with("HTTP/1.1 101"));

        // Send a single masked text frame exceeding MAX_WS_MESSAGE_SIZE.
        let payload_len = (MAX_WS_MESSAGE_SIZE + 1) as u64;
        let mask = [0u8; 4];
        let mut header = Vec::with_capacity(14);
        header.push(0x81); // FIN + Text
        header.push(0x80 | 127); // MASK + 64-bit extended length
        header.extend_from_slice(&payload_len.to_be_bytes());
        header.extend_from_slice(&mask);
        stream.write_all(&header).await.expect("write frame header");

        let chunk = vec![b'a'; 8192];
        let mut remaining = payload_len as usize;
        while remaining > 0 {
            let to_write = remaining.min(chunk.len());
            if stream.write_all(&chunk[..to_write]).await.is_err() {
                break;
            }
            remaining -= to_write;
        }

        let mut response = vec![0u8; 1024];
        let read_result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.read(&mut response),
        )
        .await
        .expect("server should close oversized connection");

        match read_result {
            Ok(0) | Err(_) => {}
            Ok(n) => {
                // If the server sent a Close frame before EOF, opcode must be Close (0x8), not Text (0x1).
                assert_eq!(
                    response[0] & 0x0f,
                    0x08,
                    "oversized frame must not produce a JSON-RPC text response (got {} bytes)",
                    n
                );
            }
        }

        server.abort();
    }
}
