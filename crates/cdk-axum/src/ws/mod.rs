use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use cdk::mint::{ConnectionGuard, QuoteId};
use cdk::nuts::nut17::ws::{WsErrorResponse, JSON_RPC_VERSION};
use cdk::nuts::nut17::NotificationPayload;
use cdk::subscription::{Params, SubId};
use cdk::ws::{
    notification_to_ws_message, NotificationInner, WsErrorBody, WsMessageOrResponse,
    WsMethodRequest, WsRequest,
};
use cdk_common::terminal::escape_control;
use futures::StreamExt;
use serde_json::error::Category;
use tokio::sync::{mpsc, watch};

use crate::MintState;

mod error;
mod limits;
mod subscribe;
mod unsubscribe;

pub(crate) use limits::{WsConnectionGuard, WsConnectionLimiter};
pub use limits::{WsLimits, WsLimitsError, WsLimitsField};

/// How many notifications a connection queues for its client. A subscription
/// forwarder drops what does not fit, except while the connection is closing.
const QUEUE_SIZE: usize = 100;

/// How long a stopping mint waits for a client to take the notifications
/// still owed to it and its close frame.
const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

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

/// Why a frame is not processed, and whether the client hears about it.
#[derive(Debug)]
enum Rejection {
    /// A notification, which JSON-RPC 2.0 section 4.1 forbids answering.
    Ignored,
    /// An error to send back, with the request id when one could be recovered.
    Answered(WsError, Option<usize>),
}

/// Parse a request, and on failure say whether the client is answered at all,
/// with which JSON-RPC error, and which request id can still be echoed back.
///
/// The happy path deserializes straight from the text. Only a rejected frame
/// pays for the `serde_json::Value` tree, which is several times the size of the
/// message and is needed solely to classify the failure and recover the id. Any
/// category but [`Category::Data`] means the bytes were not JSON at all, so
/// there is no document to read an id out of.
///
/// The version is checked here as well as in [`classify_request`] because
/// `jsonrpc` is an ordinary `String` on the wire type: a frame naming another
/// version still deserializes when the rest of it is well formed, and would
/// otherwise reach the handler without ever passing the classifier.
fn deserialize_request(text: &str) -> Result<WsRequest, Rejection> {
    let err = match serde_json::from_str::<WsRequest>(text) {
        Ok(request) if request.jsonrpc == JSON_RPC_VERSION => return Ok(request),
        Ok(_) => return Err(Rejection::Answered(WsError::InvalidRequest, None)),
        Err(err) => err,
    };

    if err.classify() != Category::Data {
        return Err(Rejection::Answered(WsError::ParseError, None));
    }

    let value = match serde_json::from_str::<serde_json::Value>(text) {
        Ok(value) => value,
        Err(reparse_err) => {
            tracing::debug!("Could not re-read a rejected ws request: {reparse_err}");
            return Err(Rejection::Answered(WsError::ParseError, None));
        }
    };

    Err(classify_request(&value, &err))
}

/// Decide what a frame that is valid JSON but not a valid request earns.
///
/// The envelope is judged structurally rather than from serde's wording, and the
/// order is load-bearing: only a well-formed 2.0 request object can be a
/// notification, so a bad envelope is still answered with -32600 instead of
/// being dropped. An `id` that is present but cannot be a `usize` is a request
/// this server cannot answer by id, so it earns -32600 as well.
///
/// The one thing the document cannot answer is whether a well-formed method name
/// is one the enum knows, since the variants live in `cashu`; serde reports that
/// as an `unknown variant` error, and `unknown_method_is_reported_as_unknown_variant`
/// pins that wording so a serde change cannot quietly turn -32601 back into
/// -32602.
fn classify_request(value: &serde_json::Value, err: &serde_json::Error) -> Rejection {
    let invalid_request = Rejection::Answered(WsError::InvalidRequest, None);

    let Some(object) = value.as_object() else {
        return invalid_request;
    };

    if object.get("jsonrpc").and_then(serde_json::Value::as_str) != Some(JSON_RPC_VERSION) {
        return invalid_request;
    }

    if object
        .get("method")
        .and_then(serde_json::Value::as_str)
        .is_none()
    {
        return invalid_request;
    }

    let Some(id) = object.get("id") else {
        return Rejection::Ignored;
    };

    let Some(request_id) = id.as_u64().and_then(|id| usize::try_from(id).ok()) else {
        return invalid_request;
    };

    if err.to_string().starts_with("unknown variant") {
        Rejection::Answered(WsError::MethodNotFound, Some(request_id))
    } else {
        Rejection::Answered(WsError::InvalidParams, Some(request_id))
    }
}

fn error_response(
    request_id: Option<usize>,
    error: WsError,
) -> Result<serde_json::Value, serde_json::Error> {
    let response: WsMessageOrResponse =
        WsErrorResponse::new(request_id, WsErrorBody::from(error)).into();
    serde_json::to_value(response)
}

pub use error::WsError;

