//! The NUT-17 WebSocket loop.
//!
//! One connection carries every topic this process is subscribed to. The set of
//! topics is read from the bus's [`DemandHandle`] rather than pushed in, so a
//! reconnect re-subscribes to what is wanted now instead of replaying changes
//! it never saw.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::{pending, Future};
use std::pin::Pin;
use std::time::Duration;

use cdk_common::nut17::ws::{
    RawNotificationInner, RawWsMessageOrResponse, WsMethodRequest, WsRequest, WsUnsubscribeRequest,
    JSON_RPC_VERSION, WS_SERVER_BUSY_CODE,
};
use cdk_common::nut17::{deserialize_payload_for_kind, Kind, NotificationId};
use cdk_common::pub_sub::{DemandHandle, Error as PubsubError, LocalDelivery, ShutdownSignal};
use cdk_common::subscription::WalletParams;
use cdk_common::task::{sleep, Instant};
use cdk_common::ws_client::{WsError, WsReceiver, WsSender};
use cdk_common::{AuthToken, Method, RoutePath};
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use uuid::Uuid;

use super::bus::MintBus;
use super::{poll, MintSubTopics, NotificationPayload};
use crate::event::MintEvent;
use crate::mint_url::MintUrl;
use crate::wallet::mint_connector::http_client::authorize_request;
use crate::wallet::util::escape_log_value;

/// Topic this client is subscribed to, and what it is subscribed under.
type Subscribed = HashMap<NotificationId<String>, Upstream>;

/// How long a close frame can take before the socket is dropped instead.
///
/// A mint that stops reading leaves the frame unflushed forever, and the task
/// that holds the socket is detached, so an unbounded close keeps the
/// connector alive for as long as the process runs.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// One live NUT-17 subscription on this connection.
struct Upstream {
    sub_id: String,
    /// The demand epoch it answers, so a topic re-demanded by a new subscriber
    /// is subscribed again instead of being left on a subscription that only
    /// the retired subscriber was ever served by.
    epoch: u64,
}

/// Why one stream attempt ended, and on which side of the connect.
///
/// A socket that was open for a while and then dropped says nothing about how
/// reachable the mint is, so the two failures cannot share a retry backoff.
pub(super) enum Outcome {
    /// Nothing is subscribed any more, or the bus is shutting down.
    Done,
    /// The mint was never reached.
    ConnectFailed(PubsubError),
    /// The socket was open, and then it failed.
    Dropped {
        /// Why the open socket failed.
        err: PubsubError,
        /// How long the socket was open, which separates one that worked from
        /// one a mint or a proxy accepted and closed at once. The caller owns
        /// the threshold, because it owns the retry policy.
        lasted: Duration,
    },
}

/// Hold a WebSocket open, delivering notifications until nothing is
/// subscribed, it fails, or shutdown.
pub(super) async fn run(
    bus: &MintBus,
    demand: &mut DemandHandle<MintSubTopics>,
    delivery: &LocalDelivery<MintSubTopics>,
    shutdown: ShutdownSignal,
) -> Outcome {
    let url = match websocket_url(bus) {
        Ok(url) => url,
        Err(err) => return Outcome::ConnectFailed(err),
    };

    let shutdown = shutdown.wait();
    tokio::pin!(shutdown);

    tracing::debug!("Connecting to {}", url);
    let connected = tokio::select! {
        biased;
        _ = &mut shutdown => return Outcome::Done,
        connected = async {
            let headers = auth_headers(bus, &url).await?;
            let header_refs: Vec<(&str, &str)> =
                headers.iter().map(|(k, v)| (*k, v.as_str())).collect();

            bus.connector
                .connect_websocket(url.as_str(), &header_refs)
                .await
                .map_err(|err| {
                    tracing::error!("Error connecting: {err:?}");
                    map_ws_error(err)
                })
        } => connected,
    };

    let (sender, receiver) = match connected {
        Ok(pair) => pair,
        Err(err) => return Outcome::ConnectFailed(err),
    };

    tracing::debug!("Connected to {}", url);

    let connected_at = Instant::now();

    match serve(bus, sender, receiver, demand, delivery, shutdown).await {
        Ok(()) => Outcome::Done,
        Err(err) => Outcome::Dropped {
            err,
            lasted: connected_at.elapsed(),
        },
    }
}

/// Carry one open socket until nothing is subscribed, it fails, or shutdown.
async fn serve(
    bus: &MintBus,
    mut sender: WsSender,
    mut receiver: WsReceiver,
    demand: &mut DemandHandle<MintSubTopics>,
    delivery: &LocalDelivery<MintSubTopics>,
    mut shutdown: Pin<&mut impl Future<Output = ()>>,
) -> Result<(), PubsubError> {
    let mut subscribed: Subscribed = HashMap::new();
    let mut sub_id_to_kind = HashMap::new();
    let mut pending_requests = HashMap::new();
    let mut req_id = 0;
    let mut retries = RetrySchedule::default();
    let mut polls = FuturesUnordered::new();

    let mut wanted = demand.topics();

    loop {
        let stopped = tokio::select! {
            biased;
            _ = &mut shutdown => true,
            reconciled = reconcile(
                &mut sender,
                &wanted,
                &mut subscribed,
                &mut sub_id_to_kind,
                &mut pending_requests,
                &mut req_id,
                &mut retries,
            ) => {
                reconciled?;
                false
            }
        };

        if stopped || wanted.is_empty() {
            close(&mut sender).await;
            return Ok(());
        }

        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    close(&mut sender).await;
                    return Ok(());
                }
                changed = demand.changed() => {
                    let Some(next) = changed else {
                        close(&mut sender).await;
                        return Ok(());
                    };
                    wanted = next;
                    break;
                }
                () = wait_until(retries.due_at) => {
                    let due = retries.take_due();

                    if due.is_empty() {
                        continue;
                    }

                    if polls.len() < MAX_IN_FLIGHT_REFUSED_POLLS {
                        polls.push(poll_refused(bus, due, delivery));
                        continue;
                    }

                    tracing::debug!(
                        "Asking for the refused subscriptions again without polling them, {} polls are still in flight",
                        polls.len()
                    );
                    break;
                }
                Some(()) = polls.next() => break,
                msg = receiver.recv() => {
                    let msg = match msg {
                        Some(Ok(msg)) => msg,
                        Some(Err(err)) => {
                            close(&mut sender).await;
                            return Err(map_ws_error(err));
                        }
                        None => {
                            return Err(PubsubError::InternalStr(
                                "WebSocket stream closed unexpectedly".to_string(),
                            ));
                        }
                    };
                    match handle_server_message(&msg, &sub_id_to_kind, &mut pending_requests) {
                        ServerMessageAction::Fail(err) => return Err(err),
                        ServerMessageAction::Ignore => {}
                        ServerMessageAction::Accepted => retries.accept(),
                        ServerMessageAction::Deliver(payload) => {
                            delivery.deliver(MintEvent::new(*payload));
                        }
                        ServerMessageAction::Retry { sub_id, topic } => {
                            sub_id_to_kind.remove(&sub_id);
                            subscribed.remove(&topic);
                            retries.refuse(topic);
                        }
                    }
                }
            }
        }
    }
}

