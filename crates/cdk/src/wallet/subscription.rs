//! Client for subscriptions
//!
//! Mint servers can send notifications to clients about changes in the state,
//! according to NUT-17, using the WebSocket protocol. This module provides a
//! subscription manager that allows clients to subscribe to notifications from
//! multiple mint servers using WebSocket or with a poll-based system, using
//! the HTTP client.
use std::collections::HashMap;
use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::Duration;

use cdk_common::nut00::KnownMethod;
use cdk_common::nut17::ws::{
    RawNotificationInner, RawWsMessageOrResponse, WsMethodRequest, WsRequest, WsUnsubscribeRequest,
    JSON_RPC_VERSION, WS_SERVER_BUSY_CODE,
};
use cdk_common::nut17::{deserialize_payload_for_kind, Kind, NotificationId};
use cdk_common::parking_lot::RwLock;
use cdk_common::pub_sub::remote_consumer::{
    Consumer, InternalRelay, RemoteActiveConsumer, StreamCtrl, SubscribeMessage, Transport,
};
use cdk_common::pub_sub::{Error as PubsubError, Spec, Subscriber};
use cdk_common::subscription::WalletParams;
use cdk_common::task::sleep;
use cdk_common::ws_client::{WsError, WsSender};
use cdk_common::{CheckStateRequest, Method, PaymentMethod, RoutePath};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::event::MintEvent;
use crate::mint_url::MintUrl;
use crate::wallet::util::escape_log_value;
use crate::wallet::MintConnector;

/// Notification Payload
pub type NotificationPayload = crate::nuts::NotificationPayload<String>;

/// Type alias
pub type ActiveSubscription = RemoteActiveConsumer<SubscriptionClient>;

/// Subscription manager
///
/// This structure should be instantiated once per wallet at most. It is
/// cloneable since all its members are Arcs.
///
/// The main goal is to provide a single interface to manage multiple
/// subscriptions to many servers to subscribe to events. If supported, the
/// WebSocket method is used to subscribe to server-side events. Otherwise, a
/// poll-based system is used, where a background task fetches information about
/// the resource every few seconds and notifies subscribers of any change
/// upstream.
///
/// The subscribers have a simple-to-use interface, receiving an
/// ActiveSubscription struct, which can be used to receive updates and to
/// unsubscribe from updates automatically on the drop.
#[derive(Clone)]
pub struct SubscriptionManager {
    all_connections: Arc<RwLock<HashMap<MintUrl, Arc<Consumer<SubscriptionClient>>>>>,
    http_client: Arc<dyn MintConnector + Send + Sync>,
    prefer_http: bool,
}

impl Debug for SubscriptionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Subscription Manager connected to {:?}",
            self.all_connections
                .write()
                .keys()
                .cloned()
                .collect::<Vec<_>>()
        )
    }
}

impl SubscriptionManager {
    /// Create a new subscription manager
    pub fn new(http_client: Arc<dyn MintConnector + Send + Sync>, prefer_http: bool) -> Self {
        Self {
            all_connections: Arc::new(RwLock::new(HashMap::new())),
            http_client,
            prefer_http,
        }
    }

    /// Subscribe to updates from a mint server with a given filter
    pub fn subscribe(
        &self,
        mint_url: MintUrl,
        filter: WalletParams,
    ) -> Result<RemoteActiveConsumer<SubscriptionClient>, PubsubError> {
        self.all_connections
            .write()
            .entry(mint_url.clone())
            .or_insert_with(|| {
                Consumer::new(
                    SubscriptionClient {
                        mint_url,
                        http_client: self.http_client.clone(),
                        req_id: 0.into(),
                    },
                    self.prefer_http,
                    (),
                )
            })
            .subscribe(filter)
    }
}

/// MintSubTopics
#[derive(Clone, Default, Debug)]
pub struct MintSubTopics {}

#[async_trait::async_trait]
impl Spec for MintSubTopics {
    type SubscriptionId = String;

    type Event = MintEvent<String>;

    type Topic = NotificationId<String>;

    type Context = ();

