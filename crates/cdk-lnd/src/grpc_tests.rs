//! Exercise the real gRPC client against a controllable streaming LND server.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cdk_common::bitcoin::hashes::sha256;
use cdk_common::bitcoin::secp256k1::{PublicKey, Secp256k1, SecretKey};
use cdk_common::database::{self, KVStore, KVStoreDatabase, KVStoreTransaction};
use cdk_common::lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};
use cdk_common::payment::{Bolt11IncomingPaymentOptions, MintPayment};
use futures::StreamExt;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use prost::Message;
use tokio::sync::{broadcast, watch, Mutex, Notify, Semaphore};
use tokio_util::sync::CancellationToken;

use super::incoming::{
    encode_kv_u64, parse_kv_u64, IncomingCursorState, BOOTSTRAP_ADD_INDEX_KV_KEY,
    LAST_SETTLE_INDEX_KV_KEY, LEGACY_LAST_ADD_INDEX_KV_KEY, LND_KV_SECONDARY_NAMESPACE,
    PENDING_REPLAY_KV_SECONDARY_NAMESPACE,
};
use super::*;
use crate::lnrpc::payment::PaymentStatus;

#[derive(Clone)]
pub(super) enum KvWriteHook {
    Barrier {
        key: Option<&'static str>,
        armed: Arc<AtomicBool>,
        entered: Arc<Notify>,
        release: Arc<Notify>,
    },
    HoldCheckpointAndFailReplay {
        entered: Arc<Notify>,
        release: Arc<Notify>,
        replay_failed: Arc<Notify>,
    },
    FailKeyOnce {
        key: &'static str,
        armed: Arc<AtomicBool>,
    },
    FailKeyAlways {
        key: &'static str,
        attempts: Arc<AtomicUsize>,
        entered: Arc<Notify>,
    },
}

impl KvWriteHook {
    async fn before_write(&self, key: &str) -> Result<(), database::Error> {
        match self {
            Self::Barrier {
                key: target,
                armed,
                entered,
                release,
            } => {
                if target.is_none_or(|expected| expected == key)
                    && armed.swap(false, Ordering::SeqCst)
                {
                    entered.notify_one();
                    release.notified().await;
                }
                Ok(())
            }
            Self::HoldCheckpointAndFailReplay { replay_failed, .. } => {
                if key == OUT_OF_ORDER_LOWER_PAYMENT_ID {
                    replay_failed.notify_one();
                    return Err(database::Error::Internal(
                        "injected replay failure".to_owned(),
                    ));
                }
                Ok(())
            }
            Self::FailKeyOnce { key: target, armed } => {
                if key == *target && armed.swap(false, Ordering::SeqCst) {
                    return Err(database::Error::Internal(format!(
                        "injected KV write failure for {key}"
                    )));
                }
                Ok(())
            }
            Self::FailKeyAlways {
                key: target,
                attempts,
                entered,
            } => {
                if key == *target {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    entered.notify_waiters();
                    return Err(database::Error::Internal(format!(
                        "persistent KV write failure for {key}"
                    )));
                }
                Ok(())
            }
        }
    }
}

struct HookKvTx {
    inner: Box<dyn KVStoreTransaction<database::Error> + Send + Sync>,
    hook: KvWriteHook,
    checkpoint: bool,
}

#[async_trait]
impl database::DbTransactionFinalizer for HookKvTx {
    type Err = database::Error;

    async fn commit(self: Box<Self>) -> Result<(), Self::Err> {
        self.inner.commit().await?;
        // Release SQLite before blocking so a second stream can attempt its replay write.
        if self.checkpoint {
            if let KvWriteHook::HoldCheckpointAndFailReplay {
                entered, release, ..
            } = self.hook
            {
                entered.notify_one();
                release.notified().await;
            }
        }
        Ok(())
    }

    async fn rollback(self: Box<Self>) -> Result<(), Self::Err> {
        self.inner.rollback().await
    }
}

#[async_trait]
impl KVStoreTransaction<database::Error> for HookKvTx {
    async fn kv_read(
        &mut self,
        p: &str,
        s: &str,
        k: &str,
    ) -> Result<Option<Vec<u8>>, database::Error> {
        self.inner.kv_read(p, s, k).await
    }

    async fn kv_write(
        &mut self,
        p: &str,
        s: &str,
        k: &str,
        v: &[u8],
    ) -> Result<(), database::Error> {
        self.checkpoint |= k == LAST_SETTLE_INDEX_KV_KEY;
        self.hook.before_write(k).await?;
        self.inner.kv_write(p, s, k, v).await
    }

    async fn kv_write_if_absent(
        &mut self,
        p: &str,
        s: &str,
        k: &str,
        v: &[u8],
    ) -> Result<bool, database::Error> {
        self.checkpoint |= k == LAST_SETTLE_INDEX_KV_KEY;
        self.hook.before_write(k).await?;
        self.inner.kv_write_if_absent(p, s, k, v).await
    }

    async fn kv_remove(&mut self, p: &str, s: &str, k: &str) -> Result<(), database::Error> {
        self.inner.kv_remove(p, s, k).await
    }

    async fn kv_write_if_equals(
        &mut self,
        p: &str,
        s: &str,
        k: &str,
        expected: &[u8],
        replacement: &[u8],
    ) -> Result<bool, database::Error> {
        self.checkpoint |= k == LAST_SETTLE_INDEX_KV_KEY;
        self.hook.before_write(k).await?;
        self.inner
            .kv_write_if_equals(p, s, k, expected, replacement)
            .await
    }

    async fn kv_list(&mut self, p: &str, s: &str) -> Result<Vec<String>, database::Error> {
        self.inner.kv_list(p, s).await
    }
}

pub(super) struct HookKvStore {
    pub(super) inner: Arc<cdk_sqlite::MintSqliteDatabase>,
    pub(super) hook: KvWriteHook,
}

#[async_trait]
impl KVStoreDatabase for HookKvStore {
    type Err = database::Error;

    async fn kv_read(&self, p: &str, s: &str, k: &str) -> Result<Option<Vec<u8>>, Self::Err> {
        self.inner.kv_read(p, s, k).await
    }

    async fn kv_list(&self, p: &str, s: &str) -> Result<Vec<String>, Self::Err> {
        self.hook.before_write(s).await?;
        self.inner.kv_list(p, s).await
    }
}

#[async_trait]
impl KVStore for HookKvStore {
    async fn begin_transaction(
        &self,
    ) -> Result<Box<dyn KVStoreTransaction<Self::Err> + Send + Sync>, database::Error> {
        let tx = KVStore::begin_transaction(self.inner.as_ref()).await?;
        Ok(Box::new(HookKvTx {
            inner: tx,
            hook: self.hook.clone(),
            checkpoint: false,
        }))
    }
}

#[derive(Clone)]
pub(super) enum TrackBehavior {
    TrailersOnly(tonic::Code),
    HeadersThenTrailer(tonic::Code),
    DelayedPayment(Box<lnrpc::Payment>, Arc<Notify>),
}

pub(super) fn grpc_frame(message: &impl Message) -> Frame<Bytes> {
    let bytes = message.encode_to_vec();
    let mut frame = vec![0];
    frame.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    frame.extend_from_slice(&bytes);
    Frame::data(Bytes::from(frame))
}

fn grpc_trailers(code: tonic::Code) -> Frame<Bytes> {
    let mut trailers = http::HeaderMap::new();
    trailers.insert("grpc-status", (code as i32).to_string().parse().unwrap());
    Frame::trailers(trailers)
}

fn grpc_status_response(code: tonic::Code) -> http::Response<tonic::body::Body> {
    http::Response::builder()
        .header("content-type", "application/grpc")
        .header("grpc-status", (code as i32).to_string())
        .body(tonic::body::Body::empty())
        .unwrap()
}

fn grpc_stream_response<S>(stream: S) -> http::Response<tonic::body::Body>
where
    S: futures::Stream<Item = Result<Frame<Bytes>, Infallible>> + Send + 'static,
{
    http::Response::builder()
        .header("content-type", "application/grpc")
        .body(tonic::body::Body::new(StreamBody::new(stream)))
        .unwrap()
}

fn unary_grpc_response(message: &impl Message) -> http::Response<tonic::body::Body> {
    grpc_stream_response(futures::stream::iter([
        Ok::<_, Infallible>(grpc_frame(message)),
        Ok::<_, Infallible>(grpc_trailers(tonic::Code::Ok)),
    ]))
}

type ListPageBarrier = (u64, Arc<Notify>, Arc<Notify>);

pub(super) type SendToRouteScript = (
    Result<lnrpc::HtlcAttempt, tonic::Code>,
    Option<lnrpc::Payment>,
);

#[derive(Clone)]
pub(super) struct MockLnd {
    pub(super) payment: watch::Sender<Option<lnrpc::Payment>>,
    pub(super) invoices: broadcast::Sender<lnrpc::Invoice>,
    pub(super) invoice_backlog: Arc<Mutex<Vec<lnrpc::Invoice>>>,
    pub(super) invoice_sub_requests: Arc<Mutex<Vec<lnrpc::InvoiceSubscription>>>,
    pub(super) sends: Arc<AtomicUsize>,
    pub(super) tracks: Arc<Mutex<Vec<routerrpc::TrackPaymentRequest>>>,
    pub(super) track_overrides: Arc<Mutex<VecDeque<TrackBehavior>>>,
    pub(super) track_always_unavailable: Arc<AtomicBool>,
    pub(super) query_routes_responses: Arc<Mutex<VecDeque<lnrpc::QueryRoutesResponse>>>,
    pub(super) send_to_route_responses: Arc<Mutex<VecDeque<SendToRouteScript>>>,
    pub(super) silent: Arc<AtomicBool>,
    pub(super) silent_send: Arc<AtomicBool>,
    pub(super) send_gate: Arc<Semaphore>,
    /// When set, `SendPaymentV2` does not overwrite `self.payment` with `Initiated`.
    pub(super) send_leaves_missing: Arc<AtomicBool>,
    /// When set, `SubscribeInvoices` withholds HTTP/2 response headers until
    /// `invoice_headers_gate` is notified.
    pub(super) hold_invoice_headers: Arc<AtomicBool>,
    pub(super) invoice_headers_gate: Arc<Notify>,
    pub(super) invoice_always_unavailable: Arc<AtomicBool>,
    invoice_stream_drop: Arc<Notify>,
    pub(super) invoice_subscriptions: Arc<AtomicUsize>,
    list_invoices_calls: Arc<AtomicUsize>,
    list_invoice_requests: Arc<Mutex<Vec<(u64, u64, usize)>>>,
    /// Optional one-shot barrier triggered after serving a `ListInvoices` page
    /// with `index_offset == target_offset`, before the response is returned.
    list_page_barrier: Arc<Mutex<Option<ListPageBarrier>>>,
    add_invoice_responses: Arc<Mutex<VecDeque<lnrpc::AddInvoiceResponse>>>,
}

impl MockLnd {
    pub(super) fn set_status(&self, status: PaymentStatus) {
        self.set_payment(lnrpc::Payment {
            status: status as i32,
            value_msat: 10_000,
            fee_msat: 501,
            payment_preimage: if status == PaymentStatus::Succeeded {
                "preimage".to_string()
            } else {
                String::new()
            },
            ..Default::default()
        });
    }

    pub(super) fn set_payment(&self, payment: lnrpc::Payment) {
        self.payment.send_replace(Some(payment));
    }

    fn payment_watch_response(&self, silent: bool) -> http::Response<tonic::body::Body> {
        let updates = futures::stream::unfold(
            (self.payment.subscribe(), true),
            move |(mut receiver, first)| async move {
                if silent {
                    futures::future::pending::<()>().await;
                }
                if !first && receiver.changed().await.is_err() {
                    return None;
                }
                let update = receiver.borrow_and_update().clone();
                let frame = match update {
                    Some(update) => grpc_frame(&update),
                    None => grpc_trailers(tonic::Code::Unavailable),
                };
                Some((Ok::<_, Infallible>(frame), (receiver, false)))
            },
        );
        grpc_stream_response(updates)
    }