/// One subscription of a connection.
struct Subscription {
    /// What the client asked for, to subscribe to it again.
    params: Params,
    /// The task handing its notifications to the connection.
    forwarder: tokio::task::JoinHandle<()>,
}

pub struct WsContext {
    state: MintState,
    subscriptions: HashMap<Arc<SubId>, Subscription>,
    publisher: mpsc::Sender<(Arc<SubId>, NotificationPayload<QuoteId>)>,
    /// Set when the mint is stopping. The subscription forwarders then hand
    /// over what they have already received and end.
    flush: watch::Sender<bool>,
}

impl WsContext {
    /// End the subscription forwarders, keeping what they already received
    ///
    /// Each forwarder queues the notifications its subscription holds and
    /// ends. Unlike in normal forwarding, where a notification the queue has
    /// no room for is dropped, a forwarder now waits for room. The caller
    /// has to keep taking from the queue while this runs, and to
    /// [`close`](Self::close) the context if it gives up on it.
    async fn flush(&mut self) {
        self.flush.send_replace(true);
        let sub_ids: Vec<_> = self.subscriptions.keys().cloned().collect();
        for sub_id in sub_ids {
            if let Some(subscription) = self.subscriptions.get_mut(&sub_id) {
                let _ = (&mut subscription.forwarder).await;
            }
            // A joined handle must not be awaited again.
            self.subscriptions.remove(&sub_id);
        }
    }

    async fn close(&mut self) {
        let handles: Vec<_> = self
            .subscriptions
            .drain()
            .map(|(_, subscription)| subscription.forwarder)
            .collect();
        for handle in &handles {
            handle.abort();
        }
        for handle in handles {
            let _ = handle.await;
        }
    }
}

impl Drop for WsContext {
    fn drop(&mut self) {
        for (_, subscription) in self.subscriptions.drain() {
            subscription.forwarder.abort();
        }
    }
}

/// Main function for websocket connections
///
/// This function will handle all incoming websocket connections and keep them in their own loop.
///
/// For simplicity sake this function will spawn tasks for each subscription and
/// keep them in a hashmap, and will have a single subscriber for all of them.
///
/// The connection ends when `connection` reports that the mint is stopping:
/// the client is sent the notifications its subscriptions have received up to
/// then, followed by a "going away" close frame. Returning drops the guard
/// and lets the mint finish stopping.
///
/// `bus_status` is the state of the notification bus the connection was
/// accepted with, so a change since then is noticed here.
pub async fn main_websocket(
    mut socket: WebSocket,
    state: MintState,
    connection: ConnectionGuard,
    bus_status: watch::Receiver<Option<bool>>,
) {
    let (publisher, mut subscriber) = mpsc::channel(QUEUE_SIZE);
    let (flush, _) = watch::channel(false);
    let mut context = WsContext {
        state,
        subscriptions: HashMap::new(),
        publisher,
        flush,
    };

    let stopping = tokio::select! {
        biased;
        _ = connection.closed() => true,
        _ = serve_messages(&mut socket, &mut context, &mut subscriber, bus_status) => false,
    };
    if !stopping {
        context.close().await;
        return;
    }

    tracing::debug!("Mint is stopping, closing ws");
    // Notifications of a subscription the client has dropped may still be
    // queued. Only the active ones are owed.
    let active: HashSet<Arc<SubId>> = context.subscriptions.keys().cloned().collect();
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, async {
        // While flushing, the forwarders wait for room in the queue, so it
        // is emptied while they hand over what they hold. None of it is
        // dropped for being more than the queue takes at once.
        let flush = context.flush();
        tokio::pin!(flush);
        let mut flushing = true;
        loop {
            let next = match flushing {
                true => tokio::select! {
                    biased;
                    next = subscriber.recv() => next,
                    _ = &mut flush => {
                        flushing = false;
                        continue;
                    }
                },
                false => subscriber.try_recv().ok(),
            };
            let Some((sub_id, payload)) = next else {
                break;
            };
            if !active.contains(&sub_id) {
                continue;
            }
            let Some(message) = notification_text(sub_id, payload) else {
                continue;
            };
            if let Err(err) = socket.send(Message::Text(message.into())).await {
                tracing::debug!("Could not send websocket message while closing: {}", err);
                return;
            }
        }
        let _ = socket
            .send(Message::Close(Some(CloseFrame {
                code: axum::extract::ws::close_code::AWAY,
                reason: "mint is shutting down".into(),
            })))
            .await;
    })
    .await;
    // A client that did not keep up leaves forwarders waiting on the queue.
    context.close().await;
}

/// Serialize a subscription notification into the text of its frame.
fn notification_text(sub_id: Arc<SubId>, payload: NotificationPayload<QuoteId>) -> Option<String> {
    let notification = notification_to_ws_message(NotificationInner { sub_id, payload });
    serde_json::to_string(&notification)
        .inspect_err(|err| tracing::error!("Could not serialize notification: {}", err))
        .ok()
}