    fn new_instance(_context: Self::Context) -> Arc<Self>
    where
        Self: Sized,
    {
        Arc::new(Self {})
    }

    async fn fetch_events(self: &Arc<Self>, _topics: Vec<Self::Topic>, _reply_to: Subscriber<Self>)
    where
        Self: Sized,
    {
    }
}

/// Subscription client
///
/// If the server supports WebSocket subscriptions, this client will be used,
/// otherwise the HTTP pool and pause will be used (which is the less efficient
/// method).
#[derive(Debug)]
pub struct SubscriptionClient {
    http_client: Arc<dyn MintConnector + Send + Sync>,
    mint_url: MintUrl,
    req_id: AtomicUsize,
}

impl SubscriptionClient {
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

    fn get_sub_request(
        &self,
        id: String,
        params: NotificationId<String>,
    ) -> Option<(usize, String)> {
        let kind = Self::subscription_kind(&params);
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
            self.req_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        )
            .into();

        serde_json::to_string(&request)
            .inspect_err(|err| {
                tracing::error!("Could not serialize subscribe message: {:?}", err);
            })
            .map(|json| (request.id, json))
            .ok()
    }

    fn get_unsub_request(&self, sub_id: String) -> Option<(usize, String)> {
        let request: WsRequest<_> = (
            WsMethodRequest::Unsubscribe(WsUnsubscribeRequest { sub_id }),
            self.req_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        )
            .into();

        serde_json::to_string(&request)
            .inspect_err(|err| {
                tracing::error!("Could not serialize unsubscribe message: {:?}", err);
            })
            .map(|json| (request.id, json))
            .ok()
    }

    /// Fetches the current state of each topic over HTTP.
    ///
    /// Takes the relay by reference so the websocket loop, which keeps one for
    /// the life of the connection, can poll the topics the mint has no room
    /// for without giving it up.
    async fn poll_topics(
        &self,
        topics: Vec<SubscribeMessage<MintSubTopics>>,
        reply_to: &InternalRelay<MintSubTopics>,
    ) -> Result<(), PubsubError> {
        let proofs = topics
            .iter()
            .filter_map(|(_, x)| match &x {
                NotificationId::ProofState(p) => Some(*p),
                _ => None,
            })
            .collect::<Vec<_>>();

        if !proofs.is_empty() {
            for state in self
                .http_client
                .post_check_state(CheckStateRequest { ys: proofs })
                .await
                .map_err(|e| PubsubError::Internal(Box::new(e)))?
                .states
            {
                reply_to.send(MintEvent::new(NotificationPayload::ProofState(state)));
            }
        }

        for topic in topics
            .into_iter()
            .map(|(_, x)| x)
            .filter(|x| !matches!(x, NotificationId::ProofState(_)))
        {
            match topic {
                NotificationId::MintQuoteBolt11(id) => {
                    let response = match self
                        .http_client
                        .get_mint_quote_status(PaymentMethod::BOLT11, &id)
                        .await
                    {
                        Ok(success) => match success {
                            cdk_common::MintQuoteResponse::Bolt11(r) => r,
                            _ => {
                                tracing::error!("Unexpected response type for MintBolt11 {}", id);
                                continue;
                            }
                        },
                        Err(err) => {
                            tracing::error!("Error with MintBolt11 {} with {:?}", id, err);
                            continue;
                        }
                    };

                    reply_to.send(MintEvent::new(
                        NotificationPayload::MintQuoteBolt11Response(response),
                    ));
                }
                NotificationId::MeltQuoteBolt11(id) => {
                    let response = match self
                        .http_client
                        .get_melt_quote_status(PaymentMethod::BOLT11, &id)
                        .await
                    {
                        Ok(success) => match success {
                            cdk_common::MeltQuoteResponse::Bolt11(r) => r,
                            _ => {
                                tracing::error!("Unexpected response type for MeltBolt11 {}", id);
                                continue;
                            }
                        },
                        Err(err) => {
                            tracing::error!("Error with MeltBolt11 {} with {:?}", id, err);
                            continue;
                        }
                    };

                    reply_to.send(MintEvent::new(
                        NotificationPayload::MeltQuoteBolt11Response(response),
                    ));
                }
                NotificationId::MintQuoteBolt12(id) => {
                    let response = match self
                        .http_client
                        .get_mint_quote_status(PaymentMethod::BOLT12, &id)
                        .await
                    {
                        Ok(success) => match success {
                            cdk_common::MintQuoteResponse::Bolt12(r) => r,
                            _ => {
                                tracing::error!("Unexpected response type for MintBolt12 {}", id);
                                continue;
                            }
                        },
                        Err(err) => {
                            tracing::error!("Error with MintBolt12 {} with {:?}", id, err);
                            continue;
                        }
                    };

                    reply_to.send(MintEvent::new(
                        NotificationPayload::MintQuoteBolt12Response(response),
                    ));
                }
                NotificationId::MeltQuoteBolt12(id) => {
                    let response = match self
                        .http_client
                        .get_melt_quote_status(PaymentMethod::BOLT12, &id)
                        .await
                    {
                        Ok(success) => match success {
                            cdk_common::MeltQuoteResponse::Bolt12(r) => r,
                            _ => {
                                tracing::error!("Unexpected response type for MeltBolt12 {}", id);
                                continue;
                            }
                        },
                        Err(err) => {
                            tracing::error!("Error with MeltBolt12 {} with {:?}", id, err);
                            continue;
                        }
                    };

                    reply_to.send(MintEvent::new(
                        NotificationPayload::MeltQuoteBolt12Response(response),
                    ));
                }
                NotificationId::MintQuoteOnchain(id) => {
                    let response = match self
                        .http_client
                        .get_mint_quote_status(PaymentMethod::Known(KnownMethod::Onchain), &id)
                        .await
                    {
                        Ok(success) => match success {
                            cdk_common::MintQuoteResponse::Onchain(r) => r,
                            _ => {
                                tracing::error!("Unexpected response type for MintOnchain {}", id);
                                continue;
                            }
                        },
                        Err(err) => {
                            tracing::error!("Error with MintOnchain {} with {:?}", id, err);
                            continue;
                        }
                    };

                    reply_to.send(MintEvent::new(
                        NotificationPayload::MintQuoteOnchainResponse(response),
                    ));
                }
                NotificationId::MeltQuoteOnchain(id) => {
                    let response = match self
                        .http_client
                        .get_melt_quote_status(PaymentMethod::Known(KnownMethod::Onchain), &id)
                        .await
                    {
                        Ok(success) => match success {
                            cdk_common::MeltQuoteResponse::Onchain(r) => r,
                            _ => {
                                tracing::error!("Unexpected response type for MeltOnchain {}", id);
                                continue;
                            }
                        },
                        Err(err) => {
                            tracing::error!("Error with MeltOnchain {} with {:?}", id, err);
                            continue;
                        }
                    };

                    reply_to.send(MintEvent::new(
                        NotificationPayload::MeltQuoteOnchainResponse(response),
                    ));
                }
                NotificationId::MintQuoteCustom(method, id) => {
                    let response = match self
                        .http_client
                        .get_mint_quote_status(PaymentMethod::Custom(method.clone()), &id)
                        .await
                    {
                        Ok(success) => match success {
                            cdk_common::MintQuoteResponse::Custom { response, .. } => response,
                            _ => {
                                tracing::error!(
                                    "Unexpected response type for Custom Mint Quote {}",
                                    id
                                );
                                continue;
                            }
                        },
                        Err(err) => {
                            tracing::error!("Error with Custom Mint Quote {} with {:?}", id, err);
                            continue;
                        }
                    };

                    reply_to.send(MintEvent::new(
                        NotificationPayload::CustomMintQuoteResponse(method, response),
                    ));
                }
                NotificationId::MeltQuoteCustom(method, id) => {
                    let response = match self
                        .http_client
                        .get_melt_quote_status(PaymentMethod::Custom(method.clone()), &id)
                        .await
                    {
                        Ok(success) => match success {
                            cdk_common::MeltQuoteResponse::Custom((_, r)) => r,
                            _ => {
                                tracing::error!(
                                    "Unexpected response type for Custom Melt Quote {}",
                                    id
                                );
                                continue;
                            }
                        },
                        Err(err) => {
                            tracing::error!("Error with Custom Melt Quote {} with {:?}", id, err);
                            continue;
                        }
                    };

                    reply_to.send(MintEvent::new(
                        NotificationPayload::CustomMeltQuoteResponse(method, response),
                    ));
                }
                _ => {}
            }
        }

        Ok(())
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl Transport for SubscriptionClient {
    type Spec = MintSubTopics;

    fn new_name(&self) -> <Self::Spec as Spec>::SubscriptionId {
        new_subscription_id()
    }

    async fn stream(
        &self,
        ctrls: mpsc::Receiver<StreamCtrl<Self::Spec>>,
        topics: Vec<SubscribeMessage<Self::Spec>>,
        reply_to: InternalRelay<Self::Spec>,
    ) -> Result<(), PubsubError> {
        stream_client(self, ctrls, topics, reply_to).await
    }

    /// Poll on demand
    async fn poll(
        &self,
        topics: Vec<SubscribeMessage<Self::Spec>>,
        reply_to: InternalRelay<Self::Spec>,
    ) -> Result<(), PubsubError> {
        self.poll_topics(topics, &reply_to).await
    }
}

fn new_subscription_id() -> String {
    Uuid::now_v7().to_string()
}

async fn stream_client(
    client: &SubscriptionClient,
    mut ctrl: mpsc::Receiver<StreamCtrl<MintSubTopics>>,
    topics: Vec<SubscribeMessage<MintSubTopics>>,
    reply_to: InternalRelay<MintSubTopics>,
) -> Result<(), PubsubError> {
    let mut sub_id_to_kind = HashMap::new();
    let mut pending_requests = HashMap::new();

    let mut url = client
        .mint_url
        .join_paths(&["v1", "ws"])
        .expect("Could not join paths");

    if url.scheme() == "https" {
        url.set_scheme("wss").expect("Could not set scheme");
    } else {
        url.set_scheme("ws").expect("Could not set scheme");
    }

    let mut headers: Vec<(&str, String)> = Vec::new();

    {
        let auth_wallet = client.http_client.get_auth_wallet().await;
        let token = match auth_wallet.as_ref() {
            Some(auth_wallet) => {
                let endpoint = cdk_common::ProtectedEndpoint::new(Method::Get, RoutePath::Ws);
                match auth_wallet.get_auth_for_request(&endpoint).await {
                    Ok(token) => token,
                    Err(err) => {
                        tracing::warn!("Failed to get auth token: {:?}", err);
                        None
                    }
                }
            }
            None => None,
        };

        if let Some(auth_token) = token {
            let header_key = match &auth_token {
                cdk_common::AuthToken::ClearAuth(_) => "Clear-auth",
                cdk_common::AuthToken::BlindAuth(_) => "Blind-auth",
            };

            let header_value = auth_token.to_string();
            headers.push((header_key, header_value));
        }
    }

    let url_str = url.to_string();
    let header_refs: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();

    tracing::debug!("Connecting to {}", url);
    let (mut sender, mut receiver) = client
        .http_client
        .connect_websocket(&url_str, &header_refs)
        .await
        .map_err(|err| {
            tracing::error!("Error connecting: {err:?}");
            map_ws_error(err)
        })?;

    tracing::debug!("Connected to {}", url);

    for (name, topic) in topics {
        send_subscribe(
            client,
            &mut sender,
            &mut sub_id_to_kind,
            &mut pending_requests,
            name,
            topic,
        )
        .await?;
    }

    let mut retries = RetrySchedule::default();

    loop {
        tokio::select! {
            Some(msg) = ctrl.recv() => {
                match msg {
                    StreamCtrl::Subscribe(msg) => {
                        send_subscribe(
                            client,
                            &mut sender,
                            &mut sub_id_to_kind,
                            &mut pending_requests,
                            msg.0,
                            msg.1,
                        )
                        .await?;
                    }
                    StreamCtrl::Unsubscribe(msg) => {
                        sub_id_to_kind.remove(&msg);
                        retries.cancel(&msg);
                        let (request_id, req) = if let Some(req) = client.get_unsub_request(msg.clone()) {
                            req
                        } else {
                            continue;
                        };
                        sender.send(req).await.map_err(map_ws_error)?;
                        pending_requests.insert(
                            request_id,
                            PendingRequest::Unsubscribe { sub_id: msg },
                        );
                    }
                    StreamCtrl::Stop => {
                        if let Err(err) = sender.close().await {
                            tracing::error!("Closing error {err:?}");
                        }
                        return Ok(());
                    }
                };
            }
            msg = receiver.recv() => {
                let msg = match msg {
                    Some(Ok(msg)) => msg,
                    Some(Err(err)) => {
                        if let Err(err) = sender.close().await {
                            tracing::error!("Closing error {err:?}");
                        }
                        return Err(map_ws_error(err));
                    }
                    None => {
                        return Err(PubsubError::InternalStr(
                            "WebSocket stream closed unexpectedly".to_string(),
                        ));
                    }
                };
                match handle_server_message(&msg, &sub_id_to_kind, &mut pending_requests) {
                    ServerMessageAction::Ignore => continue,
                    ServerMessageAction::Deliver(payload) => reply_to.send(*payload),
                    ServerMessageAction::Retry((sub_id, topic)) => {
                        sub_id_to_kind.remove(&sub_id);
                        retries.refuse(sub_id, topic);
                    }
                    ServerMessageAction::Fail(err) => return Err(err),
                }
            }
            () = retries.wait() => {
                let due = retries.take_due();

                poll_refused(client, due.clone(), &reply_to).await;

                for (name, topic) in due {
                    send_subscribe(
                        client,
                        &mut sender,
                        &mut sub_id_to_kind,
                        &mut pending_requests,
                        name,
                        topic,
                    )
                    .await?;
                }
            }
        }
    }
}

/// First delay before a refused subscription is asked for again, matching the
/// consumer's reconnect window so a wallet does not learn two rhythms.
const SUBSCRIBE_RETRY_BACKOFF: Duration = Duration::from_millis(2_000);

/// Longest delay between attempts at a refused subscription.
const SUBSCRIBE_RETRY_MAX_BACKOFF: Duration = Duration::from_millis(30_000);

/// Subscriptions the mint refused, and when to ask for them again.
///
/// The delay grows per round rather than per subscription: a refusal is the
/// mint's statement about this connection, so one schedule for the connection
/// is the right granularity and costs one timer however many are waiting.
#[derive(Default)]
struct RetrySchedule {
    refused: HashMap<String, NotificationId<String>>,
    backoff: Option<Duration>,
    timer: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl RetrySchedule {
    /// Keeps the subscription id the mint refused, because the consumer's
    /// registry maps the topic to that name and a later unsubscribe carries it.
    fn refuse(&mut self, sub_id: String, topic: NotificationId<String>) {
        self.refused.insert(sub_id, topic);

        if self.timer.is_none() {
            let delay = self.backoff.unwrap_or(SUBSCRIBE_RETRY_BACKOFF);
            self.timer = Some(Box::pin(sleep(delay)));
        }
    }

    /// Drops a subscription the consumer no longer wants.
    fn cancel(&mut self, sub_id: &str) {
        self.refused.remove(sub_id);
    }

    /// Resolves when the refused subscriptions are due, and never while there
    /// are none.
    ///
    /// Cancelling this leaves the part-elapsed timer in place, so traffic on a
    /// busy connection cannot keep pushing the retry out.
    async fn wait(&mut self) {
        match self.timer.as_mut() {
            Some(timer) => {
                timer.await;
                self.timer = None;
            }
            None => std::future::pending().await,
        }
    }

    /// Takes everything due and grows the delay for the round after this one.
    ///
    /// A cancelled subscription leaves its timer armed, so an empty round
    /// happens and must not spend a doubling that the next refusal would then
    /// wait out.
    fn take_due(&mut self) -> Vec<SubscribeMessage<MintSubTopics>> {
        let due: Vec<SubscribeMessage<MintSubTopics>> = self.refused.drain().collect();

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

/// Fetches the state of the subscriptions the mint had no room for, so a topic
/// waiting for a slot still sees changes while it waits.
///
/// A failure is tolerable because the topic keeps its place in the schedule and
/// the next round polls it again, so it is logged rather than ending a stream
/// that is serving every other subscription.
async fn poll_refused(
    client: &SubscriptionClient,
    topics: Vec<SubscribeMessage<MintSubTopics>>,
    reply_to: &InternalRelay<MintSubTopics>,
) {
    if let Err(err) = client.poll_topics(topics, reply_to).await {
        tracing::warn!(
            "Could not poll the subscriptions the mint refused: {:?}",
            err
        );
    }
}

/// Sends one subscribe frame and records what it is waiting for.
///
/// Shared by the initial subscriptions, the consumer's later requests and the
/// retries, so a retried subscription cannot drift from a first attempt.
async fn send_subscribe(
    client: &SubscriptionClient,
    sender: &mut WsSender,
    sub_id_to_kind: &mut HashMap<String, Kind>,
    pending_requests: &mut HashMap<usize, PendingRequest>,
    name: String,
    topic: NotificationId<String>,
) -> Result<(), PubsubError> {
    let kind = SubscriptionClient::subscription_kind(&topic);
    let Some((request_id, req)) = client.get_sub_request(name.clone(), topic.clone()) else {
        return Ok(());
    };

    sub_id_to_kind.insert(name.clone(), kind);
    sender.send(req).await.map_err(map_ws_error)?;
    pending_requests.insert(
        request_id,
        PendingRequest::Subscribe {
            sub_id: name,
            topic,
        },
    );

    Ok(())
}

#[derive(Debug)]
enum ServerMessageAction {
    Deliver(Box<NotificationPayload>),
    Ignore,
    /// Poll this one over HTTP and ask again, the mint has no room for it.
    Retry(SubscribeMessage<MintSubTopics>),
    Fail(PubsubError),
}

/// Decide what a frame from the server means for the websocket loop.
///
/// A mint with no room for one subscription keeps the stream, because every
/// other subscription on the connection shares it and the refused one will fit
/// later. Any other refusal ends the stream, so the consumer falls back to
/// polling instead of asking a mint that will say no again.
fn handle_server_message(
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

            ServerMessageAction::Ignore
        }
        RawWsMessageOrResponse::ErrorResponse(error) => {
            match error.id.and_then(|id| pending_requests.remove(&id)) {
                Some(PendingRequest::Subscribe { sub_id, topic }) => {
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
                    ServerMessageAction::Retry((sub_id, topic))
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
enum PendingRequest {
    /// Carries the topic so a refused subscription can be asked for again
    /// without reading the consumer's registry back.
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

fn map_ws_error(err: WsError) -> PubsubError {
    match err {
        WsError::Transient(message) => PubsubError::InternalStr(message),
        WsError::NotSupported(_) => PubsubError::NotSupported,
        WsError::Terminal(message) => PubsubError::Terminal(message),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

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

    fn error_frame_with_code(id: serde_json::Value, code: i64, message: &str) -> String {
        json!({
            "jsonrpc": "2.0",
            "error": { "code": code, "message": message },
            "id": id
        })
        .to_string()
    }

    fn pending_subscribe(sub_id: &str) -> PendingRequest {
        PendingRequest::Subscribe {
            sub_id: sub_id.to_string(),
            topic: NotificationId::MintQuoteBolt11(format!("quote-for-{sub_id}")),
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
        let sub_id_to_kind = HashMap::new();
        let mut pending_requests = HashMap::from([(1, pending_subscribe("sub-id"))]);

        match handle_server_message(
            &error_frame_with_code(json!(1), -32000, "Server busy"),
            &sub_id_to_kind,
            &mut pending_requests,
        ) {
            ServerMessageAction::Retry((sub_id, topic)) => {
                assert_eq!(sub_id, "sub-id");
                assert_eq!(
                    topic,
                    NotificationId::MintQuoteBolt11("quote-for-sub-id".to_string())
                );
            }
            action => panic!("expected a retry, got {action:?}"),
        }
        assert!(pending_requests.is_empty());
    }

    /// Any code but server-busy is a refusal that will not change, and the
    /// consumer polls the topics over HTTP once the stream is gone.
    #[test]
    fn a_subscription_the_mint_will_not_serve_ends_the_stream() {
        let sub_id_to_kind = HashMap::new();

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
                        "the mint's message reaches the consumer: {err}"
                    );
                }
                action => panic!("expected {code} to end the stream, got {action:?}"),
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
        let sub_id_to_kind = HashMap::new();
        let mut pending_requests = HashMap::from([
            (1, pending_subscribe("first")),
            (2, pending_subscribe("second")),
        ]);

        assert!(matches!(
            handle_server_message(
                &error_frame_with_code(json!(1), -32000, "Server busy"),
                &sub_id_to_kind,
                &mut pending_requests
            ),
            ServerMessageAction::Retry(_)
        ));
        assert_eq!(pending_requests.get(&2), Some(&pending_subscribe("second")));
    }

    fn topic(name: &str) -> NotificationId<String> {
        NotificationId::MintQuoteBolt11(name.to_string())
    }

    #[test]
    fn a_refusal_is_scheduled_once_per_subscription() {
        let mut retries = RetrySchedule::default();

        retries.refuse("sub-id".to_string(), topic("quote"));
        retries.refuse("sub-id".to_string(), topic("quote"));

        assert_eq!(
            retries.take_due(),
            vec![("sub-id".to_string(), topic("quote"))]
        );
        assert!(retries.take_due().is_empty());
    }

    #[test]
    fn each_round_doubles_the_delay_up_to_the_cap() {
        let mut retries = RetrySchedule::default();
        let mut delays = Vec::new();

        for _ in 0..6 {
            retries.refuse("sub-id".to_string(), topic("quote"));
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

    #[test]
    fn cancelling_drops_a_subscription_the_consumer_no_longer_wants() {
        let mut retries = RetrySchedule::default();

        retries.refuse("sub-id".to_string(), topic("quote"));
        retries.cancel("sub-id");

        assert!(retries.take_due().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_leaves_the_next_refusal_its_first_delay() {
        let mut retries = RetrySchedule::default();

        retries.refuse("sub-id".to_string(), topic("quote"));
        retries.cancel("sub-id");

        tokio::time::timeout(SUBSCRIBE_RETRY_BACKOFF, retries.wait())
            .await
            .expect("the cancelled subscription still leaves its timer armed");
        assert!(retries.take_due().is_empty());
        assert_eq!(retries.backoff, None, "an empty round costs no delay");

        retries.refuse("other".to_string(), topic("other-quote"));
        assert!(
            tokio::time::timeout(SUBSCRIBE_RETRY_BACKOFF / 2, retries.wait())
                .await
                .is_err(),
            "the schedule waits its delay"
        );
        tokio::time::timeout(SUBSCRIBE_RETRY_BACKOFF, retries.wait())
            .await
            .expect("a cancelled round does not push the next refusal out");
        assert_eq!(retries.take_due().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_schedule_waits_the_backoff_before_firing() {
        let mut retries = RetrySchedule::default();

        assert!(
            tokio::time::timeout(Duration::from_secs(60), retries.wait())
                .await
                .is_err(),
            "an empty schedule never fires"
        );

        retries.refuse("first".to_string(), topic("first-quote"));
        assert!(
            tokio::time::timeout(SUBSCRIBE_RETRY_BACKOFF / 2, retries.wait())
                .await
                .is_err(),
            "the schedule waits its delay"
        );

        retries.refuse("second".to_string(), topic("second-quote"));
        tokio::time::timeout(SUBSCRIBE_RETRY_BACKOFF, retries.wait())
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
}