    async fn serve(&self, request: http::Request<Incoming>) -> http::Response<tonic::body::Body> {
        let path = request.uri().path().to_owned();
        let body = request.into_body().collect().await.unwrap().to_bytes();
        match path.as_str() {
            "/routerrpc.Router/SendPaymentV2" => {
                let request = routerrpc::SendPaymentRequest::decode(&body[5..]).unwrap();
                assert!(!request.cancelable);
                self.sends.fetch_add(1, Ordering::SeqCst);
                let _permit = self.send_gate.acquire().await.unwrap();
                if !self.send_leaves_missing.load(Ordering::SeqCst) {
                    let next_index = self
                        .payment
                        .borrow()
                        .as_ref()
                        .map(|p| p.payment_index.saturating_add(1))
                        .unwrap_or(1);
                    self.set_payment(lnrpc::Payment {
                        status: PaymentStatus::Initiated as i32,
                        value_msat: 10_000,
                        fee_msat: 501,
                        payment_index: next_index,
                        creation_time_ns: next_index as i64 * 1_000,
                        ..Default::default()
                    });
                }
                let silent =
                    self.silent.load(Ordering::SeqCst) || self.silent_send.load(Ordering::SeqCst);
                self.payment_watch_response(silent)
            }
            "/routerrpc.Router/TrackPaymentV2" => {
                let request = routerrpc::TrackPaymentRequest::decode(&body[5..]).unwrap();
                assert!(!request.no_inflight_updates);
                self.tracks.lock().await.push(request);

                if self.track_always_unavailable.load(Ordering::SeqCst) {
                    return grpc_status_response(tonic::Code::Unavailable);
                }

                if let Some(behavior) = self.track_overrides.lock().await.pop_front() {
                    return match behavior {
                        TrackBehavior::TrailersOnly(code) => grpc_status_response(code),
                        TrackBehavior::HeadersThenTrailer(code) => grpc_stream_response(
                            futures::stream::iter([Ok::<_, Infallible>(grpc_trailers(code))]),
                        ),
                        TrackBehavior::DelayedPayment(payment, gate) => {
                            grpc_stream_response(futures::stream::once(async move {
                                gate.notified().await;
                                Ok::<_, Infallible>(grpc_frame(payment.as_ref()))
                            }))
                        }
                    };
                }

                if self.payment.borrow().is_none() {
                    return grpc_status_response(tonic::Code::NotFound);
                }

                self.payment_watch_response(self.silent.load(Ordering::SeqCst))
            }
            "/lnrpc.Lightning/QueryRoutes" => {
                let _request = lnrpc::QueryRoutesRequest::decode(&body[5..]).unwrap();
                let response = self
                    .query_routes_responses
                    .lock()
                    .await
                    .pop_front()
                    .expect("expected scripted QueryRoutes response");
                unary_grpc_response(&response)
            }
            "/routerrpc.Router/SendToRouteV2" => {
                let _request = routerrpc::SendToRouteRequest::decode(&body[5..]).unwrap();
                let (response, updated_payment) = self
                    .send_to_route_responses
                    .lock()
                    .await
                    .pop_front()
                    .expect("expected scripted SendToRouteV2 response");
                if let Some(payment) = updated_payment {
                    self.set_payment(payment);
                }
                match response {
                    Ok(attempt) => unary_grpc_response(&attempt),
                    Err(code) => grpc_status_response(code),
                }
            }
            "/lnrpc.Lightning/SubscribeInvoices" => {
                let sub_req = lnrpc::InvoiceSubscription::decode(&body[5..]).unwrap();
                self.invoice_sub_requests.lock().await.push(sub_req);
                self.invoice_subscriptions.fetch_add(1, Ordering::SeqCst);
                if self.invoice_always_unavailable.load(Ordering::SeqCst) {
                    return grpc_status_response(tonic::Code::Unavailable);
                }
                if self.hold_invoice_headers.load(Ordering::SeqCst) {
                    self.invoice_headers_gate.notified().await;
                }
                // Match real LND's `SubscribeInvoices` contract: historical
                // settlement replay happens only when `settle_index > 0`
                // (`channeldb/invoices.go`), never for `settle_index == 0`.
                let replay: VecDeque<lnrpc::Invoice> = if sub_req.settle_index > 0 {
                    self.invoice_backlog
                        .lock()
                        .await
                        .iter()
                        .filter(|inv| inv.settle_index > sub_req.settle_index)
                        .cloned()
                        .collect()
                } else {
                    VecDeque::new()
                };
                let rx = self.invoices.subscribe();
                let drop_signal = Arc::clone(&self.invoice_stream_drop);
                let stream = futures::stream::unfold(
                    (replay, rx, drop_signal, false),
                    |(mut replay, mut rx, drop_signal, done)| async move {
                        if done {
                            return None;
                        }
                        if let Some(invoice) = replay.pop_front() {
                            return Some((
                                Ok::<_, Infallible>(grpc_frame(&invoice)),
                                (replay, rx, drop_signal, false),
                            ));
                        }
                        loop {
                            tokio::select! {
                                biased;
                                _ = drop_signal.notified() => {
                                    return Some((
                                        Ok::<_, Infallible>(grpc_trailers(tonic::Code::Unavailable)),
                                        (replay, rx, drop_signal, true),
                                    ));
                                }
                                item = rx.recv() => match item {
                                    Ok(invoice) => {
                                        return Some((
                                            Ok::<_, Infallible>(grpc_frame(&invoice)),
                                            (replay, rx, drop_signal, false),
                                        ));
                                    }
                                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                    Err(broadcast::error::RecvError::Closed) => return None,
                                }
                            }
                        }
                    },
                );
                grpc_stream_response(stream)
            }
            "/lnrpc.Lightning/ListInvoices" => {
                self.list_invoices_calls.fetch_add(1, Ordering::SeqCst);
                let req = lnrpc::ListInvoiceRequest::decode(&body[5..]).unwrap();
                let limit = if req.num_max_invoices == 0 {
                    100
                } else {
                    req.num_max_invoices as usize
                };
                let mut matching: Vec<lnrpc::Invoice> = self
                    .invoice_backlog
                    .lock()
                    .await
                    .iter()
                    .filter(|inv| {
                        if req.reversed {
                            req.index_offset == 0 || inv.add_index < req.index_offset
                        } else {
                            inv.add_index > req.index_offset
                        }
                    })
                    .cloned()
                    .collect();
                if req.reversed {
                    matching.sort_by_key(|inv| std::cmp::Reverse(inv.add_index));
                    matching.truncate(limit);
                    matching.reverse();
                } else {
                    matching.sort_by_key(|inv| inv.add_index);
                    matching.truncate(limit);
                }
                let first_index_offset = matching.first().map(|inv| inv.add_index).unwrap_or(0);
                let last_index_offset = matching.last().map(|inv| inv.add_index).unwrap_or(0);
                if !req.reversed {
                    self.list_invoice_requests.lock().await.push((
                        req.index_offset,
                        req.num_max_invoices,
                        matching.len(),
                    ));
                }
                let barrier = {
                    let mut guard = self.list_page_barrier.lock().await;
                    match guard.as_ref() {
                        Some((target, _, _)) if !req.reversed && req.index_offset == *target => {
                            guard.take().map(|(_, entered, release)| (entered, release))
                        }
                        _ => None,
                    }
                };
                if let Some((entered, release)) = barrier {
                    entered.notify_one();
                    release.notified().await;
                }
                unary_grpc_response(&lnrpc::ListInvoiceResponse {
                    invoices: matching,
                    first_index_offset,
                    last_index_offset,
                })
            }
            "/lnrpc.Lightning/AddInvoice" => {
                let resp = self
                    .add_invoice_responses
                    .lock()
                    .await
                    .pop_front()
                    .expect("scripted AddInvoiceResponse");
                unary_grpc_response(&resp)
            }
            "/lnrpc.Lightning/LookupInvoice" => {
                let req = lnrpc::PaymentHash::decode(&body[5..]).unwrap();
                let found = self
                    .invoice_backlog
                    .lock()
                    .await
                    .iter()
                    .find(|inv| inv.r_hash == req.r_hash)
                    .cloned();
                match found {
                    Some(inv) => unary_grpc_response(&inv),
                    None => grpc_status_response(tonic::Code::NotFound),
                }
            }
            _ => panic!("unexpected RPC {path}"),
        }
    }
}

pub(super) fn build_test_backend(
    address: String,
    kv_store: DynKVStore,
    payment_wait_timeout: Duration,
) -> Lnd {
    let node_key = SecretKey::from_slice(&[9; 32]).unwrap();
    let node_pubkey = PublicKey::from_secret_key(&Secp256k1::new(), &node_key);
    let lnd_client = client::Client::for_test(address.parse().unwrap());
    let outgoing_monitor = outgoing::Monitor::new(
        lnd_client.clone(),
        kv_store.clone(),
        Duration::from_millis(25),
    );
    Lnd {
        _address: address,
        _cert_file: PathBuf::new(),
        _macaroon_file: PathBuf::new(),
        lnd_client,
        node_pubkey,
        invoice_currency: Currency::Regtest,
        fee_reserve: FeeReserve {
            min_fee_reserve: 0.into(),
            percent_fee_reserve: 0.0,
        },
        allow_self_payment: true,
        kv_store,
        event_streams: Arc::new(std::sync::Mutex::new(EventStreamState::new())),
        incoming_cursor: Arc::new(std::sync::Mutex::new(IncomingCursorState::default())),
        settings: SettingsResponse {
            unit: "msat".to_string(),
            bolt11: None,
            bolt12: None,
            onchain: None,
            custom: Default::default(),
        },
        unit: CurrencyUnit::Msat,
        outgoing_monitor,
        payment_wait_timeout,
    }
}

pub(super) async fn fixture_with_kv_and_wait(
    kv_store: DynKVStore,
    payment_wait_timeout: Duration,
) -> (Lnd, MockLnd, tokio_util::sync::DropGuard) {
    let state = MockLnd {
        payment: watch::channel(None).0,
        invoices: broadcast::channel(512).0,
        invoice_backlog: Arc::new(Mutex::new(Vec::new())),
        invoice_sub_requests: Arc::new(Mutex::new(Vec::new())),
        sends: Arc::new(AtomicUsize::new(0)),
        tracks: Arc::new(Mutex::new(Vec::new())),
        track_overrides: Arc::new(Mutex::new(VecDeque::new())),
        track_always_unavailable: Arc::new(AtomicBool::new(false)),
        query_routes_responses: Arc::new(Mutex::new(VecDeque::new())),
        send_to_route_responses: Arc::new(Mutex::new(VecDeque::new())),
        silent: Arc::new(AtomicBool::new(false)),
        silent_send: Arc::new(AtomicBool::new(false)),
        send_gate: Arc::new(Semaphore::new(1)),
        send_leaves_missing: Arc::new(AtomicBool::new(false)),
        hold_invoice_headers: Arc::new(AtomicBool::new(false)),
        invoice_headers_gate: Arc::new(Notify::new()),
        invoice_always_unavailable: Arc::new(AtomicBool::new(false)),
        invoice_stream_drop: Arc::new(Notify::new()),
        invoice_subscriptions: Arc::new(AtomicUsize::new(0)),
        list_invoices_calls: Arc::new(AtomicUsize::new(0)),
        list_invoice_requests: Arc::new(Mutex::new(Vec::new())),
        list_page_barrier: Arc::new(Mutex::new(None)),
        add_invoice_responses: Arc::new(Mutex::new(VecDeque::new())),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let server_state = state.clone();
    tokio::spawn(async move {
        loop {
            let connection = tokio::select! {
                _ = task_cancel.cancelled() => break,
                connection = listener.accept() => connection.unwrap().0,
            };
            let _ = connection.set_nodelay(true);
            let state = server_state.clone();
            let cancel = task_cancel.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request| {
                    let state = state.clone();
                    async move { Ok::<_, Infallible>(state.serve(request).await) }
                });
                let builder = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
                tokio::select! {
                    _ = cancel.cancelled() => {},
                    _ = builder.serve_connection(TokioIo::new(connection), service) => {},
                }
            });
        }
    });

    let backend = build_test_backend(address, kv_store, payment_wait_timeout);
    (backend, state, cancel.drop_guard())
}

pub(super) async fn fixture_with_kv(
    kv_store: DynKVStore,
) -> (Lnd, MockLnd, tokio_util::sync::DropGuard) {
    fixture_with_kv_and_wait(kv_store, Duration::from_millis(50)).await
}

fn reload_test_backend(existing: &Lnd, kv_store: DynKVStore) -> Lnd {
    build_test_backend(
        existing._address.clone(),
        kv_store,
        existing.payment_wait_timeout,
    )
}

fn scripted_add_invoice_response(hash_byte: u8, add_index: u64) -> lnrpc::AddInvoiceResponse {
    let key = SecretKey::from_slice(&[7; 32]).unwrap();
    let bolt11 = InvoiceBuilder::new(Currency::Regtest)
        .description("new quote".to_owned())
        .payment_hash(sha256::Hash::from_byte_array([hash_byte; 32]))
        .payment_secret(PaymentSecret([hash_byte.wrapping_add(1); 32]))
        .amount_milli_satoshis(1_000)
        .duration_since_epoch(Duration::from_secs(unix_time()))
        .expiry_time(Duration::from_secs(3600))
        .min_final_cltv_expiry_delta(144)
        .build_signed(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &key))
        .unwrap();
    lnrpc::AddInvoiceResponse {
        r_hash: vec![hash_byte; 32],
        payment_request: bolt11.to_string(),
        add_index,
        payment_addr: vec![hash_byte.wrapping_add(1); 32],
    }
}