/// Tell the client to reconnect, because this connection can no longer follow
/// what it subscribed to.
async fn close_for_restart(socket: &mut WebSocket) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: axum::extract::ws::close_code::RESTART,
            reason: "mint state subscription restarted".into(),
        })))
        .await;
}

async fn serve_messages(
    socket: &mut WebSocket,
    context: &mut WsContext,
    subscriber: &mut mpsc::Receiver<(Arc<SubId>, NotificationPayload<QuoteId>)>,
    mut bus_status: watch::Receiver<Option<bool>>,
) {
    loop {
        tokio::select! {
            Ok(()) = bus_status.changed() => {
                let connected = *bus_status.borrow_and_update() != Some(false);
                if !connected {
                    tracing::debug!("Notification bus disconnected, closing ws");
                    close_for_restart(socket).await;
                    break;
                }
                // Events from peers were lost, and the bus carries new ones.
                // Closing the connection would cost the client the auth token
                // it was opened with.
                if subscribe::refresh(context).await.is_err() {
                    tracing::warn!("Could not refresh the subscriptions, closing ws");
                    close_for_restart(socket).await;
                    break;
                }
            }
            Some((sub_id, payload)) = subscriber.recv() => {
                if !context.subscriptions.contains_key(&sub_id) {
                    // It may be possible an incoming message has come from a dropped Subscriptions that has not yet been
                    // unsubscribed from the subscription manager, just ignore it.
                    continue;
                }
                let Some(message) = notification_text(sub_id, payload) else {
                    continue;
                };

                if let Err(err) = socket.send(Message::Text(message.into())).await {
                    tracing::error!("Could not send websocket message: {}", err);
                    break;
                }
            }

            from_ws = socket.next() => {
                let Some(from_ws) = from_ws else {
                    break;
                };
                let text = match from_ws {
                    Ok(Message::Text(text)) => text.to_string(),
                    Ok(Message::Binary(bin)) => String::from_utf8_lossy(&bin).to_string(),
                    Ok(Message::Ping(payload)) => {
                        // Reply with Pong with same payload
                        if let Err(e) = socket.send(Message::Pong(payload)).await {
                            tracing::error!("failed to send pong: {e}");
                            break;
                        }
                        continue;
                    },
                    Ok(Message::Pong(_payload)) => {
                        tracing::error!("Unexpected pong");
                        continue;
                    },
                    Ok(Message::Close(frame)) => {
                        if let Some(CloseFrame { code, reason }) = frame {
                            tracing::info!(
                                "ws-close: code={code:?} reason='{}'",
                                escape_control(&reason)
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
                    Err(err) => {
                        tracing::error!("ws-error: {err}");
                        break;
                    }
                };


                let result = match deserialize_request(&text) {
                    Ok(request) => process(context, request).await,
                    Err(Rejection::Ignored) => continue,
                    Err(Rejection::Answered(err, request_id)) => {
                        tracing::error!("Rejected ws request: {err:?}");
                        error_response(request_id, err)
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
    use cdk::nuts::nut17::{MAX_CUSTOM_KIND_LEN, MAX_FILTER_LEN, MAX_SUBSCRIPTION_ID_LEN};
    use cdk::nuts::nut21::{Method, ProtectedEndpoint, RoutePath};
    use cdk::nuts::{AuthRequired, CurrencyUnit, MintInfo, SecretKey, State};
    use cdk::subscription::{Params, SubId};
    use cdk::ws::WsUnsubscribeRequest;
    use cdk_common::database::MintAuthDatabase;
    use cdk_signatory::db_signatory::DbSignatory;
    use cdk_signatory::signatory::{RotateKeyArguments, Signatory};
    use cdk_sqlite::mint::{memory, MintSqliteAuthDatabase, MintSqliteDatabase};

    use super::*;
    use crate::cache::HttpCache;

    fn rejection_of(text: &str) -> serde_json::Value {
        match deserialize_request(text).expect_err("a rejected request") {
            Rejection::Answered(err, request_id) => {
                error_response(request_id, err).expect("error response")
            }
            Rejection::Ignored => panic!("{text} should have been answered"),
        }
    }

    fn is_ignored(text: &str) -> bool {
        matches!(
            deserialize_request(text).expect_err("a rejected request"),
            Rejection::Ignored
        )
    }

    /// JSON-RPC 2.0 wants the `id` member present and null here, not absent.
    #[test]
    fn malformed_json_is_a_parse_error() {
        for text in ["{not json", "", "[1, 2", "{\"jsonrpc\": }"] {
            let response = rejection_of(text);
            assert_eq!(
                response["error"]["code"],
                serde_json::json!(-32700),
                "{text:?} should be a parse error"
            );
            assert_eq!(
                response["error"]["message"],
                serde_json::json!("Parse error")
            );
            assert_eq!(response["id"], serde_json::Value::Null);
            assert!(response.get("id").is_some(), "id member must be present");
        }
    }

    #[test]
    fn unknown_method_is_method_not_found() {
        let response = rejection_of(
            &serde_json::json!({
                "jsonrpc": "2.0",
                "method": "resubscribe",
                "params": {},
                "id": 4,
            })
            .to_string(),
        );
        assert_eq!(response["error"]["code"], serde_json::json!(-32601));
        assert_eq!(
            response["error"]["message"],
            serde_json::json!("Method not found")
        );
        assert_eq!(response["id"], serde_json::json!(4));
    }

    /// `classify_request` leans on this wording to tell an unknown method from
    /// bad params, since only serde knows the enum's variants.
    #[test]
    fn unknown_method_is_reported_as_unknown_variant() {
        let err = serde_json::from_str::<WsRequest>(
            r#"{"jsonrpc":"2.0","method":"resubscribe","params":{},"id":1}"#,
        )
        .expect_err("unknown method");
        assert!(
            err.to_string().starts_with("unknown variant"),
            "serde changed its unknown-variant wording: {err}"
        );
    }

    /// These reach the version check through `classify_request`, since each also
    /// fails to deserialize.
    #[test]
    fn a_malformed_envelope_is_an_invalid_request() {
        for request in [
            serde_json::json!({"jsonrpc": "2.0", "params": {}, "id": 5}),
            serde_json::json!({"jsonrpc": "2.0", "method": 7, "params": {}, "id": 5}),
            serde_json::json!({"jsonrpc": "1.0", "method": "subscribe", "params": {}, "id": 5}),
            serde_json::json!({"method": "subscribe", "params": {}, "id": 5}),
            serde_json::json!([1, 2, 3]),
        ] {
            let response = rejection_of(&request.to_string());
            assert_eq!(
                response["error"]["code"],
                serde_json::json!(-32600),
                "{request} should be an invalid request"
            );
            assert_eq!(
                response["error"]["message"],
                serde_json::json!("Invalid Request")
            );
        }
    }

    /// JSON-RPC 2.0 section 4.1: the server must not reply to a notification,
    /// whatever else is wrong with it.
    #[test]
    fn a_notification_gets_no_reply() {
        for request in [
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "subscribe",
                "params": {
                    "kind": "bolt11_mint_quote",
                    "filters": ["quote-id"],
                    "subId": "sub-1",
                },
            }),
            serde_json::json!({"jsonrpc": "2.0", "method": "resubscribe", "params": {}}),
            serde_json::json!({"jsonrpc": "2.0", "method": "subscribe", "params": {}}),
        ] {
            assert!(
                is_ignored(&request.to_string()),
                "{request} should get no reply"
            );
        }
    }

    /// A frame that is not a well-formed request object is not a notification.
    #[test]
    fn an_id_less_malformed_envelope_is_still_answered() {
        for request in [
            serde_json::json!({"method": "subscribe", "params": {}}),
            serde_json::json!({"jsonrpc": "2.0", "params": {}}),
            serde_json::json!({"jsonrpc": "1.0", "method": "subscribe", "params": {}}),
        ] {
            let response = rejection_of(&request.to_string());
            assert_eq!(
                response["error"]["code"],
                serde_json::json!(-32600),
                "{request} should be an invalid request"
            );
        }
    }

    /// An id this server cannot echo makes the frame an invalid request, not a
    /// params failure.
    #[test]
    fn an_unusable_id_is_an_invalid_request() {
        for id in [
            serde_json::json!("abc"),
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::Value::Null,
        ] {
            let request = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "subscribe",
                "params": {},
                "id": id,
            });
            let response = rejection_of(&request.to_string());
            assert_eq!(
                response["error"]["code"],
                serde_json::json!(-32600),
                "{request} should be an invalid request"
            );
            assert_eq!(response["id"], serde_json::Value::Null);
            assert!(response.get("id").is_some(), "id member must be present");
        }
    }

    /// A frame that deserializes cleanly never reaches `classify_request`, so an
    /// unsupported version has to be caught on the happy path as well.
    #[test]
    fn an_unsupported_version_with_valid_params_is_rejected() {
        for request in [
            serde_json::json!({
                "jsonrpc": "1.0",
                "method": "unsubscribe",
                "params": { "subId": "sub-1" },
                "id": 5,
            }),
            serde_json::json!({
                "jsonrpc": "1.0",
                "method": "subscribe",
                "params": {
                    "kind": "bolt11_mint_quote",
                    "filters": ["quote-id"],
                    "subId": "sub-1",
                },
                "id": 6,
            }),
        ] {
            let response = rejection_of(&request.to_string());
            assert_eq!(
                response["error"]["code"],
                serde_json::json!(-32600),
                "{request} should be an invalid request"
            );
            assert_eq!(response["id"], serde_json::Value::Null);
            assert!(response.get("id").is_some(), "id member must be present");
        }
    }

    /// The envelope and method checks must not reject good traffic.
    #[test]
    fn a_valid_subscribe_still_parses() {
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "subscribe",
            "params": {
                "kind": "bolt11_mint_quote",
                "filters": ["quote-id"],
                "subId": "sub-1",
            },
            "id": 6,
        });
        let parsed = deserialize_request(&request.to_string()).expect("a valid subscribe");
        assert_eq!(parsed.id, 6);
        assert!(matches!(parsed.method, WsMethodRequest::Subscribe(_)));
    }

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
            let response = rejection_of(&request.to_string());
            assert_eq!(response["error"]["code"], serde_json::json!(-32602));
            assert_eq!(
                response["error"]["message"],
                serde_json::json!("Invalid params")
            );
            assert_eq!(response["jsonrpc"], serde_json::json!("2.0"));
            assert_eq!(response["id"], request["id"]);
        }
    }

    async fn test_mint_backing() -> (Arc<MintSqliteDatabase>, Arc<DbSignatory>) {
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

        (localstore, signatory)
    }

    async fn create_test_mint_with_limits(max_inputs: usize, max_outputs: usize) -> Arc<Mint> {
        let (localstore, signatory) = test_mint_backing().await;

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

    /// An auth database that protects the websocket route with clear auth.
    async fn protected_ws_auth_db() -> Arc<MintSqliteAuthDatabase> {
        let auth_localstore = Arc::new(
            MintSqliteAuthDatabase::new(cdk_sqlite::SqliteConfig::memory())
                .await
                .expect("in-memory auth db"),
        );

        let mut tx = auth_localstore
            .begin_transaction()
            .await
            .expect("an auth transaction");
        tx.add_protected_endpoints(HashMap::from([(
            ProtectedEndpoint::new(Method::Get, RoutePath::Ws),
            AuthRequired::Clear,
        )]))
        .await
        .expect("protect the websocket route");
        tx.commit().await.expect("commit the protected endpoint");

        auth_localstore
    }

    /// A mint whose websocket route needs clear auth, so a request without the
    /// header fails the auth check with no token and no identity provider.
    async fn create_test_mint_with_protected_ws() -> Arc<Mint> {
        let (localstore, signatory) = test_mint_backing().await;
        let auth_localstore = protected_ws_auth_db().await;

        Arc::new(
            Mint::new_with_auth(
                MintInfo::default(),
                signatory,
                localstore,
                auth_localstore,
                HashMap::new(),
                1000,
                1000,
            )
            .await
            .expect("mint with auth"),
        )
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
        make_context_with_limits(mint, WsLimits::default()).0
    }

    /// The receiving end of a connection's notification queue.
    type Queue = mpsc::Receiver<(Arc<SubId>, NotificationPayload<QuoteId>)>;

    /// A context together with the receiving end of its notification queue.
    fn make_context_with_limits(mint: Arc<Mint>, limits: WsLimits) -> (WsContext, Queue) {
        let state = MintState {
            mint,
            cache: Arc::new(HttpCache::default()),
            ws_limiter: Arc::new(WsConnectionLimiter::new(limits)),
        };
        let (publisher, receiver) = mpsc::channel(QUEUE_SIZE);
        let (flush, _) = watch::channel(false);
        let context = WsContext {
            state,
            subscriptions: HashMap::new(),
            publisher,
            flush,
        };
        (context, receiver)
    }

    /// More notifications than a connection queues.
    const PENDING: usize = QUEUE_SIZE * 2 + 50;

    /// A context whose filter ceiling leaves room for [`PENDING`] proofs in
    /// one subscription, so a queue test is not cut short by the ceiling.
    fn make_context_for_pending(mint: Arc<Mint>) -> (WsContext, Queue) {
        make_context_with_limits(
            mint,
            WsLimits {
                max_filters_per_subscription: PENDING,
                ..WsLimits::default()
            },
        )
    }

    /// Subscribe to the state of `PENDING` proofs and publish each as spent
    /// without letting the forwarder run in between.
    async fn publish_more_than_the_queue_holds(mint: &Arc<Mint>, context: &mut WsContext) -> usize {
        let ys: Vec<_> = (0..PENDING)
            .map(|_| SecretKey::generate().public_key())
            .collect();
        let params = Params {
            kind: cdk::nuts::nut17::Kind::ProofState,
            filters: ys.iter().map(|y| y.to_string()).collect(),
            id: Arc::new(SubId::from("sub")),
        };
        subscribe::handle(context, params).await.expect("subscribe");

        for y in ys {
            mint.pubsub_manager().proof_state((y, State::Spent));
        }
        PENDING
    }

    fn is_spent(payload: &NotificationPayload<QuoteId>) -> bool {
        matches!(
            payload,
            NotificationPayload::ProofState(proof_state) if proof_state.state == State::Spent
        )
    }

    /// The flush of a closing connection waits for room in the queue, so
    /// what the subscriptions hold is delivered even when it is more than the
    /// queue takes at once.
    #[tokio::test]
    async fn flush_delivers_more_notifications_than_the_queue_holds() {
        let mint = create_test_mint().await;
        let (mut context, mut receiver) = make_context_for_pending(Arc::clone(&mint));
        let pending = publish_more_than_the_queue_holds(&mint, &mut context).await;

        let mut spent = 0;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let flush = context.flush();
            tokio::pin!(flush);
            loop {
                tokio::select! {
                    biased;
                    Some((_, payload)) = receiver.recv() => spent += usize::from(is_spent(&payload)),
                    _ = &mut flush => break,
                }
            }
        })
        .await
        .expect("the flush ends");
        while let Ok((_, payload)) = receiver.try_recv() {
            spent += usize::from(is_spent(&payload));
        }

        assert_eq!(spent, pending, "the flush must not drop notifications");
    }

    /// Outside of a flush a forwarder never waits on the connection: what the
    /// queue has no room for is dropped, so a client that does not keep up
    /// cannot keep its subscriptions' queues filled.
    #[tokio::test]
    async fn forwarding_drops_what_the_queue_has_no_room_for() {
        let mint = create_test_mint().await;
        let (mut context, mut receiver) = make_context_for_pending(Arc::clone(&mint));
        publish_more_than_the_queue_holds(&mint, &mut context).await;

        // Nothing takes from the queue here, as with a client that does not
        // read, while the forwarder takes everything its subscription holds.
        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }
        let mut queued = 0;
        while receiver.try_recv().is_ok() {
            queued += 1;
        }
        assert_eq!(queued, QUEUE_SIZE, "the queue holds no more than its size");

        // A forwarder that had waited for room would hand over the rest now.
        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }
        let mut late = 0;
        while let Ok((_, payload)) = receiver.try_recv() {
            late += usize::from(is_spent(&payload));
        }
        assert_eq!(late, 0, "what did not fit must have been dropped");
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
        let cap = 2;
        let mint = create_test_mint().await;
        let pubsub = mint.pubsub_manager();
        let (mut context, _queue) = make_context_with_limits(
            mint,
            WsLimits {
                max_subscriptions_per_connection: cap,
                ..WsLimits::default()
            },
        );

        for i in 0..cap {
            subscribe::handle(&mut context, make_params(&format!("sub-cap-{i}")))
                .await
                .expect("subscribe before cap should succeed");
        }

        tokio::task::yield_now().await;
        assert_eq!(
            pubsub.active_subscribers(),
            cap,
            "should have subscribers up to the per-connection cap"
        );

        let over_cap =
            subscribe::handle(&mut context, make_params(&format!("sub-cap-{cap}"))).await;

        let err = over_cap.expect_err("subscription over the per-connection cap is rejected");
        assert_eq!(WsErrorBody::from(err).code, -32000);
        assert_eq!(
            pubsub.active_subscribers(),
            cap,
            "rejected subscription should not allocate a pub/sub subscriber"
        );
    }

    #[tokio::test]
    async fn test_per_subscription_filter_count_limit() {
        let mint = create_test_mint().await;
        let (mut context, _queue) = make_context_with_limits(
            mint,
            WsLimits {
                max_filters_per_subscription: 1,
                ..WsLimits::default()
            },
        );

        let params = Params {
            kind: cdk::nuts::nut17::Kind::Bolt11MintQuote,
            filters: (0..2).map(|_| QuoteId::new().to_string()).collect(),
            id: Arc::new(SubId::from("sub-over-filters")),
        };

        let err = subscribe::handle(&mut context, params)
            .await
            .expect_err("subscription over the filter cap is rejected");
        assert_eq!(WsErrorBody::from(err).code, -32602);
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

    #[tokio::test]
    async fn test_bad_filters_are_invalid_params_not_internal_error() {
        let mint = create_test_mint().await;
        let mut context = make_context(mint);

        for (name, filter) in [
            ("unparsable", "not-a-quote-id".to_string()),
            ("oversized", "a".repeat(MAX_FILTER_LEN + 1)),
        ] {
            let params = Params {
                kind: cdk::nuts::nut17::Kind::Bolt11MintQuote,
                filters: vec![filter],
                id: Arc::new(SubId::from(name)),
            };

            let err = subscribe::handle(&mut context, params)
                .await
                .expect_err("a client-supplied bad filter should be rejected");
            let body: WsErrorBody = err.into();
            assert_eq!(body.code, -32602, "{name} filter should be invalid params");
        }
    }

    /// Opens a websocket handshake and returns the status line plus the socket,
    /// which has to stay open for the connection to keep holding its slot.
    async fn handshake(addr: std::net::SocketAddr) -> (u16, tokio::net::TcpStream) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut socket = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connect to the mint");
        socket
            .write_all(
                format!(
                    "GET /v1/ws HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .expect("send the handshake");

        let mut response = [0u8; 15];
        socket
            .read_exact(&mut response)
            .await
            .expect("read the status line");
        let status = String::from_utf8_lossy(&response[9..12])
            .parse()
            .expect("status code");

        (status, socket)
    }

    fn ws_state(mint: Arc<Mint>, max_connections: usize) -> MintState {
        MintState {
            mint,
            cache: Arc::new(HttpCache::default()),
            ws_limiter: Arc::new(WsConnectionLimiter::new(WsLimits {
                max_connections,
                ..WsLimits::default()
            })),
        }
    }

    /// Serves the route on an ephemeral port, so a test drives the handler
    /// through a real handshake and reads the status a client would read.
    async fn serve_ws(state: MintState) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        use axum::routing::get;

        let router = axum::Router::new()
            .route("/v1/ws", get(crate::router_handlers::ws_handler))
            .with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind an ephemeral port");
        let addr = listener.local_addr().expect("listen address");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve the router");
        });

        (addr, server)
    }

    /// The refusal has to be an HTTP error, so a client reads why it was turned
    /// away instead of a socket closed right after a successful handshake.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_past_the_budget_is_refused_before_the_upgrade() {
        let state = ws_state(create_test_mint().await, 1);
        let (addr, server) = serve_ws(state).await;

        let (accepted, _held) = handshake(addr).await;
        assert_eq!(accepted, 101);

        let (refused, _) = handshake(addr).await;
        assert_eq!(refused, 503);

        server.abort();
    }

    /// A bus that drops every event, with a connection state the test controls.
    struct SilentBus;

    impl cdk_common::pub_sub::Bus<cdk::mint::MintPubSubSpec> for SilentBus {}

    /// A mint with a [`SilentBus`], whose websocket route needs clear auth if
    /// `protected`, and the sender of its bus connection state.
    async fn create_test_mint_with_bus(
        connected: bool,
        protected: bool,
    ) -> (Arc<Mint>, Arc<MintSqliteDatabase>, watch::Sender<bool>) {
        let localstore = Arc::new(memory::empty().await.expect("in-memory db"));
        let (bus_state, status) = watch::channel(connected);
        let mut builder = cdk::mint::MintBuilder::new(localstore.clone()).with_notification_bus(
            cdk::mint::NotificationBus::new(move |_context| (Arc::new(SilentBus), status)),
        );
        if protected {
            builder = builder.with_auth(
                protected_ws_auth_db().await,
                "http://127.0.0.1:1".to_string(),
                "client".to_string(),
                vec![ProtectedEndpoint::new(Method::Get, RoutePath::Ws)],
            );
        }
        let mint = builder
            .build_with_seed(localstore.clone(), &[0u8; 64])
            .await
            .expect("mint");
        (mint, localstore, bus_state)
    }

    /// Opens a websocket and reads past the handshake, up to the first frame.
    async fn open_ws(addr: std::net::SocketAddr) -> tokio::net::TcpStream {
        use tokio::io::AsyncReadExt;

        let (accepted, mut socket) = handshake(addr).await;
        assert_eq!(accepted, 101);
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            headers.push(socket.read_u8().await.expect("read the handshake"));
        }
        socket
    }

    /// Sends one text frame. Clients have to mask, and a zero mask is one.
    async fn send_text(socket: &mut tokio::net::TcpStream, text: &str) {
        use tokio::io::AsyncWriteExt;

        let len = u16::try_from(text.len()).expect("a short message");
        let mut frame = vec![0x81, 0x80 | 126];
        frame.extend_from_slice(&len.to_be_bytes());
        frame.extend_from_slice(&[0; 4]);
        frame.extend_from_slice(text.as_bytes());
        socket.write_all(&frame).await.expect("send a frame");
    }

    /// Reads one frame and returns its first byte and its payload.
    async fn read_frame(socket: &mut tokio::net::TcpStream) -> (u8, Vec<u8>) {
        use tokio::io::AsyncReadExt;

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let kind = socket.read_u8().await.expect("frame type");
            let len = match socket.read_u8().await.expect("frame length") {
                126 => usize::from(socket.read_u16().await.expect("extended length")),
                len => usize::from(len),
            };
            let mut payload = vec![0; len];
            socket.read_exact(&mut payload).await.expect("payload");
            (kind, payload)
        })
        .await
        .expect("a frame arrives")
    }

    /// Reads the next text frame as JSON.
    async fn read_json(socket: &mut tokio::net::TcpStream) -> serde_json::Value {
        let (kind, payload) = read_frame(socket).await;
        assert_eq!(kind, 0x81, "expected a text frame, got {payload:?}");
        serde_json::from_slice(&payload).expect("json")
    }

    /// Subscribes to the state of one proof and reads the two answers: the
    /// response and the current state.
    async fn subscribe_to_proof(socket: &mut tokio::net::TcpStream, y: cdk::nuts::PublicKey) {
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "subscribe",
            "params": { "kind": "proof_state", "filters": [y.to_string()], "subId": "proof" },
            "id": 1,
        });
        send_text(socket, &request.to_string()).await;
        assert_eq!(read_json(socket).await["result"]["status"], "OK");
        let current = read_json(socket).await;
        assert_eq!(current["params"]["payload"]["state"], "UNSPENT");
    }

    /// A mint whose bus is down cannot serve a subscription, and says so
    /// before the auth check for the same reason as a mint at capacity does.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_mint_without_its_bus_answers_before_the_auth_check() {
        let (mint, _localstore, bus_state) = create_test_mint_with_bus(false, true).await;
        let (addr, server) = serve_ws(ws_state(mint, 1)).await;

        let (refused, _) = handshake(addr).await;
        assert_eq!(refused, 503, "the auth check ran during the outage");

        // The refused request gave its slot back, and a client is served
        // again as soon as the bus is: this one gets as far as the auth check.
        bus_state.send_replace(true);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while handshake(addr).await.0 != 400 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the auth check runs once the bus is back");

        server.abort();
    }

    /// A connection cannot be served without the bus, so the client is told to
    /// come back instead of waiting for events that do not arrive.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_bus_outage_closes_open_connections_for_restart() {
        let (mint, _localstore, bus_state) = create_test_mint_with_bus(true, false).await;
        let (addr, server) = serve_ws(ws_state(mint, 1)).await;
        let mut socket = open_ws(addr).await;
        subscribe_to_proof(&mut socket, SecretKey::generate().public_key()).await;

        bus_state.send_replace(false);

        let (kind, payload) = read_frame(&mut socket).await;
        assert_eq!(kind, 0x88, "expected a close frame");
        assert_eq!(
            payload.get(..2),
            Some(&axum::extract::ws::close_code::RESTART.to_be_bytes()[..]),
        );

        server.abort();
    }

    /// A peer that lost an event costs the clients of this mint neither their
    /// connection nor the auth token they opened it with: the mint sends them
    /// the current state of what they subscribed to.
    #[tokio::test(flavor = "multi_thread")]
    async fn events_lost_by_a_peer_are_read_from_the_database() {
        use cdk_common::database::MintDatabase;

        let (mint, localstore, bus_state) = create_test_mint_with_bus(true, false).await;
        let proof = cdk::nuts::Proof::new(
            1.into(),
            "009a1f293253e41e".parse().expect("keyset id"),
            cdk::secret::Secret::generate(),
            SecretKey::generate().public_key(),
        );
        let (addr, server) = serve_ws(ws_state(mint, 1)).await;
        let mut socket = open_ws(addr).await;
        subscribe_to_proof(&mut socket, proof.y().expect("y")).await;

        // A peer changes the state, and its event does not get here.
        let mut tx = MintDatabase::begin_transaction(&*localstore)
            .await
            .expect("transaction");
        let mut proofs = tx
            .add_proofs(
                vec![proof],
                None,
                &cdk_common::mint::Operation::new_swap(0.into(), 0.into(), 0.into()),
            )
            .await
            .expect("add the proof");
        tx.update_proofs_state(&mut proofs, State::Pending)
            .await
            .expect("update the proof");
        tx.commit().await.expect("commit");

        // The bus stays connected, and reports that events were lost.
        for _ in 0..2 {
            bus_state.send_replace(true);
            let current = read_json(&mut socket).await;
            assert_eq!(current["params"]["subId"], "proof");
            assert_eq!(current["params"]["payload"]["state"], "PENDING");
        }

        server.abort();
    }

    /// The mint burns a blind-auth token inside the auth check, and the client
    /// cannot get that token back. A mint at capacity answers before the burn,
    /// so a client that retries against a full mint keeps its tokens.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_full_mint_answers_before_the_auth_check() {
        let state = ws_state(create_test_mint_with_protected_ws().await, 1);
        let _held = state.claim_ws_connection().expect("the only slot");
        let (addr, server) = serve_ws(state.clone()).await;

        let (refused, _) = handshake(addr).await;
        assert_eq!(
            refused, 503,
            "an unauthenticated request past the budget read the auth error, so the check ran"
        );

        server.abort();
    }

    /// The permit comes back on the error path, which is what lets the claim
    /// sit before the auth check at all.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_authentication_gives_the_slot_back() {
        let state = ws_state(create_test_mint_with_protected_ws().await, 1);
        let (addr, server) = serve_ws(state.clone()).await;

        let (refused, _) = handshake(addr).await;
        assert_eq!(refused, 400, "a request with no auth header is refused");

        assert!(
            state.claim_ws_connection().is_some(),
            "the refused request kept its slot"
        );

        server.abort();
    }

    #[tokio::test]
    async fn a_router_is_not_built_from_limits_that_cannot_be_served() {
        let mint = create_test_mint().await;

        let err = crate::create_mint_router_with_custom_cache(
            mint,
            HttpCache::default(),
            vec![],
            false,
            WsLimits {
                max_connections: 0,
                ..WsLimits::default()
            },
        )
        .await
        .expect_err("unservable limits must not build a router");

        assert_eq!(
            err.downcast_ref::<WsLimitsError>(),
            Some(&WsLimitsError::Zero {
                field: WsLimitsField::MaxConnections,
            })
        );
    }
}