/// Send the close frame, and give up on it after [`CLOSE_TIMEOUT`].
async fn close(sender: &mut WsSender) {
    tokio::select! {
        biased;
        closed = sender.close() => {
            if let Err(err) = closed {
                tracing::error!("Closing error {err:?}");
            }
        }
        _ = sleep(CLOSE_TIMEOUT) => {
            tracing::warn!("The close frame did not go out in time; dropping the socket");
        }
    }
}

/// Bring the mint's view of this connection in line with what is wanted now.
///
/// Diffing against what is already subscribed is what keeps many local
/// subscribers to one topic on a single upstream subscription. The epoch is
/// part of that diff: a topic demanded under a new epoch is dropped and
/// subscribed again, so the subscriber that re-demanded it gets the mint's
/// state at subscribe time.
///
/// A topic the mint had no room for is left out until its delay elapses, or
/// this pass would ask for it again at once.
async fn reconcile(
    sender: &mut WsSender,
    wanted: &BTreeMap<NotificationId<String>, u64>,
    subscribed: &mut Subscribed,
    sub_id_to_kind: &mut HashMap<String, Kind>,
    pending_requests: &mut HashMap<usize, PendingRequest>,
    req_id: &mut usize,
    retries: &mut RetrySchedule,
) -> Result<(), PubsubError> {
    retries.retain(wanted);

    let dropped = subscribed
        .iter()
        .filter(|(topic, upstream)| {
            wanted
                .get(*topic)
                .is_none_or(|epoch| *epoch != upstream.epoch)
        })
        .map(|(topic, _)| topic.clone())
        .collect::<Vec<_>>();

    for topic in dropped {
        let Some(upstream) = subscribed.remove(&topic) else {
            continue;
        };
        let sub_id = upstream.sub_id;
        sub_id_to_kind.remove(&sub_id);

        let Some((request_id, frame)) = unsubscribe_frame(req_id, sub_id.clone()) else {
            continue;
        };
        sender.send(frame).await.map_err(map_ws_error)?;
        pending_requests.insert(request_id, PendingRequest::Unsubscribe { sub_id });
    }

    let added = wanted
        .iter()
        .filter(|(topic, _)| !subscribed.contains_key(*topic) && !retries.holds(topic))
        .map(|(topic, epoch)| (topic.clone(), *epoch))
        .collect::<Vec<_>>();

    for (topic, epoch) in added {
        let sub_id = new_subscription_id();
        let kind = subscription_kind(&topic);
        let Some((request_id, frame)) = subscribe_frame(req_id, sub_id.clone(), topic.clone())
        else {
            continue;
        };

        subscribed.insert(
            topic.clone(),
            Upstream {
                sub_id: sub_id.clone(),
                epoch,
            },
        );
        sub_id_to_kind.insert(sub_id.clone(), kind);
        sender.send(frame).await.map_err(map_ws_error)?;
        pending_requests.insert(request_id, PendingRequest::Subscribe { sub_id, topic });
    }

    Ok(())
}

/// First delay before a refused subscription is asked for again, matching the
/// bus's reconnect window so a wallet does not learn two rhythms.
const SUBSCRIBE_RETRY_BACKOFF: Duration = Duration::from_millis(2_000);

/// Longest delay between attempts at a refused subscription.
const SUBSCRIBE_RETRY_MAX_BACKOFF: Duration = Duration::from_millis(30_000);

/// How many refused rounds may be polled at the same time.
///
/// A round is normally polled alone, because the next one is armed by a refusal
/// that can only answer a frame this one sends. A subscribe can be refused
/// while a poll is in flight though, so the set needs a ceiling for a mint that
/// refuses everything and answers slowly.
const MAX_IN_FLIGHT_REFUSED_POLLS: usize = 4;

/// Topics the mint had no room for, and when to ask for them again.
///
/// The delay grows per round rather than per topic: a refusal is the mint's
/// statement about this connection, so one schedule for the connection is the
/// right granularity and costs one timer however many are waiting.
#[derive(Default)]
struct RetrySchedule {
    held: BTreeSet<NotificationId<String>>,
    backoff: Option<Duration>,
    /// Read out of the schedule before the loop awaits it, so a wait another
    /// branch cancels leaves the deadline where it was and traffic on a busy
    /// connection cannot push the retry out.
    due_at: Option<Instant>,
}

impl RetrySchedule {
    /// Holds a refused topic back from [`reconcile`], which would otherwise ask
    /// the mint for it again on the next pass.
    fn refuse(&mut self, topic: NotificationId<String>) {
        self.held.insert(topic);

        if self.due_at.is_none() {
            self.due_at = Some(Instant::now() + self.backoff.unwrap_or(SUBSCRIBE_RETRY_BACKOFF));
        }
    }

    /// Takes the delay back to [`SUBSCRIBE_RETRY_BACKOFF`], because a subscribe
    /// the mint accepted says the connection has room again and a later refusal
    /// is a new round of refusals, not a continuation of the last one.
    fn accept(&mut self) {
        self.backoff = None;
    }

    /// Whether this topic is waiting out a refusal.
    fn holds(&self, topic: &NotificationId<String>) -> bool {
        self.held.contains(topic)
    }

    /// Drops the topics no local subscriber wants any more.
    fn retain(&mut self, wanted: &BTreeMap<NotificationId<String>, u64>) {
        self.held.retain(|topic| wanted.contains_key(topic));
    }

    /// Takes everything due and grows the delay for the round after this one.
    ///
    /// A topic dropped while it waited leaves the deadline armed, so an empty
    /// round happens and must not spend a doubling that the next refusal would
    /// then wait out.
    fn take_due(&mut self) -> Vec<NotificationId<String>> {
        self.due_at = None;

        let due: Vec<NotificationId<String>> = std::mem::take(&mut self.held).into_iter().collect();

        if due.is_empty() {
            return due;
        }

        self.backoff = Some(
            self.backoff
                .unwrap_or(SUBSCRIBE_RETRY_BACKOFF)
                .saturating_mul(2)
                .min(SUBSCRIBE_RETRY_MAX_BACKOFF),
        );

        due
    }
}

/// Resolves once the refused topics are due, and never while there are none.
///
/// Takes the deadline by value so the loop can borrow the schedule in the arm
/// this resolves into.
async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep(deadline.saturating_duration_since(Instant::now())).await,
        None => pending().await,
    }
}