async fn fixture_sqlite() -> (
    Lnd,
    MockLnd,
    Arc<cdk_sqlite::MintSqliteDatabase>,
    tokio_util::sync::DropGuard,
) {
    let sqlite = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let (backend, state, server) = fixture_with_kv(Arc::clone(&sqlite) as _).await;
    (backend, state, sqlite, server)
}

pub(super) async fn fixture_with_wait(
    payment_wait_timeout: Duration,
) -> (Lnd, MockLnd, tokio_util::sync::DropGuard) {
    let kv_store: DynKVStore = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    fixture_with_kv_and_wait(kv_store, payment_wait_timeout).await
}

pub(super) async fn fixture() -> (Lnd, MockLnd, tokio_util::sync::DropGuard) {
    fixture_with_wait(Duration::from_millis(50)).await
}

pub(super) async fn next_event(events: &mut Pin<Box<dyn Stream<Item = Event> + Send>>) -> Event {
    tokio::time::timeout(Duration::from_secs(8), events.next())
        .await
        .expect("event without wallet polling")
        .expect("event stream alive")
}

pub(super) async fn expect_payment_received(
    events: &mut Pin<Box<dyn Stream<Item = Event> + Send>>,
    hash_byte: u8,
) {
    match next_event(events).await {
        Event::PaymentReceived(resp) => assert_eq!(resp.payment_id, hex::encode([hash_byte; 32])),
        other => panic!("expected PaymentReceived({hash_byte}), got {other:?}"),
    }
}

pub(super) async fn ack_next(events: &mut Pin<Box<dyn Stream<Item = Event> + Send>>) {
    assert!(
        futures::poll!(events.next()).is_pending(),
        "unexpected event or end of stream while acknowledging payment"
    );
}

pub(super) async fn assert_no_event(
    events: &mut Pin<Box<dyn Stream<Item = Event> + Send>>,
    wait: Duration,
    msg: &str,
) {
    assert!(
        tokio::time::timeout(wait, events.next()).await.is_err(),
        "{msg}"
    );
}

pub(super) async fn wait_until<F, Fut>(msg: &str, mut cond: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        while !cond().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect(msg);
}

pub(super) async fn wait_for_invoice_subscriber(state: &MockLnd) {
    wait_until("incoming stream subscribed", || async {
        state.invoices.receiver_count() > 0
    })
    .await;
}

pub(super) async fn read_kv_index(
    sqlite: &cdk_sqlite::MintSqliteDatabase,
    key: &str,
) -> Option<Vec<u8>> {
    sqlite
        .kv_read(LND_KV_PRIMARY_NAMESPACE, LND_KV_SECONDARY_NAMESPACE, key)
        .await
        .unwrap()
}

async fn write_kv_index(sqlite: &cdk_sqlite::MintSqliteDatabase, key: &str, value: &[u8]) {
    let mut tx = KVStore::begin_transaction(sqlite).await.unwrap();
    tx.kv_write(
        LND_KV_PRIMARY_NAMESPACE,
        LND_KV_SECONDARY_NAMESPACE,
        key,
        value,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn wait_for_kv_index(sqlite: &cdk_sqlite::MintSqliteDatabase, key: &str, expected: u64) {
    let msg = format!("waiting for {key} = {expected}");
    let bytes = encode_kv_u64(expected);
    wait_until(&msg, || async {
        read_kv_index(sqlite, key).await.as_ref() == Some(&bytes)
    })
    .await;
}

pub(super) fn settled_invoice(
    hash_byte: u8,
    add_index: u64,
    settle_index: u64,
    amt_paid_msat: i64,
) -> lnrpc::Invoice {
    lnrpc::Invoice {
        r_hash: vec![hash_byte; 32],
        add_index,
        settle_index,
        amt_paid_msat,
        state: lnrpc::invoice::InvoiceState::Settled as i32,
        ..Default::default()
    }
}

fn open_invoice(hash_byte: u8, add_index: u64) -> lnrpc::Invoice {
    lnrpc::Invoice {
        r_hash: vec![hash_byte; 32],
        add_index,
        settle_index: 0,
        state: lnrpc::invoice::InvoiceState::Open as i32,
        ..Default::default()
    }
}

#[tokio::test]
async fn cancel_stops_unpolled_incoming_stream_and_allows_resubscribe() {
    let (backend, state, _sqlite, _server) = fixture_sqlite().await;

    // Even if LND withholds SubscribeInvoices headers, wait_payment_event
    // must return promptly and cancellation must work without prior polling.
    state.hold_invoice_headers.store(true, Ordering::SeqCst);
    let mut events_1 = tokio::time::timeout(Duration::from_secs(2), backend.wait_payment_event())
        .await
        .expect("wait_payment_event should not block on SubscribeInvoices headers")
        .unwrap();
    assert!(backend.is_payment_event_stream_active());

    backend.cancel_payment_event_stream();
    assert!(!backend.is_payment_event_stream_active());
    assert!(
        tokio::time::timeout(Duration::from_secs(2), events_1.next())
            .await
            .expect("cancelled stream should end promptly")
            .is_none()
    );

    // Resubscribing after cancel must use a fresh cancellation token and
    // deliver incoming invoices once headers are released.
    state.hold_invoice_headers.store(false, Ordering::SeqCst);
    state.invoice_headers_gate.notify_waiters();
    let mut events_2 = backend.wait_payment_event().await.unwrap();
    assert!(backend.is_payment_event_stream_active());
    wait_for_invoice_subscriber(&state).await;

    let _ = state.invoices.send(settled_invoice(9, 1, 1, 4_000));
    expect_payment_received(&mut events_2, 9).await;

    drop(events_2);
    assert!(!backend.is_payment_event_stream_active());
}

#[tokio::test]
async fn cancelled_incoming_stream_replays_unacknowledged_settled_invoices() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;

    let inv_1 = settled_invoice(11, 10, 10, 5_000);
    let inv_2 = settled_invoice(22, 11, 11, 6_000);

    // Stream 1 starts at settle_index 0; wait for initial zero-settle startup
    // reconciliation (tip query + post-registration pass) before delivering
    // live inv_1 and cancelling BEFORE acking.
    let mut events_1 = backend.wait_payment_event().await.unwrap();
    wait_for_invoice_subscriber(&state).await;
    wait_until("initial startup reconciliation completed", || async {
        state.list_invoices_calls.load(Ordering::SeqCst) >= 2
    })
    .await;
    state.invoice_backlog.lock().await.push(inv_1.clone());
    let _ = state.invoices.send(inv_1);

    expect_payment_received(&mut events_1, 11).await;
    backend.cancel_payment_event_stream();
    drop(events_1);
    assert_eq!(
        read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY).await,
        None,
        "unacknowledged settled invoice must not advance persisted settle_index"
    );

    // Stream 2 replays unacked inv_1, checkpoints 10, and subscribes at 10 to receive inv_2.
    state.invoice_backlog.lock().await.push(inv_2);
    let mut events_2 = backend.wait_payment_event().await.unwrap();
    expect_payment_received(&mut events_2, 11).await;
    expect_payment_received(&mut events_2, 22).await;
    backend.cancel_payment_event_stream();
    drop(events_2);
    assert_eq!(
        read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY)
            .await
            .as_deref(),
        Some(b"10".as_slice())
    );

    // Stream 3 replays inv_2, acks it, and subscribes at settle_index 11 with add_index 0.
    let mut events_3 = backend.wait_payment_event().await.unwrap();
    expect_payment_received(&mut events_3, 22).await;
    ack_next(&mut events_3).await;

    wait_until("3 incoming subscriptions recorded", || async {
        state.invoice_sub_requests.lock().await.len() >= 3
    })
    .await;
    let sub_reqs = state.invoice_sub_requests.lock().await;
    assert!(
        sub_reqs.iter().all(|req| req.add_index == 0),
        "SubscribeInvoices must pass add_index = 0 to avoid out-of-order add-backlog replay"
    );
    assert_eq!(sub_reqs[0].settle_index, 0);
    assert_eq!(sub_reqs[1].settle_index, 10);
    assert_eq!(sub_reqs[2].settle_index, 11);
}

#[tokio::test]
async fn concurrent_incoming_subscribers_never_regress_or_replay_stale_settlements() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;
    let payment_hash = |id: u64| {
        let mut hash = [0u8; 32];
        hash[..8].copy_from_slice(&id.to_be_bytes());
        hash
    };
    let unique_settled = |id: u64| {
        let mut inv = settled_invoice(0, id, id, 5_000);
        inv.r_hash = payment_hash(id).to_vec();
        inv
    };

    let mut events_a = backend.wait_payment_event().await.unwrap();
    let mut events_b = backend.wait_payment_event().await.unwrap();
    wait_until("both subscribers attached", || async {
        state.invoices.receiver_count() >= 2
    })
    .await;

    // Broadcast >256 settlements (exceeding RECENT_ACKED_CAPACITY) while
    // leaving settle_index 2 genuinely unseen to verify out-of-order recovery.
    let _ = state.invoices.send(unique_settled(1));
    for i in 3..=265 {
        let _ = state.invoices.send(unique_settled(i));
    }

    for expected in std::iter::once(1u64).chain(3..=265) {
        match next_event(&mut events_b).await {
            Event::PaymentReceived(resp) => {
                assert_eq!(resp.payment_id, hex::encode(payment_hash(expected)));
            }
            other => panic!("expected PaymentReceived({expected}), got {other:?}"),
        }
    }
    ack_next(&mut events_b).await;
    wait_for_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, 265).await;

    // Slower subscriber A receives already-acked settle_index 1 and 3 (both
    // evicted from the 256-entry recent payment_id cache) and disconnects
    // before acking 3; it must neither regress settle_index, persist a stale
    // replay entry, nor replay 3 to subsequent subscribers.
    for expected in [1u64, 3] {
        match next_event(&mut events_a).await {
            Event::PaymentReceived(resp) => {
                assert_eq!(resp.payment_id, hex::encode(payment_hash(expected)));
            }
            other => panic!("expected stale PaymentReceived({expected}) on A, got {other:?}"),
        }
    }
    let _ = state.invoices.send(open_invoice(33, 270));
    drop(events_a);
    drop(events_b);

    let mut events_c = backend.wait_payment_event().await.unwrap();
    wait_for_invoice_subscriber(&state).await;
    assert_no_event(
        &mut events_c,
        Duration::from_millis(80),
        "already-acknowledged settle_index 3 must not be replayed to a new subscriber",
    )
    .await;
    assert!(
        sqlite
            .kv_list(
                LND_KV_PRIMARY_NAMESPACE,
                PENDING_REPLAY_KV_SECONDARY_NAMESPACE,
            )
            .await
            .unwrap()
            .is_empty(),
        "lagging subscriber must not persist a durable replay entry for an already-acked settlement"
    );
    assert_eq!(
        read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY)
            .await
            .as_deref(),
        Some(b"265".as_slice()),
        "slower subscriber and non-settled invoice must never regress persisted settle_index"
    );

    // Legitimate unseen lower settle_index 2 must still be persisted durably
    // and replayed if the subscriber disconnects before acknowledging it.
    let _ = state.invoices.send(unique_settled(2));
    match next_event(&mut events_c).await {
        Event::PaymentReceived(resp) => {
            assert_eq!(resp.payment_id, hex::encode(payment_hash(2)));
        }
        other => panic!("expected unseen out-of-order PaymentReceived(2), got {other:?}"),
    }
    assert_eq!(
        sqlite
            .kv_list(
                LND_KV_PRIMARY_NAMESPACE,
                PENDING_REPLAY_KV_SECONDARY_NAMESPACE,
            )
            .await
            .unwrap(),
        vec![hex::encode(payment_hash(2))],
        "unseen out-of-order settlement 2 must still be persisted durably before delivery"
    );
    drop(events_c);

    let mut events_d = backend.wait_payment_event().await.unwrap();
    match next_event(&mut events_d).await {
        Event::PaymentReceived(resp) => {
            assert_eq!(resp.payment_id, hex::encode(payment_hash(2)));
        }
        other => panic!("expected replayed out-of-order PaymentReceived(2), got {other:?}"),
    }
    ack_next(&mut events_d).await;
    wait_until("replayed settlement 2 removed after ack", || async {
        sqlite
            .kv_list(
                LND_KV_PRIMARY_NAMESPACE,
                PENDING_REPLAY_KV_SECONDARY_NAMESPACE,
            )
            .await
            .unwrap()
            .is_empty()
    })
    .await;
    assert_eq!(
        read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY)
            .await
            .as_deref(),
        Some(b"265".as_slice())
    );
}

#[tokio::test]
async fn failed_first_incoming_checkpoint_retains_cursor_across_reconnect() {
    let sqlite = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let fail_settle_once = Arc::new(AtomicBool::new(true));
    let kv_store: DynKVStore = Arc::new(HookKvStore {
        inner: Arc::clone(&sqlite),
        hook: KvWriteHook::FailKeyOnce {
            key: LAST_SETTLE_INDEX_KV_KEY,
            armed: Arc::clone(&fail_settle_once),
        },
    });
    let (backend, state, _server) = fixture_with_kv(kv_store).await;

    let mut events_1 = backend.wait_payment_event().await.unwrap();
    wait_for_invoice_subscriber(&state).await;
    wait_until("initial startup reconciliation completed", || async {
        state.list_invoices_calls.load(Ordering::SeqCst) >= 2
    })
    .await;

    let inv_1 = settled_invoice(41, 10, 10, 5_000);
    state.invoice_backlog.lock().await.push(inv_1.clone());
    let _ = state.invoices.send(inv_1);

    expect_payment_received(&mut events_1, 41).await;
    ack_next(&mut events_1).await;
    wait_until(
        "injected settle_index KV write failure observed",
        || async { !fail_settle_once.load(Ordering::SeqCst) },
    )
    .await;
    assert_eq!(read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY).await, None);

    backend.cancel_payment_event_stream();
    drop(events_1);

    state
        .invoice_backlog
        .lock()
        .await
        .push(settled_invoice(42, 11, 11, 6_000));

    let mut events_2 = backend.wait_payment_event().await.unwrap();
    expect_payment_received(&mut events_2, 42).await;
    let sub_reqs = state.invoice_sub_requests.lock().await;
    assert_eq!(sub_reqs[0].settle_index, 0);
    assert_eq!(sub_reqs[1].settle_index, 10);
    assert_eq!(
        read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY)
            .await
            .as_deref(),
        Some(b"10".as_slice())
    );
}

#[tokio::test]
async fn malformed_settled_invoice_does_not_advance_settle_cursor() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;

    let mut events_1 = backend.wait_payment_event().await.unwrap();
    wait_until("first incoming subscription", || async {
        state.invoice_subscriptions.load(Ordering::SeqCst) >= 1
    })
    .await;

    let _ = state.invoices.send(lnrpc::Invoice {
        r_hash: vec![1, 2, 3],
        add_index: 42,
        settle_index: 42,
        amt_paid_msat: 5_000,
        state: lnrpc::invoice::InvoiceState::Settled as i32,
        ..Default::default()
    });
    let _ = state.invoices.send(lnrpc::Invoice {
        r_hash: vec![43; 32],
        add_index: 43,
        settle_index: 43,
        amt_paid_msat: -1,
        state: lnrpc::invoice::InvoiceState::Settled as i32,
        ..Default::default()
    });
    let _ = state.invoices.send(lnrpc::Invoice {
        r_hash: vec![44; 32],
        add_index: 44,
        settle_index: 44,
        amt_paid_msat: -1,
        state: lnrpc::invoice::InvoiceState::Settled as i32,
        htlcs: vec![lnrpc::InvoiceHtlc {
            amt_msat: 5_000,
            state: lnrpc::InvoiceHtlcState::Settled as i32,
            ..Default::default()
        }],
        ..Default::default()
    });
    assert_no_event(
        &mut events_1,
        Duration::from_millis(100),
        "malformed settled invoices must not emit an event",
    )
    .await;

    backend.cancel_payment_event_stream();
    drop(events_1);

    let _events_2 = backend.wait_payment_event().await.unwrap();
    wait_until("second incoming subscription", || async {
        state.invoice_subscriptions.load(Ordering::SeqCst) >= 2
    })
    .await;

    let sub_reqs = state.invoice_sub_requests.lock().await;
    assert_eq!(sub_reqs[1].settle_index, 0);
    assert_eq!(read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY).await, None);
}

async fn blocked_checkpoint() -> (
    Lnd,
    Arc<cdk_sqlite::MintSqliteDatabase>,
    Arc<Notify>,
    Pin<Box<dyn Stream<Item = Event> + Send>>,
    tokio_util::sync::DropGuard,
) {
    let sqlite = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (backend, state, server) = fixture_with_kv(Arc::new(HookKvStore {
        inner: sqlite.clone(),
        hook: KvWriteHook::Barrier {
            key: Some(LAST_SETTLE_INDEX_KV_KEY),
            armed: Arc::new(AtomicBool::new(true)),
            entered: entered.clone(),
            release: release.clone(),
        },
    }))
    .await;
    let mut events = backend.wait_payment_event().await.unwrap();
    wait_for_invoice_subscriber(&state).await;
    state
        .invoices
        .send(settled_invoice(55, 7, 7, 9_000))
        .unwrap();
    expect_payment_received(&mut events, 55).await;
    ack_next(&mut events).await;
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("checkpoint write started");
    (backend, sqlite, release, events, server)
}

#[tokio::test]
async fn stop_waits_for_in_progress_incoming_checkpoint_before_returning() {
    let (backend, sqlite, release, _events, _server) = blocked_checkpoint().await;
    let clone = backend.clone();
    let mut first = backend.stop();
    let mut concurrent = clone.stop();
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut concurrent).is_pending());

    // Cancelling the first stop must leave the checkpoint visible to a retry.
    drop(first);
    let mut retry = backend.stop();
    assert!(futures::poll!(&mut retry).is_pending());
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::try_join!(concurrent, retry)
    })
    .await
    .expect("both stops should complete after checkpoint release")
    .unwrap();
    assert_eq!(
        read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY)
            .await
            .as_deref(),
        Some(b"7".as_slice())
    );
}

#[tokio::test]
async fn incoming_stream_reconnects_after_unavailable_and_mid_stream_error() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;

    // Initial SubscribeInvoices returns Unavailable; wait_payment_event must
    // still succeed and retry in the background until LND recovers.
    state
        .invoice_always_unavailable
        .store(true, Ordering::SeqCst);
    let mut events = backend.wait_payment_event().await.unwrap();
    wait_until("initial unavailable subscription retried", || async {
        state.invoice_subscriptions.load(Ordering::SeqCst) >= 2
    })
    .await;

    state
        .invoice_always_unavailable
        .store(false, Ordering::SeqCst);
    wait_for_invoice_subscriber(&state).await;

    let inv_1 = settled_invoice(61, 1, 10, 5_000);
    state.invoice_backlog.lock().await.push(inv_1.clone());
    let _ = state.invoices.send(inv_1);
    expect_payment_received(&mut events, 61).await;

    // Trigger ack so settle_index 10 is persisted, then drop the live stream
    // with a mid-stream Unavailable trailer while inv_2 settles during outage.
    ack_next(&mut events).await;
    wait_for_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, 10).await;

    let subs_before_drop = state.invoice_subscriptions.load(Ordering::SeqCst);
    state
        .invoice_backlog
        .lock()
        .await
        .push(settled_invoice(62, 2, 11, 6_000));
    state.invoice_stream_drop.notify_waiters();

    // The same wait_payment_event() stream must transparently reconnect at
    // settle_index 10 and deliver inv_2.
    expect_payment_received(&mut events, 62).await;
    assert!(
        state.invoice_subscriptions.load(Ordering::SeqCst) > subs_before_drop,
        "expected reconnect after mid-stream error"
    );
    let sub_reqs = state.invoice_sub_requests.lock().await;
    assert_eq!(sub_reqs.last().unwrap().settle_index, 10);
}

#[tokio::test]
async fn kv_write_monotonic_enforces_monotonicity_and_recovers_corrupt_value() {
    let sqlite = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let kv_store: DynKVStore = Arc::clone(&sqlite) as _;
    let write = |target: u64| {
        kv_write_monotonic(
            &kv_store,
            LND_KV_SECONDARY_NAMESPACE,
            LAST_SETTLE_INDEX_KV_KEY,
            target,
            parse_kv_u64,
            encode_kv_u64,
        )
    };

    // Absent key -> inserted.
    assert_eq!(write(10).await.unwrap(), 10);
    // Lower target -> returns existing higher value without regressing.
    assert_eq!(write(5).await.unwrap(), 10);
    assert_eq!(
        read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY)
            .await
            .as_deref(),
        Some(b"10".as_slice())
    );
    // Higher target -> advances.
    assert_eq!(write(25).await.unwrap(), 25);
    assert_eq!(
        read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY)
            .await
            .as_deref(),
        Some(b"25".as_slice())
    );

    // Corrupt stored bytes -> overwritten via CAS.
    write_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, b"not-a-number").await;
    assert_eq!(write(30).await.unwrap(), 30);
    assert_eq!(
        read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY)
            .await
            .as_deref(),
        Some(b"30".as_slice())
    );
}

#[tokio::test]
async fn empty_kv_reconnect_reconciles_settlements_without_scanning_pre_mint_history() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;

    // Pre-existing LND invoice from before CDK started must not be emitted.
    state
        .invoice_backlog
        .lock()
        .await
        .push(settled_invoice(50, 50, 50, 5_000));

    let mut events = backend.wait_payment_event().await.unwrap();
    wait_for_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY, 50).await;
    wait_for_invoice_subscriber(&state).await;

    // An open invoice created while connected must not advance bootstrap_add_index
    // past 50, so if it settles while disconnected it is still reconciled.
    let _ = state.invoices.send(open_invoice(51, 51));
    assert_no_event(
        &mut events,
        Duration::from_millis(80),
        "pre-mint invoice 50 and open invoice 51 must not be emitted",
    )
    .await;
    assert_eq!(read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY).await, None);
    assert_eq!(
        read_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY)
            .await
            .as_deref(),
        Some(b"50".as_slice())
    );

    // Drop the live stream while last_settle_index is still unset; invoice 51
    // (created before the drop) and invoice 52 settle out of add_index order.
    let inv_51_later_settle = settled_invoice(51, 51, 52, 2_000);
    let inv_52_earlier_settle = settled_invoice(52, 52, 51, 1_000);
    {
        let mut backlog = state.invoice_backlog.lock().await;
        backlog.push(inv_51_later_settle.clone());
        backlog.push(inv_52_earlier_settle);
    }
    state.invoice_stream_drop.notify_waiters();

    expect_payment_received(&mut events, 52).await;
    expect_payment_received(&mut events, 51).await;

    // Duplicate live notification for settle_index 52 must be deduplicated, and
    // polling for the next item acks settle_index 52.
    let _ = state.invoices.send(inv_51_later_settle);
    assert_no_event(
        &mut events,
        Duration::from_millis(100),
        "already-reconciled settle_index must be deduplicated on the live stream",
    )
    .await;
    wait_for_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, 52).await;
}

#[tokio::test]
async fn zero_settle_reconciliation_deduplicates_exact_settle_indices_not_below_max() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;
    write_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY, b"10").await;

    // Simulate pagination where invoice 11 was still Open on page 1 and settled
    // at settle_index 1 afterward, while invoice 12 on page 2 was already
    // settled at settle_index 2.
    let inv_11_live_lower = settled_invoice(81, 11, 1, 1_000);
    let inv_12_reconciled_higher = settled_invoice(82, 12, 2, 2_000);
    state
        .invoice_backlog
        .lock()
        .await
        .push(inv_12_reconciled_higher.clone());

    let mut events = backend.wait_payment_event().await.unwrap();
    wait_for_invoice_subscriber(&state).await;
    expect_payment_received(&mut events, 82).await;

    // Live notifications for duplicate settle_index 2 and missed settle_index 1
    // arrive; settle_index 2 must be skipped while settle_index 1 must still be
    // delivered.
    let _ = state.invoices.send(inv_12_reconciled_higher);
    let _ = state.invoices.send(inv_11_live_lower);

    expect_payment_received(&mut events, 81).await;
    assert_no_event(
        &mut events,
        Duration::from_millis(80),
        "duplicate settle_index 2 must be skipped",
    )
    .await;
}