/// Fetches the state of the topics the mint had no room for, so one waiting for
/// a slot still sees changes while it waits.
///
/// A failure is tolerable because the next refusal schedules the topic again,
/// so it is logged rather than ending a stream that is serving every other
/// subscription.
async fn poll_refused(
    bus: &MintBus,
    topics: Vec<NotificationId<String>>,
    delivery: &LocalDelivery<MintSubTopics>,
) {
    if let Err(err) = poll::run(bus, &topics, delivery).await {
        tracing::warn!("Could not poll the subscriptions the mint refused: {err}");
    }
}

/// A subscription id no other subscription on this connection shares.
fn new_subscription_id() -> String {
    Uuid::now_v7().to_string()
}

/// The subscription kind that produced a topic.
///
/// NUT-17 payloads are not self-describing, so the kind has to be kept
/// alongside the subscription id to decode what arrives on it.
fn subscription_kind(params: &NotificationId<String>) -> Kind {
    match params {
        NotificationId::ProofState(_) => Kind::ProofState,
        NotificationId::MeltQuoteBolt11(_) => Kind::Bolt11MeltQuote,
        NotificationId::MeltQuoteBolt12(_) => Kind::Bolt12MeltQuote,
        NotificationId::MintQuoteBolt11(_) => Kind::Bolt11MintQuote,
        NotificationId::MintQuoteBolt12(_) => Kind::Bolt12MintQuote,
        NotificationId::MintQuoteOnchain(_) => Kind::OnchainMintQuote,
        NotificationId::MeltQuoteOnchain(_) => Kind::OnchainMeltQuote,
        NotificationId::MintQuoteCustom(method, _) => {
            Kind::Custom(format!("{}_mint_quote", method))
        }
        NotificationId::MeltQuoteCustom(method, _) => {
            Kind::Custom(format!("{}_melt_quote", method))
        }
    }
}

/// A subscribe frame, with the request id to match its answer against.
fn subscribe_frame(
    req_id: &mut usize,
    id: String,
    params: NotificationId<String>,
) -> Option<(usize, String)> {
    let kind = subscription_kind(&params);
    let filter = match params {
        NotificationId::ProofState(x) => x.to_string(),
        NotificationId::MeltQuoteBolt11(q)
        | NotificationId::MeltQuoteBolt12(q)
        | NotificationId::MintQuoteBolt11(q)
        | NotificationId::MintQuoteBolt12(q)
        | NotificationId::MintQuoteOnchain(q)
        | NotificationId::MeltQuoteOnchain(q)
        | NotificationId::MintQuoteCustom(_, q)
        | NotificationId::MeltQuoteCustom(_, q) => q,
    };

    let request: WsRequest<_> = (
        WsMethodRequest::Subscribe(WalletParams {
            kind,
            filters: vec![filter],
            id: id.into(),
        }),
        next_request_id(req_id),
    )
        .into();

    serde_json::to_string(&request)
        .inspect_err(|err| {
            tracing::error!("Could not serialize subscribe message: {:?}", err);
        })
        .map(|json| (request.id, json))
        .ok()
}

/// An unsubscribe frame, with the request id to match its answer against.
fn unsubscribe_frame(req_id: &mut usize, sub_id: String) -> Option<(usize, String)> {
    let request: WsRequest<_> = (
        WsMethodRequest::Unsubscribe(WsUnsubscribeRequest { sub_id }),
        next_request_id(req_id),
    )
        .into();

    serde_json::to_string(&request)
        .inspect_err(|err| {
            tracing::error!("Could not serialize unsubscribe message: {:?}", err);
        })
        .map(|json| (request.id, json))
        .ok()
}

/// Take the next JSON-RPC request id, which only has to be unique within this
/// connection.
fn next_request_id(req_id: &mut usize) -> usize {
    let id = *req_id;
    *req_id += 1;
    id
}

/// The mint's `/v1/ws` endpoint, on the scheme matching its HTTP one.
fn websocket_url(bus: &MintBus) -> Result<url::Url, PubsubError> {
    let mut url = bus
        .mint_url
        .join_paths(&["v1", "ws"])
        .map_err(|err| PubsubError::InternalStr(format!("could not build the ws url: {err}")))?;

    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    url.set_scheme(scheme)
        .map_err(|()| PubsubError::InternalStr(format!("could not set the {scheme} scheme")))?;

    Ok(url)
}

/// The auth header for the websocket handshake to `url`
///
/// A v3 BAT signs the handshake as the mint records it (NUT-22): `GET`, the
/// path relative to the mint URL, and an empty body.
fn ws_auth_header(
    mint_url: &MintUrl,
    url: &url::Url,
    auth_token: AuthToken,
) -> Result<(&'static str, String), crate::Error> {
    let auth_token = authorize_request(mint_url, Some(auth_token), "GET", url, &[])?
        .ok_or_else(|| crate::Error::Custom("Authorization dropped the auth token".to_string()))?;
    let header_key = match &auth_token {
        AuthToken::ClearAuth(_) => "Clear-auth",
        AuthToken::BlindAuth(_) => "Blind-auth",
    };
    Ok((header_key, auth_token.to_string()))
}