#[tokio::test]
async fn upgrade_with_legacy_last_add_index_reconciles_missed_settlements() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;
    write_kv_index(&sqlite, LEGACY_LAST_ADD_INDEX_KV_KEY, b"10").await;

    // Invoices below (9), at (10), and above (11) the legacy last_add_index
    // settled while offline during an upgrade when last_settle_index was unset.
    {
        let mut backlog = state.invoice_backlog.lock().await;
        backlog.push(settled_invoice(89, 9, 1, 2_000));
        backlog.push(settled_invoice(90, 10, 2, 3_000));
        backlog.push(settled_invoice(91, 11, 3, 4_000));
    }

    let mut events = backend.wait_payment_event().await.unwrap();
    expect_payment_received(&mut events, 89).await;
    expect_payment_received(&mut events, 90).await;
    expect_payment_received(&mut events, 91).await;

    ack_next(&mut events).await;
    wait_for_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, 3).await;
    assert_eq!(
        read_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY)
            .await
            .as_deref(),
        Some(b"0".as_slice())
    );
}

#[tokio::test]
async fn out_of_order_lower_settle_index_replays_when_dropped_before_ack() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;
    write_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY, b"10").await;

    let inv_11_lower = settled_invoice(101, 11, 1, 1_000);
    let inv_12_higher = settled_invoice(102, 12, 2, 2_000);
    state
        .invoice_backlog
        .lock()
        .await
        .push(inv_12_higher.clone());

    let mut events_1 = backend.wait_payment_event().await.unwrap();
    wait_for_invoice_subscriber(&state).await;

    // Receive reconciled settlement 2, then deliver live settlement 1 (which
    // also acknowledges settlement 2 and persists high-water cursor 2).
    expect_payment_received(&mut events_1, 102).await;
    let _ = state.invoices.send(inv_11_lower);
    expect_payment_received(&mut events_1, 101).await;

    // Drop the stream BEFORE acknowledging settlement 1; settlement 2 is
    // already persisted, so LND will not replay settlement 1 on reconnect.
    wait_for_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, 2).await;
    drop(events_1);

    let mut events_2 = backend.wait_payment_event().await.unwrap();
    expect_payment_received(&mut events_2, 101).await;
    ack_next(&mut events_2).await;
    assert_eq!(
        read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY)
            .await
            .as_deref(),
        Some(b"2".as_slice()),
        "replaying and acking lower settle_index 1 must not regress persisted cursor 2"
    );
}

#[tokio::test]
async fn settlement_between_pass1_list_and_subscribe_registration_is_caught_by_pass2() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;
    write_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY, b"10").await;

    // Withhold SubscribeInvoices headers so Pass 1 ListInvoices completes
    // BEFORE SubscribeInvoices registers on LND.
    state.hold_invoice_headers.store(true, Ordering::SeqCst);

    let mut events = backend.wait_payment_event().await.unwrap();
    wait_until(
        "Pass 1 ListInvoices completed before subscribe registered",
        || async { state.list_invoices_calls.load(Ordering::SeqCst) >= 1 },
    )
    .await;
    assert_eq!(state.invoices.receiver_count(), 0);

    // An invoice settles after Pass 1 finished while SubscribeInvoices headers
    // remain withheld on an idle node; bounded follow-up polling must discover
    // and deliver invoice 11 without waiting for headers.
    state
        .invoice_backlog
        .lock()
        .await
        .push(settled_invoice(111, 11, 1, 7_000));

    expect_payment_received(&mut events, 111).await;
    assert_eq!(state.invoices.receiver_count(), 0);
    assert!(state.list_invoices_calls.load(Ordering::SeqCst) >= 2);
}

fn test_incoming_bolt11_options() -> IncomingPaymentOptions {
    IncomingPaymentOptions::Bolt11(Bolt11IncomingPaymentOptions {
        description: Some("new quote".to_owned()),
        amount: Amount::new(1_000, CurrencyUnit::Msat),
        unix_expiry: None,
    })
}

#[tokio::test]
async fn invoice_creation_before_first_subscribe_does_not_override_legacy_last_add_index() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;
    write_kv_index(&sqlite, LEGACY_LAST_ADD_INDEX_KV_KEY, b"10").await;

    // Invoices at (10) and above (11) the legacy last_add_index settled while
    // offline during upgrade.
    {
        let mut backlog = state.invoice_backlog.lock().await;
        backlog.push(settled_invoice(120, 10, 1, 3_000));
        backlog.push(settled_invoice(121, 11, 2, 5_000));
    }

    // Before wait_payment_event() subscribes, create_incoming_payment_request()
    // persists the legacy upgrade floor (0) BEFORE calling AddInvoice.
    state
        .add_invoice_responses
        .lock()
        .await
        .push_back(scripted_add_invoice_response(122, 12));

    backend
        .create_incoming_payment_request(test_incoming_bolt11_options())
        .await
        .unwrap();
    assert_eq!(
        read_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY)
            .await
            .as_deref(),
        Some(b"0".as_slice())
    );

    // First subscription reconciles missed invoices at and above legacy_add.
    let mut events = backend.wait_payment_event().await.unwrap();
    expect_payment_received(&mut events, 120).await;
    expect_payment_received(&mut events, 121).await;
    assert_eq!(
        read_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY)
            .await
            .as_deref(),
        Some(b"0".as_slice())
    );
}

#[tokio::test]
async fn out_of_order_lower_settle_index_survives_process_restart_after_higher_cursor_persisted() {
    const LOWER_PAYMENT_ID: &str = concat!(
        "97979797", "97979797", "97979797", "97979797", "97979797", "97979797", "97979797",
        "97979797"
    );
    let sqlite = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let fail_replay_once = Arc::new(AtomicBool::new(true));
    let kv_store: DynKVStore = Arc::new(HookKvStore {
        inner: Arc::clone(&sqlite),
        hook: KvWriteHook::FailKeyOnce {
            key: LOWER_PAYMENT_ID,
            armed: Arc::clone(&fail_replay_once),
        },
    });
    let (backend_1, state, _server) = fixture_with_kv(kv_store).await;
    write_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY, b"10").await;

    let inv_11_lower = settled_invoice(151, 11, 1, 1_000);
    let inv_12_higher = settled_invoice(152, 12, 2, 2_000);
    state
        .invoice_backlog
        .lock()
        .await
        .push(inv_12_higher.clone());

    let mut events_1 = backend_1.wait_payment_event().await.unwrap();
    wait_for_invoice_subscriber(&state).await;

    // Reconciled settlement 2 is delivered and acknowledged when live
    // settlement 1 arrives, persisting last_settle_index = 2 in SQLite.
    expect_payment_received(&mut events_1, 152).await;
    let _ = state.invoices.send(inv_11_lower);
    expect_payment_received(&mut events_1, 151).await;
    assert!(
        !fail_replay_once.load(Ordering::SeqCst),
        "injected durable replay failure must be retried before delivery"
    );

    wait_for_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, 2).await;
    let replay_keys = sqlite
        .kv_list(
            LND_KV_PRIMARY_NAMESPACE,
            PENDING_REPLAY_KV_SECONDARY_NAMESPACE,
        )
        .await
        .unwrap();
    assert_eq!(
        replay_keys,
        vec![LOWER_PAYMENT_ID.to_owned()],
        "out-of-order unacked settlement below persisted cursor must be stored durably"
    );

    // Simulate a full process crash: drop both the stream and the Lnd instance
    // before settlement 1 is acknowledged, then reload a brand-new Lnd from
    // the same SQLite database.
    drop(events_1);
    let backend_2 = reload_test_backend(&backend_1, Arc::clone(&sqlite) as _);
    drop(backend_1);

    let mut events_2 = backend_2.wait_payment_event().await.unwrap();
    expect_payment_received(&mut events_2, 151).await;
    ack_next(&mut events_2).await;

    wait_until("durable replay entry removed after ack", || async {
        sqlite
            .kv_list(
                LND_KV_PRIMARY_NAMESPACE,
                PENDING_REPLAY_KV_SECONDARY_NAMESPACE,
            )
            .await
            .unwrap()
            .is_empty()
    })
    .await;
    assert_eq!(
        read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY)
            .await
            .as_deref(),
        Some(b"2".as_slice()),
        "replaying lower settle_index 1 after restart must not regress cursor 2"
    );

    // A subsequent restart must not duplicate the already-acknowledged replay.
    drop(events_2);
    let backend_3 = reload_test_backend(&backend_2, Arc::clone(&sqlite) as _);
    drop(backend_2);

    let mut events_3 = backend_3.wait_payment_event().await.unwrap();
    assert_no_event(
        &mut events_3,
        Duration::from_millis(80),
        "acknowledged durable replay entry must not reappear after another restart",
    )
    .await;
}

const OUT_OF_ORDER_LOWER_PAYMENT_ID: &str = concat!(
    "99999999", "99999999", "99999999", "99999999", "99999999", "99999999", "99999999", "99999999"
);

/// Drive an out-of-order settlement (settle_index 1 after acknowledged
/// settle_index 2) into the durable replay KV write and wait until `entered`
/// fires.
async fn setup_out_of_order_replay_write(
    hook: KvWriteHook,
    entered: &Notify,
) -> (
    Arc<cdk_sqlite::MintSqliteDatabase>,
    Lnd,
    tokio::task::JoinHandle<Option<Event>>,
    tokio_util::sync::DropGuard,
) {
    let sqlite = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    write_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY, b"10").await;
    let kv_store: DynKVStore = Arc::new(HookKvStore {
        inner: Arc::clone(&sqlite),
        hook,
    });
    let (backend, state, server) = fixture_with_kv(kv_store).await;

    let inv_lower = settled_invoice(153, 11, 1, 1_000);
    let inv_higher = settled_invoice(154, 12, 2, 2_000);
    state.invoice_backlog.lock().await.push(inv_higher);

    let mut events = backend.wait_payment_event().await.unwrap();
    wait_for_invoice_subscriber(&state).await;
    expect_payment_received(&mut events, 154).await;
    let _ = state.invoices.send(inv_lower);

    // Polling again acknowledges settlement 2 and drives settlement 1 into the
    // hooked durable-replay write without delivering settlement 1 yet.
    let next_event = tokio::spawn(async move { events.next().await });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("out-of-order replay write should trigger KV hook");

    (sqlite, backend, next_event, server)
}

#[tokio::test]
async fn stop_waits_for_out_of_order_replay_to_become_durable() {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (sqlite, backend_1, next_event, _server) = setup_out_of_order_replay_write(
        KvWriteHook::Barrier {
            key: Some(OUT_OF_ORDER_LOWER_PAYMENT_ID),
            armed: Arc::new(AtomicBool::new(true)),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        },
        &entered,
    )
    .await;

    let stopping = backend_1.clone();
    let mut stop_task = tokio::spawn(async move { stopping.stop().await });
    assert!(
        tokio::time::timeout(Duration::from_millis(80), &mut stop_task)
            .await
            .is_err(),
        "stop must wait until the required replay row is durable"
    );

    release.notify_waiters();
    stop_task
        .await
        .expect("stop task should not panic")
        .expect("stop should finish after persistence completes");
    assert!(
        next_event
            .await
            .expect("event task should not panic")
            .is_none(),
        "cancelled stream must end without delivering the blocked item"
    );
    assert_eq!(
        sqlite
            .kv_list(
                LND_KV_PRIMARY_NAMESPACE,
                PENDING_REPLAY_KV_SECONDARY_NAMESPACE,
            )
            .await
            .unwrap(),
        vec![OUT_OF_ORDER_LOWER_PAYMENT_ID.to_owned()]
    );

    let backend_2 = reload_test_backend(&backend_1, Arc::clone(&sqlite) as _);
    drop(backend_1);
    let mut replayed = backend_2.wait_payment_event().await.unwrap();
    expect_payment_received(&mut replayed, 153).await;
}

#[tokio::test]
async fn stop_does_not_hang_when_out_of_order_replay_write_keeps_failing() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let (_sqlite, backend_1, next_event, _server) = setup_out_of_order_replay_write(
        KvWriteHook::FailKeyAlways {
            key: OUT_OF_ORDER_LOWER_PAYMENT_ID,
            attempts: Arc::clone(&attempts),
            entered: Arc::clone(&entered),
        },
        &entered,
    )
    .await;

    let stop_result = tokio::time::timeout(Duration::from_secs(2), backend_1.stop())
        .await
        .expect("stop must not hang on persistently failing replay KV writes");
    assert!(
        stop_result.is_err(),
        "stop must report an error when out-of-order replay persistence failed"
    );
    assert!(
        next_event
            .await
            .expect("event task should not panic")
            .is_none(),
        "cancelled stream must end without delivering unpersisted out-of-order item"
    );

    let attempts_after_stop = attempts.load(Ordering::SeqCst);
    assert!(attempts_after_stop >= 1);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        attempts_after_stop,
        "stopped incoming task must not keep retrying failing KV writes"
    );
}

#[tokio::test]
async fn stop_bounds_wait_when_out_of_order_replay_write_stalls() {
    let entered = Arc::new(Notify::new());
    let (sqlite, backend_1, next_event, _server) = setup_out_of_order_replay_write(
        KvWriteHook::Barrier {
            key: Some(OUT_OF_ORDER_LOWER_PAYMENT_ID),
            armed: Arc::new(AtomicBool::new(true)),
            entered: Arc::clone(&entered),
            release: Arc::new(Notify::new()),
        },
        &entered,
    )
    .await;

    let stop_result = tokio::time::timeout(Duration::from_secs(2), backend_1.stop())
        .await
        .expect("stop must bound waiting on a stalled replay KV write");
    assert!(
        stop_result.is_err(),
        "stop must report an error when out-of-order replay persistence timed out"
    );
    assert!(
        next_event
            .await
            .expect("event task should not panic")
            .is_none(),
        "cancelled stream must end without delivering stalled out-of-order item"
    );
    assert!(
        sqlite
            .kv_list(
                LND_KV_PRIMARY_NAMESPACE,
                PENDING_REPLAY_KV_SECONDARY_NAMESPACE,
            )
            .await
            .unwrap()
            .is_empty(),
        "stalled write must be dropped after shutdown timeout"
    );

    // In-process reconnect on the same backend retains the unacked item and
    // persists/delivers it once KV is healthy again.
    let mut replayed = backend_1.wait_payment_event().await.unwrap();
    expect_payment_received(&mut replayed, 153).await;
}

#[tokio::test]
async fn invoice_creation_persists_bootstrap_floor_before_add_invoice_and_fails_on_kv_error() {
    let sqlite = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let fail_bootstrap_once = Arc::new(AtomicBool::new(true));
    let kv_store: DynKVStore = Arc::new(HookKvStore {
        inner: Arc::clone(&sqlite),
        hook: KvWriteHook::FailKeyOnce {
            key: BOOTSTRAP_ADD_INDEX_KV_KEY,
            armed: Arc::clone(&fail_bootstrap_once),
        },
    });
    let (backend_1, state, _server) = fixture_with_kv(kv_store).await;

    // Pre-existing LND invoice at add_index 50 before CDK started.
    state
        .invoice_backlog
        .lock()
        .await
        .push(settled_invoice(170, 50, 50, 5_000));
    state
        .add_invoice_responses
        .lock()
        .await
        .push_back(scripted_add_invoice_response(171, 51));

    // When persisting bootstrap_add_index fails, create_incoming_payment_request
    // must fail BEFORE calling AddInvoice (leaving add_invoice_responses intact).
    let err = backend_1
        .create_incoming_payment_request(test_incoming_bolt11_options())
        .await;
    assert!(
        err.is_err(),
        "invoice creation must fail when bootstrap floor cannot be persisted"
    );
    assert_eq!(
        state.add_invoice_responses.lock().await.len(),
        1,
        "AddInvoice must not be called when pre-creation bootstrap floor persistence fails"
    );
    assert_eq!(
        read_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY).await,
        None
    );

    // Retry once KV recovers: bootstrap_add_index = 50 is persisted BEFORE
    // AddInvoice returns invoice 51.
    backend_1
        .create_incoming_payment_request(test_incoming_bolt11_options())
        .await
        .unwrap();
    assert_eq!(
        read_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY)
            .await
            .as_deref(),
        Some(b"50".as_slice())
    );

    // Invoice 51 settles while streaming is unavailable, and the process
    // restarts with a completely fresh Lnd instance sharing only SQLite.
    state
        .invoice_backlog
        .lock()
        .await
        .push(settled_invoice(171, 51, 51, 1_000));
    let backend_2 = reload_test_backend(&backend_1, Arc::clone(&sqlite) as _);
    drop(backend_1);

    let mut events = backend_2.wait_payment_event().await.unwrap();
    expect_payment_received(&mut events, 171).await;
    ack_next(&mut events).await;
    wait_for_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, 51).await;
}

#[tokio::test]
async fn disconnect_during_paginated_final_reconciliation_does_not_skip_page1_settlement() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;
    write_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY, b"10").await;

    // Page 1 (LIST_INVOICES_PAGE_SIZE == 2 in tests) contains open invoices 11
    // and 12; page 2 contains settled invoice 13 (settle_index 2).
    {
        let mut backlog = state.invoice_backlog.lock().await;
        backlog.push(open_invoice(141, 11));
        backlog.push(open_invoice(142, 12));
        backlog.push(settled_invoice(143, 13, 2, 2_000));
    }

    let page1_entered = Arc::new(Notify::new());
    let page1_release = Arc::new(Notify::new());
    *state.list_page_barrier.lock().await =
        Some((10, Arc::clone(&page1_entered), Arc::clone(&page1_release)));

    let mut events = backend.wait_payment_event().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), page1_entered.notified())
        .await
        .expect("reconciliation scan should enter page 1 barrier");
    wait_for_invoice_subscriber(&state).await;

    // Disconnect SubscribeInvoices and settle page-1 invoice 11 at settle_index
    // 1 BEFORE page 2 is fetched (so live stream never delivers settlement 1).
    state.invoice_stream_drop.notify_waiters();
    state.invoice_backlog.lock().await[0] = settled_invoice(141, 11, 1, 1_000);
    page1_release.notify_one();

    // Confirmation recheck must discover settlement 1 before committing
    // settle_index 2, delivering both in ascending settle_index order.
    expect_payment_received(&mut events, 141).await;
    expect_payment_received(&mut events, 143).await;

    ack_next(&mut events).await;
    wait_for_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, 2).await;
}

#[tokio::test]
async fn fresh_startup_settlement_between_tip_query_and_subscribe_is_reconciled() {
    let sqlite = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let armed = Arc::new(AtomicBool::new(true));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let barrier_kv: DynKVStore = Arc::new(HookKvStore {
        inner: Arc::clone(&sqlite),
        hook: KvWriteHook::Barrier {
            key: Some(BOOTSTRAP_ADD_INDEX_KV_KEY),
            armed: Arc::clone(&armed),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        },
    });

    let (backend, state, _server) = fixture_with_kv(barrier_kv).await;
    state
        .invoice_backlog
        .lock()
        .await
        .push(settled_invoice(50, 50, 50, 5_000));
    // Hold SubscribeInvoices headers until after the tip query has returned so
    // an invoice can settle between list_latest_add_index and stream registration.
    state.hold_invoice_headers.store(true, Ordering::SeqCst);

    let mut events = backend.wait_payment_event().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("bootstrap_add_index persist should enter KV barrier after tip query");

    // Invoice 51 settles AFTER list_latest_add_index returned tip 50 and BEFORE
    // SubscribeInvoices(0, 0) finishes registering.
    state
        .invoice_backlog
        .lock()
        .await
        .push(settled_invoice(51, 51, 51, 2_000));

    // Allow SubscribeInvoices to register and return headers BEFORE releasing
    // the KV barrier so `sub_task.is_finished()` is already true while
    // `need_pass1` is false.
    state.hold_invoice_headers.store(false, Ordering::SeqCst);
    state.invoice_headers_gate.notify_waiters();
    wait_for_invoice_subscriber(&state).await;
    tokio::task::yield_now().await;

    release.notify_one();

    expect_payment_received(&mut events, 51).await;
    ack_next(&mut events).await;
    wait_for_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, 51).await;
}

#[tokio::test]
async fn reconciliation_credits_only_settled_htlc_amount() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;
    write_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY, b"10").await;

    // Invoice 11 reports SETTLED with only an ACCEPTED HTLC (unfinalized);
    // invoice 12 reports SETTLED with 3_000 msat settled + 4_000 msat accepted.
    let mut unfinalized = settled_invoice(161, 11, 1, 5_000);
    unfinalized.htlcs.push(lnrpc::InvoiceHtlc {
        amt_msat: 5_000,
        state: lnrpc::InvoiceHtlcState::Accepted as i32,
        ..Default::default()
    });
    let mut partial_htlc_settled = settled_invoice(162, 12, 2, 7_000);
    partial_htlc_settled.htlcs = vec![
        lnrpc::InvoiceHtlc {
            amt_msat: 3_000,
            state: lnrpc::InvoiceHtlcState::Settled as i32,
            ..Default::default()
        },
        lnrpc::InvoiceHtlc {
            amt_msat: 4_000,
            state: lnrpc::InvoiceHtlcState::Accepted as i32,
            ..Default::default()
        },
    ];
    {
        let mut backlog = state.invoice_backlog.lock().await;
        backlog.push(unfinalized);
        backlog.push(partial_htlc_settled);
    }

    let mut events = backend.wait_payment_event().await.unwrap();
    let event = next_event(&mut events).await;
    match event {
        Event::PaymentReceived(resp) => {
            assert_eq!(
                resp.payment_identifier,
                PaymentIdentifier::PaymentHash([162; 32])
            );
            assert_eq!(resp.payment_amount, Amount::new(3_000, CurrencyUnit::Msat));
        }
        other => panic!("expected PaymentReceived for 162, got {other:?}"),
    }
    ack_next(&mut events).await;
    wait_for_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, 2).await;
}

#[tokio::test]
async fn stop_cancels_stalled_startup_replay_read_without_hanging() {
    let sqlite = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let entered = Arc::new(Notify::new());
    let stalled_kv: DynKVStore = Arc::new(HookKvStore {
        inner: Arc::clone(&sqlite),
        hook: KvWriteHook::Barrier {
            key: Some(PENDING_REPLAY_KV_SECONDARY_NAMESPACE),
            armed: Arc::new(AtomicBool::new(true)),
            entered: Arc::clone(&entered),
            release: Arc::new(Notify::new()),
        },
    });
    let (backend, _state, _server) = fixture_with_kv(stalled_kv).await;

    let _events = backend.wait_payment_event().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("drain_unacked should enter stalled kv_list barrier");

    tokio::time::timeout(Duration::from_secs(1), backend.stop())
        .await
        .expect("stop must cancel stalled startup replay read promptly")
        .expect("cancelling read during stop should succeed");
}

#[tokio::test]
async fn stop_bounds_wait_when_settle_checkpoint_write_stalls() {
    let (backend, _sqlite, _release, _events, _server) = blocked_checkpoint().await;
    tokio::time::timeout(Duration::from_secs(2), backend.stop())
        .await
        .expect("stop must bound waiting on a stalled settle checkpoint write")
        .expect("best-effort cursor timeout during stop should still terminate cleanly");
}

#[tokio::test]
async fn reconciliation_halves_page_size_when_batch_exceeds_tonic_decode_limit() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;
    write_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY, b"10").await;

    // Two invoices of ~2.5 MiB each exceed Tonic's default 4 MiB decode limit
    // when returned in one page (LIST_INVOICES_PAGE_SIZE == 2 in tests), while
    // each invoice fits individually once pagination halves page_size to 1.
    let large_memo = "x".repeat(2_500_000);
    let mut inv_11 = settled_invoice(181, 11, 1, 2_000);
    inv_11.memo = large_memo.clone();
    let mut inv_12 = settled_invoice(182, 12, 2, 3_000);
    inv_12.memo = large_memo;
    {
        let mut backlog = state.invoice_backlog.lock().await;
        backlog.push(inv_11);
        backlog.push(inv_12);
    }

    let mut events = backend.wait_payment_event().await.unwrap();
    expect_payment_received(&mut events, 181).await;
    expect_payment_received(&mut events, 182).await;
    ack_next(&mut events).await;
    wait_for_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, 2).await;
}

#[tokio::test]
async fn stop_reports_replay_error_after_prior_cancel_finishes_task() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let (_sqlite, backend_1, next_event, _server) = setup_out_of_order_replay_write(
        KvWriteHook::FailKeyAlways {
            key: OUT_OF_ORDER_LOWER_PAYMENT_ID,
            attempts: Arc::clone(&attempts),
            entered: Arc::clone(&entered),
        },
        &entered,
    )
    .await;

    // Mimic Mint::stop(): cancel_payment_event_stream() runs BEFORE stop(), so
    // the incoming task fails and finishes before stop() is invoked.
    backend_1.cancel_payment_event_stream();
    assert!(
        next_event
            .await
            .expect("event task should not panic")
            .is_none(),
        "cancelled stream must end"
    );
    wait_until(
        "incoming task finished with error before stop()",
        || async {
            backend_1
                .lock_event_streams()
                .incoming_tasks
                .iter()
                .all(|h| h.is_finished())
        },
    )
    .await;

    let stop_result = tokio::time::timeout(Duration::from_secs(2), backend_1.stop())
        .await
        .expect("stop must return promptly");
    assert!(
        stop_result.is_err(),
        "stop() must preserve and report a replay error from a task that finished after cancel"
    );
}