/// Build WebSocket upgrade authentication headers when `/v1/ws` is protected.
///
/// When `supports_custom_headers` is `false` (browser WASM WebSockets cannot
/// attach custom HTTP headers to the upgrade request), refuses the upgrade
/// BEFORE consuming a blind-auth token so the subscription client falls back
/// to authenticated HTTP polling without wasting a BAT.
async fn ws_auth_headers_for_target(
    auth_wallet: Option<&crate::wallet::AuthWallet>,
    mint_url: &MintUrl,
    url: &url::Url,
    supports_custom_headers: bool,
) -> Result<Vec<(&'static str, String)>, PubsubError> {
    let mut headers: Vec<(&'static str, String)> = Vec::new();
    let Some(auth_wallet) = auth_wallet else {
        return Ok(headers);
    };

    let endpoint = cdk_common::ProtectedEndpoint::new(Method::Get, RoutePath::Ws);
    if !supports_custom_headers && auth_wallet.is_protected(&endpoint).await.is_some() {
        tracing::info!(
            "Skipping protected WebSocket upgrade on transport without custom header support; falling back to HTTP polling"
        );
        return Err(PubsubError::InternalStr(
            "WebSocket authentication headers are not supported on this transport".to_string(),
        ));
    }

    let token = match auth_wallet.get_auth_for_request(&endpoint).await {
        Ok(token) => token,
        Err(err) => {
            tracing::warn!("Failed to get auth token: {:?}", err);
            None
        }
    };

    if let Some(auth_token) = token {
        let header = ws_auth_header(mint_url, url, auth_token).map_err(|err| {
            tracing::error!("Could not authorize websocket request: {err}");
            PubsubError::InternalStr(err.to_string())
        })?;
        headers.push(header);
    }

    Ok(headers)
}

/// NUT-22 auth headers for the upgrade request, when the wallet has a token.
///
/// A missing token is not fatal: an unauthenticated mint needs none, and one
/// that does will reject the upgrade and say so.
async fn auth_headers(
    bus: &MintBus,
    url: &url::Url,
) -> Result<Vec<(&'static str, String)>, PubsubError> {
    let auth_wallet = bus.connector.get_auth_wallet().await;
    ws_auth_headers_for_target(
        auth_wallet.as_ref(),
        &bus.mint_url,
        url,
        !cfg!(target_arch = "wasm32"),
    )
    .await
}

#[derive(Debug)]
pub(super) enum ServerMessageAction {
    Deliver(Box<NotificationPayload>),
    Ignore,
    /// The mint had room for this subscribe, so the next refusal waits the
    /// first delay again instead of the one the refused rounds grew to.
    Accepted,
    /// Poll this topic over HTTP and ask for it again, the mint has no room for
    /// it.
    Retry {
        sub_id: String,
        topic: NotificationId<String>,
    },
    Fail(PubsubError),
}

/// Decide what a frame from the server means for the websocket loop.
///
/// An error carrying a `null` or unknown id says nothing about the running
/// subscriptions, and ending the stream over one would interrupt every
/// subscription sharing the connection until the bus's backoff elapses.
///
/// A mint with no room for one subscription also keeps the stream, because
/// every other subscription on the connection shares it and the refused one
/// will fit later. Any other refusal ends the stream, so the consumer falls
/// back to polling instead of asking a mint that will say no again. A refusal
/// that answers a subscribe no subscriber wants any more is worth neither,
/// since the topic has no reader to serve or to fall back for.
pub(super) fn handle_server_message(
    raw: &str,
    sub_id_to_kind: &HashMap<String, Kind>,
    pending_requests: &mut HashMap<usize, PendingRequest>,
) -> ServerMessageAction {
    let msg = match serde_json::from_str::<RawWsMessageOrResponse<String>>(raw) {
        Ok(msg) => msg,
        Err(err) => {
            tracing::debug!("Dropping an unparsable websocket frame: {}", err);
            return ServerMessageAction::Ignore;
        }
    };

    if msg.jsonrpc() != JSON_RPC_VERSION {
        tracing::warn!(
            "Ending the stream, the mint sent JSON-RPC version {}",
            escape_log_value(msg.jsonrpc())
        );
        return ServerMessageAction::Fail(PubsubError::InternalStr(
            "unsupported JSON-RPC version".to_string(),
        ));
    }

    match msg {
        RawWsMessageOrResponse::Notification(notification) => {
            let RawNotificationInner { sub_id, payload } = notification.params;

            let Some(kind) = sub_id_to_kind.get(&sub_id) else {
                tracing::warn!(
                    "Received websocket notification for unknown subId {}",
                    sub_id
                );
                return ServerMessageAction::Ignore;
            };

            match decode_notification_payload_for_stream(kind, &sub_id, payload) {
                Some(payload) => ServerMessageAction::Deliver(Box::new(payload)),
                None => ServerMessageAction::Ignore,
            }
        }
        RawWsMessageOrResponse::Response(response) => {
            let Some(request) = pending_requests.remove(&response.id) else {
                tracing::warn!(
                    "Received websocket response for unknown request id {}",
                    response.id
                );
                return ServerMessageAction::Ignore;
            };

            if response.result.sub_id != request.sub_id() {
                tracing::warn!(
                    "Received {} response for subId {}, expected {}",
                    request.method(),
                    response.result.sub_id,
                    request.sub_id()
                );
                return ServerMessageAction::Ignore;
            }

            tracing::debug!(
                "Received {} response from server for subId {} with status {}",
                request.method(),
                response.result.sub_id,
                response.result.status
            );

            match request {
                PendingRequest::Subscribe { .. } => ServerMessageAction::Accepted,
                PendingRequest::Unsubscribe { .. } => ServerMessageAction::Ignore,
            }
        }
        RawWsMessageOrResponse::ErrorResponse(error) => {
            match error.id.and_then(|id| pending_requests.remove(&id)) {
                Some(PendingRequest::Subscribe { sub_id, topic }) => {
                    if !sub_id_to_kind.contains_key(&sub_id) {
                        tracing::debug!(
                            "The mint refused subscription {}, which no subscriber wants any more: {}",
                            sub_id,
                            escape_log_value(&error.error.message)
                        );
                        return ServerMessageAction::Ignore;
                    }

                    if error.error.code != WS_SERVER_BUSY_CODE {
                        tracing::warn!(
                            "Ending the stream, the mint refused subscription {} with code {}: {}",
                            sub_id,
                            error.error.code,
                            escape_log_value(&error.error.message)
                        );
                        return ServerMessageAction::Fail(PubsubError::InternalStr(
                            error.error.message,
                        ));
                    }

                    tracing::warn!(
                        "The mint has no room for subscription {}, asking again shortly: {}",
                        sub_id,
                        escape_log_value(&error.error.message)
                    );
                    ServerMessageAction::Retry { sub_id, topic }
                }
                Some(PendingRequest::Unsubscribe { sub_id }) => {
                    tracing::debug!(
                        "The mint refused unsubscribe for subId {}: {}",
                        sub_id,
                        escape_log_value(&error.error.message)
                    );
                    ServerMessageAction::Ignore
                }
                None => {
                    tracing::debug!(
                        "Ignoring a server error that answers no pending request, id {:?}: {}",
                        error.id,
                        error.error.message
                    );
                    ServerMessageAction::Ignore
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PendingRequest {
    /// Carries the topic so a refused subscription can be asked for again
    /// without reading the demand set back.
    Subscribe {
        sub_id: String,
        topic: NotificationId<String>,
    },
    Unsubscribe {
        sub_id: String,
    },
}

impl PendingRequest {
    fn method(&self) -> &'static str {
        match self {
            Self::Subscribe { .. } => "subscribe",
            Self::Unsubscribe { .. } => "unsubscribe",
        }
    }

    fn sub_id(&self) -> &str {
        match self {
            Self::Subscribe { sub_id, .. } | Self::Unsubscribe { sub_id } => sub_id,
        }
    }
}

fn decode_notification_payload_for_stream(
    kind: &Kind,
    sub_id: &str,
    payload: serde_json::Value,
) -> Option<NotificationPayload> {
    match deserialize_payload_for_kind::<String, serde_json::Error>(kind, payload) {
        Ok(payload) => Some(payload),
        Err(err) => {
            tracing::warn!(
                "Dropping unsupported websocket notification for subId {}: {}",
                sub_id,
                err
            );
            None
        }
    }
}

/// Classify a websocket failure, so the bus knows whether to retry it.
pub(super) fn map_ws_error(err: WsError) -> PubsubError {
    match err {
        WsError::Transient(message) => PubsubError::InternalStr(message),
        WsError::NotSupported(_) => PubsubError::NotSupported,
        WsError::Terminal(message) => PubsubError::Terminal(message),
    }
}

#[cfg(test)]
mod tests {
    use cdk_common::nut17::Kind;
    use cdk_common::ws_client::from_websocket_stream;
    use cdk_common::PaymentMethod;
    use serde_json::json;
    use tokio::time::Instant;
    use tokio_tungstenite::tungstenite::protocol::Role;
    use tokio_tungstenite::WebSocketStream;

    use super::*;

    /// A mint that stops reading must not hold the close frame forever.
    ///
    /// The task that owns the socket is detached, so a close that waits on the
    /// socket keeps the connector alive for the life of the process.
    #[tokio::test(start_paused = true)]
    async fn a_socket_the_mint_stops_reading_does_not_hold_the_close() {
        let (wallet_io, _mint_io) = tokio::io::duplex(1);
        let wallet = WebSocketStream::from_raw_socket(wallet_io, Role::Client, None).await;
        let (mut sender, _receiver) = from_websocket_stream(wallet);

        let started = Instant::now();
        close(&mut sender).await;

        assert!(
            started.elapsed() >= CLOSE_TIMEOUT,
            "the close returned after {:?}, so it never waited on the socket",
            started.elapsed()
        );
    }

    /// A v3 BAT on the websocket handshake signs the request the mint
    /// records for it: `GET /v1/ws` relative to the mint URL, empty body
    #[test]
    fn ws_handshake_signs_v3_blind_auth() {
        use std::str::FromStr;

        use cdk_common::nuts::nut01::BlsG1PublicKey;
        use cdk_common::nuts::nut22::AuthorizedRequest;
        use cdk_common::{AuthProof, BlindAuthToken, Id};

        for mint in ["https://mint.example", "https://mint.example/Bitcoin"] {
            let mint_url = MintUrl::from_str(mint).expect("mint url");
            let mut url = mint_url.join_paths(&["v1", "ws"]).expect("ws url");
            url.set_scheme("wss").expect("scheme");

            let (secret, key) = crate::secret::Secret::generate_v3();
            let mut token = BlindAuthToken::new(AuthProof {
                keyset_id: Id::from_bytes(&[[2u8].as_slice(), &[1; 32]].concat()).expect("v3 id"),
                secret,
                c: BlsG1PublicKey::hash_to_curve(b"c").into(),
                dleq: None,
                witness: None,
            });
            token.signing_key = Some(key);

            let (header_key, header_value) =
                ws_auth_header(&mint_url, &url, AuthToken::BlindAuth(Box::new(token)))
                    .expect("authorized");
            assert_eq!(header_key, "Blind-auth");

            let sent = BlindAuthToken::from_str(&header_value).expect("token");
            sent.auth_proof
                .verify_request(&AuthorizedRequest::new("GET", "/v1/ws", b""))
                .expect("witness signs the handshake the mint records");
            assert!(sent
                .auth_proof
                .verify_request(&AuthorizedRequest::new("POST", "/v1/ws", b""))
                .is_err());
        }

        // Clear auth passes through unchanged.
        let mint_url = MintUrl::from_str("https://mint.example").expect("mint url");
        let url = mint_url.join_paths(&["v1", "ws"]).expect("ws url");
        assert_eq!(
            ws_auth_header(&mint_url, &url, AuthToken::ClearAuth("cat".to_string()))
                .expect("clear auth"),
            ("Clear-auth", "cat".to_string())
        );
    }

    #[test]
    fn nut17_subscription_ids_use_uuid_v7() {
        let id = Uuid::parse_str(&new_subscription_id()).expect("valid subscription UUID");

        assert_eq!(id.get_version_num(), 7);
    }

    #[test]
    fn unsupported_notification_does_not_block_the_next_notification() {
        let unsupported = json!({
            "Y": "02194603ffa062682c4f10e2dfe8f53e17d5d0329db51c8d3935cc74a4c0e0d4cb",
            "state": "FUTURE_STATE",
            "witness": null
        });
        let supported = json!({
            "Y": "02194603ffa062682c4f10e2dfe8f53e17d5d0329db51c8d3935cc74a4c0e0d4cb",
            "state": "UNSPENT",
            "witness": null
        });

        assert!(
            decode_notification_payload_for_stream(&Kind::ProofState, "sub-id", unsupported)
                .is_none()
        );
        assert!(matches!(
            decode_notification_payload_for_stream(&Kind::ProofState, "sub-id", supported),
            Some(NotificationPayload::ProofState(_))
        ));
    }

    fn proof_state_notification(sub_id: &str) -> String {
        json!({
            "jsonrpc": "2.0",
            "method": "subscribe",
            "params": {
                "subId": sub_id,
                "payload": {
                    "Y": "02194603ffa062682c4f10e2dfe8f53e17d5d0329db51c8d3935cc74a4c0e0d4cb",
                    "state": "UNSPENT",
                    "witness": null
                }
            }
        })
        .to_string()
    }

    fn subscribe_response(id: usize, sub_id: &str) -> String {
        json!({
            "jsonrpc": "2.0",
            "result": { "status": "OK", "subId": sub_id },
            "id": id
        })
        .to_string()
    }

    fn with_version(frame: &str, version: &str) -> String {
        let mut value: serde_json::Value = serde_json::from_str(frame).expect("a json frame");
        value["jsonrpc"] = json!(version);
        value.to_string()
    }

    fn error_frame(id: serde_json::Value) -> String {
        error_frame_with_code(id, -32700, "Parse error")
    }

    fn error_frame_with_code(id: serde_json::Value, code: i32, message: &str) -> String {
        json!({
            "jsonrpc": "2.0",
            "error": { "code": code, "message": message },
            "id": id
        })
        .to_string()
    }

    fn topic(name: &str) -> NotificationId<String> {
        NotificationId::MintQuoteBolt11(name.to_string())
    }

    fn pending_subscribe(sub_id: &str) -> PendingRequest {
        PendingRequest::Subscribe {
            sub_id: sub_id.to_string(),
            topic: topic(&format!("quote-for-{sub_id}")),
        }
    }

    #[test]
    fn error_without_an_id_does_not_stop_the_stream() {
        let sub_id_to_kind = HashMap::from([("sub-id".to_string(), Kind::ProofState)]);
        let mut pending_requests = HashMap::from([(1, pending_subscribe("sub-id"))]);

        assert!(matches!(
            handle_server_message(
                &error_frame(json!(null)),
                &sub_id_to_kind,
                &mut pending_requests
            ),
            ServerMessageAction::Ignore
        ));
        assert!(pending_requests.contains_key(&1));

        match handle_server_message(
            &proof_state_notification("sub-id"),
            &sub_id_to_kind,
            &mut pending_requests,
        ) {
            ServerMessageAction::Deliver(payload) => {
                assert!(matches!(*payload, NotificationPayload::ProofState(_)));
            }
            _ => panic!("expected the notification to be delivered"),
        }
    }

    #[test]
    fn error_for_an_unknown_request_does_not_stop_the_stream() {
        let sub_id_to_kind = HashMap::new();
        let mut pending_requests = HashMap::new();

        assert!(matches!(
            handle_server_message(
                &error_frame(json!(42)),
                &sub_id_to_kind,
                &mut pending_requests
            ),
            ServerMessageAction::Ignore
        ));
    }

    /// A mint with no room for one subscription has said nothing about the
    /// connection every other subscription shares.
    #[test]
    fn a_subscription_the_mint_has_no_room_for_is_asked_for_again() {
        let sub_id_to_kind = HashMap::from([("sub-id".to_string(), Kind::Bolt11MintQuote)]);
        let mut pending_requests = HashMap::from([(1, pending_subscribe("sub-id"))]);

        match handle_server_message(
            &error_frame_with_code(json!(1), WS_SERVER_BUSY_CODE, "Server busy"),
            &sub_id_to_kind,
            &mut pending_requests,
        ) {
            ServerMessageAction::Retry {
                sub_id,
                topic: refused,
            } => {
                assert_eq!(sub_id, "sub-id");
                assert_eq!(refused, topic("quote-for-sub-id"));
            }
            action => panic!("expected a retry, got {action:?}"),
        }
        assert!(pending_requests.is_empty());
    }

    /// Any code but server-busy is a refusal that will not change, and the bus
    /// polls the topics over HTTP once the stream is gone.
    #[test]
    fn a_subscription_the_mint_will_not_serve_ends_the_stream() {
        let sub_id_to_kind = HashMap::from([("sub-id".to_string(), Kind::Bolt11MintQuote)]);

        for code in [-32700, -32600, -32601, -32602, -32603] {
            let mut pending_requests = HashMap::from([(1, pending_subscribe("sub-id"))]);

            match handle_server_message(
                &error_frame_with_code(json!(1), code, "Invalid params"),
                &sub_id_to_kind,
                &mut pending_requests,
            ) {
                ServerMessageAction::Fail(err) => {
                    assert!(
                        err.to_string().contains("Invalid params"),
                        "the mint's message reaches the bus: {err}"
                    );
                }
                action => panic!("expected {code} to end the stream, got {action:?}"),
            }
            assert!(pending_requests.is_empty());
        }
    }

    /// The last subscriber can go while a subscribe is still in flight, and the
    /// refusal that answers it must change nothing: asking again would take a
    /// slot on the connection that no one reads, and ending the stream would
    /// cost every other subscription sharing it.
    #[test]
    fn a_refusal_for_a_dropped_subscription_changes_nothing() {
        let sub_id_to_kind = HashMap::new();

        for code in [WS_SERVER_BUSY_CODE, -32602] {
            let mut pending_requests = HashMap::from([(1, pending_subscribe("sub-id"))]);

            match handle_server_message(
                &error_frame_with_code(json!(1), code, "Refused"),
                &sub_id_to_kind,
                &mut pending_requests,
            ) {
                ServerMessageAction::Ignore => {}
                action => panic!("expected {code} to be ignored, got {action:?}"),
            }
            assert!(pending_requests.is_empty());
        }
    }

    /// A mint that will not drop a subscription it has no record of leaves the
    /// client nothing to do, and the connection is worth more than the answer.
    #[test]
    fn error_for_a_pending_unsubscribe_is_ignored() {
        let sub_id_to_kind = HashMap::new();
        let mut pending_requests = HashMap::from([(
            1,
            PendingRequest::Unsubscribe {
                sub_id: "sub-id".to_string(),
            },
        )]);

        assert!(matches!(
            handle_server_message(
                &error_frame(json!(1)),
                &sub_id_to_kind,
                &mut pending_requests
            ),
            ServerMessageAction::Ignore
        ));
        assert!(pending_requests.is_empty());
    }

    #[test]
    fn a_refused_subscribe_leaves_the_other_requests_pending() {
        let sub_id_to_kind = HashMap::from([
            ("first".to_string(), Kind::Bolt11MintQuote),
            ("second".to_string(), Kind::Bolt11MintQuote),
        ]);
        let mut pending_requests = HashMap::from([
            (1, pending_subscribe("first")),
            (2, pending_subscribe("second")),
        ]);

        assert!(matches!(
            handle_server_message(
                &error_frame_with_code(json!(1), WS_SERVER_BUSY_CODE, "Server busy"),
                &sub_id_to_kind,
                &mut pending_requests
            ),
            ServerMessageAction::Retry { .. }
        ));
        assert_eq!(pending_requests.get(&2), Some(&pending_subscribe("second")));
    }

    /// The response to a subscribe is the only thing on the connection that
    /// tells the loop the mint found room for one.
    #[test]
    fn a_subscribe_the_mint_answers_is_reported_as_accepted() {
        let sub_id_to_kind = HashMap::from([("sub-id".to_string(), Kind::Bolt11MintQuote)]);
        let mut pending_requests = HashMap::from([(1, pending_subscribe("sub-id"))]);

        assert!(matches!(
            handle_server_message(
                &subscribe_response(1, "sub-id"),
                &sub_id_to_kind,
                &mut pending_requests
            ),
            ServerMessageAction::Accepted
        ));
        assert!(pending_requests.is_empty());
    }

    /// A subscription the mint dropped frees a slot it never refused anything
    /// for, so the answer says nothing about the retry schedule.
    #[test]
    fn an_unsubscribe_the_mint_answers_is_ignored() {
        let sub_id_to_kind = HashMap::new();
        let mut pending_requests = HashMap::from([(
            1,
            PendingRequest::Unsubscribe {
                sub_id: "sub-id".to_string(),
            },
        )]);

        assert!(matches!(
            handle_server_message(
                &subscribe_response(1, "sub-id"),
                &sub_id_to_kind,
                &mut pending_requests
            ),
            ServerMessageAction::Ignore
        ));
        assert!(pending_requests.is_empty());
    }

    #[test]
    fn a_refusal_is_scheduled_once_per_topic() {
        let mut retries = RetrySchedule::default();

        retries.refuse(topic("quote"));
        retries.refuse(topic("quote"));

        assert!(retries.holds(&topic("quote")));
        assert_eq!(retries.take_due(), vec![topic("quote")]);
        assert!(retries.take_due().is_empty());
    }

    #[test]
    fn each_round_doubles_the_delay_up_to_the_cap() {
        let mut retries = RetrySchedule::default();
        let mut delays = Vec::new();

        for _ in 0..6 {
            retries.refuse(topic("quote"));
            retries.take_due();
            delays.push(retries.backoff.expect("a delay for the next round"));
        }

        assert_eq!(
            delays,
            vec![
                Duration::from_secs(4),
                Duration::from_secs(8),
                Duration::from_secs(16),
                Duration::from_secs(30),
                Duration::from_secs(30),
                Duration::from_secs(30),
            ]
        );
    }

    /// A mint that answers a subscribe has room on this connection, so a
    /// refusal that comes much later belongs to a new round. A schedule that
    /// keeps the grown delay makes that topic wait out a capacity problem the
    /// connection no longer has.
    #[tokio::test(start_paused = true)]
    async fn an_accepted_subscribe_takes_the_delay_back_to_the_floor() {
        let mut retries = RetrySchedule::default();

        retries.refuse(topic("quote"));
        retries.take_due();
        retries.refuse(topic("quote"));
        retries.take_due();
        assert_eq!(
            retries.backoff,
            Some(SUBSCRIBE_RETRY_BACKOFF * 4),
            "two refused rounds grow the delay"
        );

        retries.accept();
        retries.refuse(topic("quote"));

        assert!(
            tokio::time::timeout(SUBSCRIBE_RETRY_BACKOFF / 2, wait_until(retries.due_at))
                .await
                .is_err(),
            "the schedule waits its delay"
        );
        tokio::time::timeout(SUBSCRIBE_RETRY_BACKOFF, wait_until(retries.due_at))
            .await
            .expect("an accepted subscribe leaves the next refusal its first delay");
    }

    #[test]
    fn a_topic_no_subscriber_wants_leaves_the_schedule() {
        let mut retries = RetrySchedule::default();

        retries.refuse(topic("quote"));
        retries.retain(&BTreeMap::new());

        assert!(retries.take_due().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_topic_leaves_the_next_refusal_its_first_delay() {
        let mut retries = RetrySchedule::default();

        retries.refuse(topic("quote"));
        retries.retain(&BTreeMap::new());

        tokio::time::timeout(SUBSCRIBE_RETRY_BACKOFF, wait_until(retries.due_at))
            .await
            .expect("the dropped topic still leaves the deadline armed");
        assert!(retries.take_due().is_empty());
        assert_eq!(retries.backoff, None, "an empty round costs no delay");

        retries.refuse(topic("other-quote"));
        assert!(
            tokio::time::timeout(SUBSCRIBE_RETRY_BACKOFF / 2, wait_until(retries.due_at))
                .await
                .is_err(),
            "the schedule waits its delay"
        );
        tokio::time::timeout(SUBSCRIBE_RETRY_BACKOFF, wait_until(retries.due_at))
            .await
            .expect("an empty round does not push the next refusal out");
        assert_eq!(retries.take_due().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_schedule_waits_the_backoff_before_firing() {
        let mut retries = RetrySchedule::default();

        assert!(
            tokio::time::timeout(Duration::from_secs(60), wait_until(retries.due_at))
                .await
                .is_err(),
            "an empty schedule never fires"
        );

        retries.refuse(topic("first-quote"));
        assert!(
            tokio::time::timeout(SUBSCRIBE_RETRY_BACKOFF / 2, wait_until(retries.due_at))
                .await
                .is_err(),
            "the schedule waits its delay"
        );

        retries.refuse(topic("second-quote"));
        tokio::time::timeout(SUBSCRIBE_RETRY_BACKOFF, wait_until(retries.due_at))
            .await
            .expect("a later refusal does not push the deadline out");
        assert_eq!(retries.take_due().len(), 2);
    }

    #[test]
    fn notification_for_an_unknown_sub_id_is_ignored() {
        let sub_id_to_kind = HashMap::new();
        let mut pending_requests = HashMap::new();

        assert!(matches!(
            handle_server_message(
                &proof_state_notification("sub-id"),
                &sub_id_to_kind,
                &mut pending_requests
            ),
            ServerMessageAction::Ignore
        ));
    }

    #[test]
    fn unsupported_jsonrpc_version_stops_the_stream() {
        let sub_id_to_kind = HashMap::from([("sub-id".to_string(), Kind::ProofState)]);

        for frame in [
            proof_state_notification("sub-id"),
            subscribe_response(1, "sub-id"),
            error_frame(json!(1)),
        ] {
            let mut pending_requests = HashMap::from([(1, pending_subscribe("sub-id"))]);

            assert!(
                matches!(
                    handle_server_message(
                        &with_version(&frame, "1.0"),
                        &sub_id_to_kind,
                        &mut pending_requests
                    ),
                    ServerMessageAction::Fail(PubsubError::InternalStr(_))
                ),
                "{frame} should end the stream at version 1.0"
            );
        }
    }

    #[test]
    fn unparsable_frame_is_ignored() {
        let sub_id_to_kind = HashMap::new();
        let mut pending_requests = HashMap::new();

        assert!(matches!(
            handle_server_message("not json", &sub_id_to_kind, &mut pending_requests),
            ServerMessageAction::Ignore
        ));
    }

    #[test]
    fn transient_websocket_failure_keeps_streaming_enabled() {
        let error = map_ws_error(WsError::Transient("temporary disconnect".to_string()));

        assert!(matches!(error, PubsubError::InternalStr(_)));
    }

    #[test]
    fn unsupported_websocket_failure_disables_streaming() {
        let error = map_ws_error(WsError::NotSupported("404".to_string()));

        assert!(matches!(error, PubsubError::NotSupported));
    }

    #[test]
    fn terminal_websocket_failure_disables_streaming() {
        let error = map_ws_error(WsError::Terminal("attestation failed".to_string()));

        assert!(matches!(error, PubsubError::Terminal(_)));
    }

    #[test]
    fn decode_proof_state_notification() {
        let payload = json!({
            "Y": "02194603ffa062682c4f10e2dfe8f53e17d5d0329db51c8d3935cc74a4c0e0d4cb",
            "state": "UNSPENT",
            "witness": null
        });

        let decoded =
            deserialize_payload_for_kind::<String, serde_json::Error>(&Kind::ProofState, payload)
                .unwrap();

        assert!(matches!(decoded, NotificationPayload::ProofState(_)));
    }

    #[test]
    fn decode_bolt11_notifications() {
        let mint_payload = json!({
            "quote": "mint-quote",
            "request": "lnbc1...",
            "method": "bolt11",
            "state": "PAID",
            "expiry": 1234,
            "paid": true
        });
        let melt_payload = json!({
            "quote": "melt-quote",
            "amount": 21,
            "fee_reserve": 1,
            "method": "bolt11",
            "state": "PAID",
            "expiry": 1234,
            "payment_proof": "abc"
        });

        let mint_decoded = deserialize_payload_for_kind::<String, serde_json::Error>(
            &Kind::Bolt11MintQuote,
            mint_payload,
        )
        .unwrap();
        let melt_decoded = deserialize_payload_for_kind::<String, serde_json::Error>(
            &Kind::Bolt11MeltQuote,
            melt_payload,
        )
        .unwrap();

        assert!(matches!(
            mint_decoded,
            NotificationPayload::MintQuoteBolt11Response(_)
        ));
        assert!(matches!(
            melt_decoded,
            NotificationPayload::MeltQuoteBolt11Response(_)
        ));
    }

    #[test]
    fn decode_bolt12_notification() {
        let mint_payload = json!({
            "quote": "quote-id",
            "request": "lni1...",
            "amount": null,
            "unit": "sat",
            "method": "bolt12",
            "expiry": 1234,
            "pubkey": "02194603ffa062682c4f10e2dfe8f53e17d5d0329db51c8d3935cc74a4c0e0d4cb",
            "amount_paid": 0,
            "amount_issued": 0
        });
        let melt_payload = json!({
            "quote": "melt-quote",
            "amount": 21,
            "fee_reserve": 1,
            "state": "PAID",
            "expiry": 1234,
            "request": "lni1...",
            "unit": "sat"
        });

        let mint_decoded = deserialize_payload_for_kind::<String, serde_json::Error>(
            &Kind::Bolt12MintQuote,
            mint_payload,
        )
        .unwrap();
        let melt_decoded = deserialize_payload_for_kind::<String, serde_json::Error>(
            &Kind::Bolt12MeltQuote,
            melt_payload,
        )
        .unwrap();

        assert!(matches!(
            mint_decoded,
            NotificationPayload::MintQuoteBolt12Response(_)
        ));
        match melt_decoded {
            NotificationPayload::MeltQuoteBolt12Response(response) => {
                assert_eq!(response.method, PaymentMethod::BOLT12);
            }
            _ => panic!("expected bolt12 melt response"),
        }
    }

    #[test]
    fn decode_onchain_mint_notification_uses_subscription_kind() {
        let payload = json!({
            "quote": "onchain-quote",
            "request": "bc1qxy2kgdygjrsqtzq2n0yrf2493p83kkfjhx0wlh",
            "unit": "sat",
            "expiry": 1234,
            "pubkey": "02194603ffa062682c4f10e2dfe8f53e17d5d0329db51c8d3935cc74a4c0e0d4cb",
            "amount_paid": 0,
            "amount_issued": 0,
            "state": "future-extension"
        });

        let decoded = deserialize_payload_for_kind::<String, serde_json::Error>(
            &Kind::OnchainMintQuote,
            payload,
        )
        .unwrap();

        assert!(matches!(
            decoded,
            NotificationPayload::MintQuoteOnchainResponse(_)
        ));
    }

    #[test]
    fn decode_custom_notifications() {
        let mint_method = "foo".to_string();
        let melt_method = "foo".to_string();
        let mint_kind = Kind::Custom(format!("{}_mint_quote", mint_method));
        let melt_kind = Kind::Custom(format!("{}_melt_quote", melt_method));
        let mint_payload = json!({
            "quote": "mint-custom",
            "request": "custom-request",
            "amount": 42,
            "unit": "sat",
            "amount_paid": 0,
            "amount_issued": 0,
            "expiry": 1234,
            "pubkey": null,
            "extra_field": "value"
        });
        let melt_payload = json!({
            "quote": "melt-custom",
            "amount": 42,
            "fee_reserve": 1,
            "state": "PAID",
            "expiry": 1234,
            "payment_proof": null,
            "request": "custom-request",
            "unit": "sat",
            "extra_field": "value"
        });

        let mint_decoded =
            deserialize_payload_for_kind::<String, serde_json::Error>(&mint_kind, mint_payload)
                .unwrap();
        let melt_decoded =
            deserialize_payload_for_kind::<String, serde_json::Error>(&melt_kind, melt_payload)
                .unwrap();

        assert!(matches!(
            mint_decoded,
            NotificationPayload::CustomMintQuoteResponse(method, response)
                if method == mint_method && response.method == "foo"
        ));
        assert!(matches!(
            melt_decoded,
            NotificationPayload::CustomMeltQuoteResponse(method, response)
                if method == melt_method && response.method == "foo"
        ));
    }

    #[test]
    fn decode_unknown_custom_kind_errors() {
        assert!(deserialize_payload_for_kind::<String, serde_json::Error>(
            &Kind::Custom("foo_status".to_string()),
            json!({}),
        )
        .is_err());
    }

    #[test]
    fn decode_wrong_kind_errors() {
        let payload = json!({
            "Y": "02194603ffa062682c4f10e2dfe8f53e17d5d0329db51c8d3935cc74a4c0e0d4cb",
            "state": "UNSPENT",
            "witness": null
        });

        assert!(deserialize_payload_for_kind::<String, serde_json::Error>(
            &Kind::Bolt12MintQuote,
            payload,
        )
        .is_err());
    }

    #[tokio::test]
    async fn browser_ws_without_header_support_skips_protected_upgrade_before_consuming_bat() {
        use std::collections::HashMap;
        use std::str::FromStr;
        use std::sync::Arc;

        use cdk_common::database::WalletDatabase;
        use cdk_common::nuts::nut01::BlsG1PublicKey;
        use cdk_common::nuts::{CurrencyUnit, Id, Proof, State};
        use cdk_common::secret::Secret;
        use cdk_common::wallet::ProofInfo;
        use cdk_common::{Amount, AuthRequired, Method, ProtectedEndpoint, RoutePath};

        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap());
        let mint_url = MintUrl::from_str("https://mint.example.com").unwrap();
        let (secret, spend_key) = Secret::generate_v3();
        let mut proof = Proof::new(
            Amount::from(1),
            Id::from_str("020000000000000000000000000000000000000000000000000000000000000001")
                .unwrap(),
            secret,
            BlsG1PublicKey::hash_to_curve(b"ws-bat"),
        );
        proof.spend_info = Some(cdk_common::nut00::SpendInfo::bearer(spend_key));
        localstore
            .update_proofs(
                vec![
                    ProofInfo::new(proof, mint_url.clone(), State::Unspent, CurrencyUnit::Auth)
                        .unwrap(),
                ],
                vec![],
            )
            .await
            .unwrap();

        let mut protected = HashMap::new();
        protected.insert(
            ProtectedEndpoint::new(Method::Get, RoutePath::Ws),
            AuthRequired::Blind,
        );
        let auth_wallet = crate::wallet::AuthWallet::new(
            mint_url.clone(),
            None,
            localstore.clone(),
            Arc::new(crate::wallet::MintMetadataCache::new(mint_url.clone())),
            protected,
            None,
        );

        let ws_url = url::Url::parse("wss://mint.example.com/v1/ws").unwrap();
        // Browser WASM path (`supports_custom_headers = false`): must refuse
        // before popping the wallet's last BAT.
        let err = ws_auth_headers_for_target(Some(&auth_wallet), &mint_url, &ws_url, false)
            .await
            .expect_err("protected WS upgrade without header support must fail");
        assert!(err.to_string().contains("not supported"));
        assert_eq!(
            auth_wallet.total_blind_auth_balance().await.unwrap(),
            Amount::from(1),
            "browser fallback must not consume the wallet's BAT"
        );

        // Native path (`supports_custom_headers = true`): pops and signs the v3 BAT.
        let headers = ws_auth_headers_for_target(Some(&auth_wallet), &mint_url, &ws_url, true)
            .await
            .expect("native WS upgrade must sign v3 BAT");
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].0, "Blind-auth");
        assert_eq!(
            auth_wallet.total_blind_auth_balance().await.unwrap(),
            Amount::ZERO
        );
    }
}