#[tokio::test]
async fn withheld_headers_idle_polls_skip_settled_suffix_after_earlier_open_invoice() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;
    write_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY, b"10").await;

    // Earlier open invoice 11 followed by a multi-page settled suffix (12..16).
    {
        let mut backlog = state.invoice_backlog.lock().await;
        backlog.push(open_invoice(196, 11));
        backlog.push(settled_invoice(197, 12, 1, 1_000));
        backlog.push(settled_invoice(198, 13, 2, 2_000));
        backlog.push(settled_invoice(199, 14, 3, 3_000));
        backlog.push(settled_invoice(200, 15, 4, 4_000));
        backlog.push(settled_invoice(201, 16, 5, 5_000));
    }
    state.hold_invoice_headers.store(true, Ordering::SeqCst);

    let mut events = backend.wait_payment_event().await.unwrap();
    for hash_byte in [197u8, 198, 199, 200, 201] {
        expect_payment_received(&mut events, hash_byte).await;
    }
    ack_next(&mut events).await;

    let calls_after_initial = state.list_invoice_requests.lock().await.len();
    wait_until("at least two idle follow-up poll cycles ran", || async {
        state.list_invoice_requests.lock().await.len() >= calls_after_initial + 4
    })
    .await;

    {
        let requests = state.list_invoice_requests.lock().await;
        let idle = &requests[calls_after_initial..];
        assert!(
            idle.contains(&(10, 1, 1)),
            "expected a bounded poll of invoice 11"
        );
        assert!(
            idle.iter().any(|&(offset, _, _)| offset == 16),
            "expected a poll above the tip"
        );
        assert!(
            idle.iter()
                .all(|request| matches!(request, (10, 1, 1) | (16, _, 0))),
            "idle polls should skip the settled suffix, got {idle:?}"
        );
    }

    // Once open invoice 11 settles, it is discovered and delivered while idle.
    state.invoice_backlog.lock().await[0] = settled_invoice(196, 11, 6, 6_000);
    expect_payment_received(&mut events, 196).await;
    ack_next(&mut events).await;

    let calls_after_open_settled = state.list_invoice_requests.lock().await.len();
    wait_until(
        "idle polls advance to tip 16 once open invoice settles",
        || async { state.list_invoice_requests.lock().await.len() >= calls_after_open_settled + 2 },
    )
    .await;
    {
        let requests = state.list_invoice_requests.lock().await;
        assert!(
            requests[calls_after_open_settled..]
                .iter()
                .all(|&(offset, _, _)| offset == 16),
            "after invoice 11 settles, idle polls should query only tip 16, got {requests:?}"
        );
    }
    assert_eq!(read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY).await, None);

    // Discover new invoices above the tip, but defer persistence until registration.
    state
        .invoice_backlog
        .lock()
        .await
        .push(settled_invoice(202, 17, 7, 7_000));
    expect_payment_received(&mut events, 202).await;
    ack_next(&mut events).await;
    assert_eq!(read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY).await, None);
    state.hold_invoice_headers.store(false, Ordering::SeqCst);
    state.invoice_headers_gate.notify_one();
    wait_for_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, 7).await;
}

#[tokio::test]
async fn stop_does_not_discard_error_from_subscription_started_after_snapshot() {
    let sqlite = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let checkpoint_entered = Arc::new(Notify::new());
    let checkpoint_release = Arc::new(Notify::new());
    let replay_failed = Arc::new(Notify::new());
    let kv: DynKVStore = Arc::new(HookKvStore {
        inner: sqlite,
        hook: KvWriteHook::HoldCheckpointAndFailReplay {
            entered: checkpoint_entered.clone(),
            release: checkpoint_release.clone(),
            replay_failed: replay_failed.clone(),
        },
    });

    let (backend, state, _server) = fixture_with_kv(kv).await;
    let mut events_1 = backend.wait_payment_event().await.unwrap();
    wait_for_invoice_subscriber(&state).await;
    wait_until("initial startup reconciliation completed", || async {
        state.list_invoices_calls.load(Ordering::SeqCst) >= 2
    })
    .await;

    // Hold stop_1 on stream 1's checkpoint write for settle_index 2.
    let _ = state.invoices.send(settled_invoice(154, 12, 2, 2_000));
    expect_payment_received(&mut events_1, 154).await;
    ack_next(&mut events_1).await;
    tokio::time::timeout(Duration::from_secs(2), checkpoint_entered.notified())
        .await
        .expect("stream 1 checkpoint should enter barrier");

    let mut stop_1 = backend.stop();
    assert!(futures::poll!(&mut stop_1).is_pending());

    // Start stream 2 AFTER stop_1 snapshotted handles; trigger a failing
    // out-of-order replay write (settle_index 1 <= high_water 2) and cancel
    // stream 2 so it finishes with Err BEFORE stop_1 releases.
    let events_2 = backend.wait_payment_event().await.unwrap();
    wait_until("stream 2 subscribed to invoices", || async {
        state.invoice_subscriptions.load(Ordering::SeqCst) >= 2
    })
    .await;
    let _ = state.invoices.send(settled_invoice(153, 11, 1, 1_000));
    tokio::time::timeout(Duration::from_secs(2), replay_failed.notified())
        .await
        .expect("stream 2 replay write should fail");
    drop(events_2);
    wait_until("stream 2 task finished with error", || async {
        backend
            .lock_event_streams()
            .incoming_tasks
            .iter()
            .any(|h| h.is_finished() && !h.is_finished_ok())
    })
    .await;

    // Release stop_1: stop_1 succeeds for stream 1, and MUST NOT discard
    // stream 2's failed handle; stop_2 must report stream 2's error.
    checkpoint_release.notify_waiters();
    stop_1.await.expect("stop_1 joined only clean stream 1");

    let stop_2 = tokio::time::timeout(Duration::from_secs(2), backend.stop())
        .await
        .expect("stop_2 must return promptly");
    assert!(
        stop_2.is_err(),
        "stop_2 must report stream 2's replay write error that finished during stop_1"
    );
}

#[tokio::test]
async fn failed_zero_settle_subscriptions_do_not_redeliver_large_backlog_and_allow_lower_unseen_index(
) {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;
    write_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY, b"0").await;

    // Exceed the 256-entry recent payment cache, leaving two gaps below the backlog.
    let payment_hash = |id: u64| {
        let mut hash = [0; 32];
        hash[..8].copy_from_slice(&id.to_be_bytes());
        hash
    };
    {
        let mut backlog = state.invoice_backlog.lock().await;
        backlog.extend([open_invoice(1, 1), open_invoice(2, 2)]);
        for i in 3..=259 {
            let mut invoice = settled_invoice(0, i, i, 1_000);
            invoice.r_hash = payment_hash(i).to_vec();
            backlog.push(invoice);
        }
    }
    state
        .invoice_always_unavailable
        .store(true, Ordering::SeqCst);

    let mut events = backend.wait_payment_event().await.unwrap();
    for i in 3..=259 {
        match next_event(&mut events).await {
            Event::PaymentReceived(resp) => {
                assert_eq!(resp.payment_id, hex::encode(payment_hash(i)));
            }
            other => panic!("expected PaymentReceived for {i}, got {other:?}"),
        }
    }
    ack_next(&mut events).await;

    // Wait through multiple failed SubscribeInvoices reconnect attempts and
    // confirm none of the 257 already-acknowledged settlements are redelivered.
    wait_until("multiple failed SubscribeInvoices attempts ran", || async {
        state.invoice_subscriptions.load(Ordering::SeqCst) >= 3
    })
    .await;
    assert_no_event(
        &mut events,
        Duration::from_millis(120),
        "acknowledged large bootstrap backlog must not be redelivered across failed reconnects",
    )
    .await;
    assert_eq!(
        read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY).await,
        None,
        "cursor must remain uncommitted while SubscribeInvoices is unavailable"
    );

    // One missing settlement appears during the outage, another on recovery.
    state.invoice_backlog.lock().await[1] = settled_invoice(2, 2, 2, 2_000);
    match next_event(&mut events).await {
        Event::PaymentReceived(resp) => {
            assert_eq!(resp.payment_id, hex::encode([2; 32]));
            assert_eq!(resp.payment_amount, Amount::new(2_000, CurrencyUnit::Msat));
        }
        other => panic!("expected unseen lower settlement 2, got {other:?}"),
    }
    state.invoice_backlog.lock().await[0] = settled_invoice(1, 1, 1, 1_000);
    state
        .invoice_always_unavailable
        .store(false, Ordering::SeqCst);
    expect_payment_received(&mut events, 1).await;
    ack_next(&mut events).await;
    wait_for_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, 259).await;
    assert_no_event(
        &mut events,
        Duration::from_millis(120),
        "recovery must not redeliver already-acknowledged bootstrap settlements",
    )
    .await;
}

#[tokio::test]
async fn zero_value_settled_invoice_without_htlcs_is_ignored_and_does_not_advance_cursor() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;
    write_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY, b"0").await;

    // Zero-value settled invoice without HTLC records present during initial
    // bootstrap reconciliation must neither emit an event nor advance the cursor.
    let zero_reconciled = settled_invoice(210, 1, 1, 0);
    state
        .invoice_backlog
        .lock()
        .await
        .push(zero_reconciled.clone());

    let mut events = backend.wait_payment_event().await.unwrap();
    wait_for_invoice_subscriber(&state).await;
    assert_no_event(
        &mut events,
        Duration::from_millis(100),
        "reconciled zero-value settled invoice must not emit a payment event",
    )
    .await;
    assert_eq!(
        read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY).await,
        None,
        "reconciled zero-value settled invoice must not persist last_settle_index"
    );

    // Direct status lookup must also ignore the zero-value settled invoice.
    let lookup_id = PaymentIdentifier::PaymentHash([210; 32]);
    let status = backend
        .check_incoming_payment_status(&lookup_id)
        .await
        .unwrap();
    assert!(
        status.is_empty(),
        "check_incoming_payment_status must ignore zero-value settled invoices"
    );

    // A live zero-value settled invoice without HTLC records must also be
    // ignored without advancing last_settle_index.
    let zero_live = settled_invoice(211, 2, 2, 0);
    let _ = state.invoices.send(zero_live);
    assert_no_event(
        &mut events,
        Duration::from_millis(100),
        "live zero-value settled invoice must not emit a payment event",
    )
    .await;
    assert_eq!(
        read_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY).await,
        None,
        "live zero-value settled invoice must not persist last_settle_index"
    );

    // A subsequent valid positive settlement still delivers and advances cursor.
    let _ = state.invoices.send(settled_invoice(212, 3, 3, 5_000));
    expect_payment_received(&mut events, 212).await;
    ack_next(&mut events).await;
    wait_for_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, 3).await;
}

#[tokio::test]
async fn unfinalized_settled_invoice_finalizing_during_pagination_is_rechecked_and_delivered() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;
    write_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY, b"10").await;

    // Page 1 (LIST_INVOICES_PAGE_SIZE == 2 in tests) sees invoice 11 reported
    // SETTLED with only an Accepted HTLC (unfinalized) alongside open invoice
    // 12; page 2 sees settled invoice 13 (settle_index 2).
    let mut unfinalized = settled_invoice(221, 11, 1, 5_000);
    unfinalized.htlcs.push(lnrpc::InvoiceHtlc {
        amt_msat: 5_000,
        state: lnrpc::InvoiceHtlcState::Accepted as i32,
        ..Default::default()
    });
    {
        let mut backlog = state.invoice_backlog.lock().await;
        backlog.push(unfinalized);
        backlog.push(open_invoice(222, 12));
        backlog.push(settled_invoice(223, 13, 2, 2_000));
    }

    let page1_entered = Arc::new(Notify::new());
    let page1_release = Arc::new(Notify::new());
    *state.list_page_barrier.lock().await =
        Some((10, Arc::clone(&page1_entered), Arc::clone(&page1_release)));

    let mut events = backend.wait_payment_event().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), page1_entered.notified())
        .await
        .expect("reconciliation scan should enter page 1 barrier");
    wait_for_invoice_subscriber(&state).await;

    // Disconnect SubscribeInvoices and finalize invoice 11's HTLC BEFORE page 2
    // is fetched so live streaming never delivers settlement 1.
    state.invoice_stream_drop.notify_waiters();
    {
        let mut finalized = settled_invoice(221, 11, 1, 5_000);
        finalized.htlcs.push(lnrpc::InvoiceHtlc {
            amt_msat: 5_000,
            state: lnrpc::InvoiceHtlcState::Settled as i32,
            ..Default::default()
        });
        state.invoice_backlog.lock().await[0] = finalized;
    }
    page1_release.notify_one();

    // Confirmation recheck must pick up the now-finalized invoice 11 rather
    // than discarding it as already seen from page 1.
    match next_event(&mut events).await {
        Event::PaymentReceived(resp) => {
            assert_eq!(resp.payment_id, hex::encode([221; 32]));
            assert_eq!(resp.payment_amount, Amount::new(5_000, CurrencyUnit::Msat));
        }
        other => panic!("expected finalized PaymentReceived(221), got {other:?}"),
    }
    expect_payment_received(&mut events, 223).await;
    ack_next(&mut events).await;
    wait_for_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, 2).await;
}

#[tokio::test]
async fn invalid_settled_invoices_preserve_connect_backoff_and_skip_idle_open_range_repolls() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;
    write_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY, b"0").await;

    // Zero-value settled invoice without HTLCs plus a malformed-hash settled
    // invoice in the bootstrap range.
    {
        let mut backlog = state.invoice_backlog.lock().await;
        backlog.push(settled_invoice(224, 1, 1, 0));
        backlog.push(lnrpc::Invoice {
            r_hash: vec![1, 2, 3],
            add_index: 2,
            settle_index: 2,
            amt_paid_msat: 5_000,
            state: lnrpc::invoice::InvoiceState::Settled as i32,
            ..Default::default()
        });
    }
    state
        .invoice_always_unavailable
        .store(true, Ordering::SeqCst);

    let events_1 = backend.wait_payment_event().await.unwrap();
    wait_until("first failed SubscribeInvoices attempt", || async {
        state.invoice_subscriptions.load(Ordering::SeqCst) >= 1
    })
    .await;
    let backoff_start = tokio::time::Instant::now();
    // With exponential backoff (25 + 50 + 100 + 200 = 375ms), reaching the 5th
    // attempt must take well over the 100ms (4 * 25ms) a reset-to-floor loop
    // would take.
    wait_until("five SubscribeInvoices attempts ran", || async {
        state.invoice_subscriptions.load(Ordering::SeqCst) >= 5
    })
    .await;
    assert!(
        backoff_start.elapsed() >= Duration::from_millis(250),
        "invalid settled invoices must not reset SupervisedStream connect backoff (elapsed {:?})",
        backoff_start.elapsed(),
    );

    drop(events_1);
    backend.stop().await.unwrap();

    // With headers withheld, the zero-value settled invoice without HTLCs must
    // not remain in open_ranges; idle polls should only query above tip 2.
    state
        .invoice_always_unavailable
        .store(false, Ordering::SeqCst);
    state.hold_invoice_headers.store(true, Ordering::SeqCst);
    state.list_invoice_requests.lock().await.clear();

    let _events_2 = backend.wait_payment_event().await.unwrap();
    wait_until("initial scan and two idle polls ran", || async {
        state.list_invoice_requests.lock().await.len() >= 4
    })
    .await;
    let requests = state.list_invoice_requests.lock().await;
    assert_eq!(requests[0].0, 0, "initial scan should start at floor 0");
    assert!(
        requests[2..].iter().all(|&(offset, _, _)| offset == 2),
        "idle polls should query only tip 2, not re-poll zero-value settled invoice, got {requests:?}",
    );
}

#[tokio::test]
async fn withheld_headers_coalesces_adjacent_open_ranges_across_polls() {
    let (backend, state, sqlite, _server) = fixture_sqlite().await;
    write_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY, b"10").await;

    state
        .invoice_backlog
        .lock()
        .await
        .push(open_invoice(231, 11));
    state.hold_invoice_headers.store(true, Ordering::SeqCst);

    let _events = backend.wait_payment_event().await.unwrap();
    wait_until("initial poll observed open invoice 11", || async {
        state.list_invoice_requests.lock().await.len() >= 2
    })
    .await;

    // A second adjacent open invoice appears before a follow-up poll.
    state
        .invoice_backlog
        .lock()
        .await
        .push(open_invoice(232, 12));
    wait_until("follow-up poll advanced tip to 12", || async {
        state
            .list_invoice_requests
            .lock()
            .await
            .iter()
            .any(|&(offset, _, _)| offset == 12)
    })
    .await;

    let after_coalesce = state.list_invoice_requests.lock().await.len();
    wait_until("subsequent idle poll ran after coalescing", || async {
        state.list_invoice_requests.lock().await.len() >= after_coalesce + 2
    })
    .await;

    let requests = state.list_invoice_requests.lock().await;
    let idle = &requests[after_coalesce..];
    assert!(
        idle.contains(&(10, 2, 2)),
        "adjacent open invoices 11 and 12 should coalesce into one (10, 12] query, got {idle:?}",
    );
    assert!(
        idle.iter()
            .all(|req| matches!(req, (10, 2, 2) | (12, _, 0))),
        "idle polls should not fragment into separate queries per open invoice, got {idle:?}",
    );
}

#[tokio::test]
async fn concurrent_replay_retry_does_not_resurrect_acknowledged_entry_after_restart() {
    const LOWER_PAYMENT_ID: &str = concat!(
        "9a9a9a9a", "9a9a9a9a", "9a9a9a9a", "9a9a9a9a", "9a9a9a9a", "9a9a9a9a", "9a9a9a9a",
        "9a9a9a9a"
    );
    let sqlite = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    write_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, b"2").await;
    let fail_replay_once = Arc::new(AtomicBool::new(true));
    let kv_store: DynKVStore = Arc::new(HookKvStore {
        inner: Arc::clone(&sqlite),
        hook: KvWriteHook::FailKeyOnce {
            key: LOWER_PAYMENT_ID,
            armed: Arc::clone(&fail_replay_once),
        },
    });
    let (backend_1, state, _server) = fixture_with_kv(kv_store).await;

    let mut events_a = backend_1.wait_payment_event().await.unwrap();
    let mut events_b = backend_1.wait_payment_event().await.unwrap();
    wait_until("both subscribers attached", || async {
        state.invoices.receiver_count() >= 2
    })
    .await;

    // Broadcast out-of-order settlement 1 below durable cursor 2 to both
    // subscribers. The first writer hits the injected KV error and enters
    // backoff retry; the second writer persists, delivers, receives ack, and
    // deletes the replay record before the retry runs.
    let _ = state.invoices.send(settled_invoice(0x9a, 11, 1, 1_000));

    let (mut winner, mut retrier, first_event) =
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                ev = events_a.next() => (events_a, events_b, ev.expect("stream a alive")),
                ev = events_b.next() => (events_b, events_a, ev.expect("stream b alive")),
            }
        })
        .await
        .expect("winning subscriber should deliver settlement 1");
    match first_event {
        Event::PaymentReceived(resp) => assert_eq!(resp.payment_id, LOWER_PAYMENT_ID),
        other => panic!("expected PaymentReceived(0x9a), got {other:?}"),
    }
    assert!(
        !fail_replay_once.load(Ordering::SeqCst),
        "first replay write should have failed and entered retry backoff",
    );

    // Acknowledge on the winning subscriber and wait for its replay deletion.
    ack_next(&mut winner).await;
    wait_until("winning subscriber deleted replay entry", || async {
        sqlite
            .kv_list(
                LND_KV_PRIMARY_NAMESPACE,
                PENDING_REPLAY_KV_SECONDARY_NAMESPACE,
            )
            .await
            .unwrap()
            .is_empty()
    })
    .await;

    // Wait for the retrying subscriber to complete its retry path and yield
    // settlement 1, then drop it WITHOUT acknowledging so any resurrected KV
    // entry would remain durable across restart.
    expect_payment_received(&mut retrier, 0x9a).await;
    drop(retrier);
    drop(winner);
    backend_1.stop().await.unwrap();

    assert!(
        sqlite
            .kv_list(
                LND_KV_PRIMARY_NAMESPACE,
                PENDING_REPLAY_KV_SECONDARY_NAMESPACE,
            )
            .await
            .unwrap()
            .is_empty(),
        "retrying subscriber must not recreate a replay record after acknowledgement deletion",
    );

    // Restart with a fresh Lnd instance sharing only SQLite; the already
    // acknowledged payment must not be replayed.
    let backend_2 = reload_test_backend(&backend_1, Arc::clone(&sqlite) as _);
    drop(backend_1);
    let mut after_restart = backend_2.wait_payment_event().await.unwrap();
    assert_no_event(
        &mut after_restart,
        Duration::from_millis(120),
        "acknowledged out-of-order settlement must not replay after restart",
    )
    .await;
}

#[tokio::test]
async fn concurrent_in_flight_replay_write_does_not_survive_acknowledgement_after_restart() {
    const LOWER_PAYMENT_ID: &str = concat!(
        "9b9b9b9b", "9b9b9b9b", "9b9b9b9b", "9b9b9b9b", "9b9b9b9b", "9b9b9b9b", "9b9b9b9b",
        "9b9b9b9b"
    );
    let sqlite = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    write_kv_index(&sqlite, BOOTSTRAP_ADD_INDEX_KV_KEY, b"10").await;
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let kv_store: DynKVStore = Arc::new(HookKvStore {
        inner: Arc::clone(&sqlite),
        hook: KvWriteHook::Barrier {
            key: Some(LOWER_PAYMENT_ID),
            armed: Arc::new(AtomicBool::new(true)),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        },
    });
    let (backend_1, state, _server) = fixture_with_kv(kv_store).await;

    // Subscriber B connects while high_water_settle == 0.
    let mut events_b = backend_1.wait_payment_event().await.unwrap();
    wait_for_invoice_subscriber(&state).await;
    wait_until("subscriber B finished initial reconciliation", || async {
        state.list_invoices_calls.load(Ordering::SeqCst) >= 2
    })
    .await;

    // Subscriber A starts with settlement 2 in the backlog and headers withheld
    // so A completes drain_unacked() (empty) before settlement 1 arrives on B.
    state
        .invoice_backlog
        .lock()
        .await
        .push(settled_invoice(0x9c, 12, 2, 2_000));
    state.hold_invoice_headers.store(true, Ordering::SeqCst);
    let mut events_a = backend_1.wait_payment_event().await.unwrap();
    expect_payment_received(&mut events_a, 0x9c).await;

    // Live settlement 1 arrives on B while high_water_settle == 0, so B does
    // not persist a replay record before delivering settlement 1.
    let inv_lower = settled_invoice(0x9b, 11, 1, 1_000);
    let _ = state.invoices.send(inv_lower.clone());
    expect_payment_received(&mut events_b, 0x9b).await;

    // Release headers and acknowledge settlement 2 on A so A commits
    // high_water_settle = 2 and attaches to the live stream.
    state.hold_invoice_headers.store(false, Ordering::SeqCst);
    state.invoice_headers_gate.notify_waiters();
    ack_next(&mut events_a).await;
    wait_until("subscriber A attached to live stream", || async {
        state.invoices.receiver_count() >= 2
    })
    .await;

    // Settlement 1 now arrives on A while high_water_settle == 2, driving A
    // into an in-flight durable replay KV write that pauses at the barrier.
    let _ = state.invoices.send(inv_lower);
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("subscriber A should enter in-flight replay write barrier");

    // While A's replay write is in flight, B acknowledges settlement 1.
    ack_next(&mut events_b).await;
    wait_until(
        "subscriber B recorded acknowledgement while A's replay write is in flight",
        || async {
            backend_1
                .incoming_cursor
                .lock()
                .unwrap()
                .is_acked(LOWER_PAYMENT_ID, 1)
        },
    )
    .await;

    // Release A's in-flight write; coordination must ensure the replay record
    // does not survive acknowledgement.
    release.notify_waiters();
    wait_for_kv_index(&sqlite, LAST_SETTLE_INDEX_KV_KEY, 2).await;
    expect_payment_received(&mut events_a, 0x9b).await;

    // Drop A without acknowledging so any stale replay row would remain in KV.
    drop(events_a);
    drop(events_b);
    backend_1.stop().await.unwrap();

    assert!(
        sqlite
            .kv_list(
                LND_KV_PRIMARY_NAMESPACE,
                PENDING_REPLAY_KV_SECONDARY_NAMESPACE,
            )
            .await
            .unwrap()
            .is_empty(),
        "in-flight replay write must not leave a stale record after concurrent acknowledgement",
    );

    let backend_2 = reload_test_backend(&backend_1, Arc::clone(&sqlite) as _);
    drop(backend_1);
    let mut after_restart = backend_2.wait_payment_event().await.unwrap();
    assert_no_event(
        &mut after_restart,
        Duration::from_millis(120),
        "acknowledged settlement must not replay after restart when a concurrent write was in flight",
    )
    .await;
}
