//! Pub/sub bus over PostgreSQL `LISTEN`/`NOTIFY`.
//!
//! Instances sharing a database exchange published events on one channel. The
//! channel is derived from a namespace and the configured schema, so separate
//! deployments in one database never see each other's events.
//!
//! Each instance keeps one dedicated session. It listens on the channel and
//! sends its own events through `pg_notify`, which PostgreSQL also delivers
//! back to the sending session; those copies are discarded by their origin.

use std::future::{pending, poll_fn, Future};
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cdk_common::bitcoin::hashes::{sha256, Hash};
use cdk_common::database::Error;
use cdk_common::pub_sub::{
    classify, encode, Bus, BusContext, Inbound, LocalDelivery, Origin, ShutdownSignal, Spec,
    Unsendable,
};
use futures_util::future::try_join_all;
use tokio::sync::{mpsc, watch, Notify};
use tokio::time::{sleep, sleep_until, timeout_at, Instant};
use tokio_postgres::tls::MakeTlsConnect;
use tokio_postgres::{AsyncMessage, Client, Connection, Socket, Statement};

use super::{PgConfig, SslMode};

/// Largest payload PostgreSQL accepts in a notification by default.
pub const MAX_NOTIFY_PAYLOAD: usize = 7999;
/// Events waiting to be sent while the session is busy. Large enough for the
/// proof states of a swap with the mint's default input limit.
const OUTBOUND_CAPACITY: usize = 4096;
/// Most events sent in one round of pipelined notifications.
const MAX_BATCH: usize = 256;
/// Prefix of the notification that tells peers an instance lost events.
const GAP_PREFIX: &str = "gap:";
/// How long the session may stay quiet before it is probed.
///
/// Peer events published while the session is silently cut never arrive, and
/// this instance's subscribers learn of it only once the session is declared
/// dead, so together with [`REQUEST_TIMEOUT`] this bounds that window to about
/// 15 seconds. A probe is one empty query.
const PING_INTERVAL: Duration = Duration::from_secs(10);
/// How long a probe or a round of notifications may take before the session
/// counts as dead.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Shortest time between two requests for peers to resynchronize.
///
/// Each one makes every peer read what its subscribers follow from the
/// database, so an instance that keeps losing events asks for it once per
/// interval. An event lost in between reaches the subscribers of peers that
/// much later.
const GAP_INTERVAL: Duration = Duration::from_secs(10);
/// First delay before reconnecting a lost session.
const MIN_BACKOFF: Duration = Duration::from_secs(1);
/// Longest delay between reconnection attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

type Request = Pin<Box<dyn Future<Output = Result<(), tokio_postgres::Error>> + Send>>;

/// Carries published events between instances sharing a PostgreSQL database.
///
/// Delivery to peers is best effort. An event that does not fit in a
/// notification, that arrives while the outbound queue is full, or that is still
/// queued when another was lost is not forwarded. The instance then tells its
/// peers that it lost events, and each peer reports it through
/// [`PgBus::connected`] so that its subscribers resynchronize from the
/// database.
pub struct PgBus<S>
where
    S: Spec + 'static,
{
    origin: Origin,
    outbound: mpsc::Sender<String>,
    gap: Arc<Gap>,
    payload_limit: usize,
    connected: watch::Receiver<bool>,
    _spec: PhantomData<fn() -> S>,
}

/// Records that this instance failed to forward an event.
#[derive(Debug, Default)]
struct Gap {
    pending: AtomicBool,
    wake: Notify,
}

impl Gap {
    fn mark(&self) {
        self.pending.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    fn take(&self) -> bool {
        self.pending.swap(false, Ordering::AcqRel)
    }
}

impl<S> std::fmt::Debug for PgBus<S>
where
    S: Spec + 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgBus")
            .field("origin", &self.origin)
            .field("connected", &*self.connected.borrow())
            .finish()
    }
}

impl<S> PgBus<S>
where
    S: Spec + 'static,
{
    /// Start the bus for `context`, exchanging events with every instance that
    /// uses the same `namespace` and schema.
    ///
    /// The session is opened in the background and reopened whenever it is
    /// lost, until the owning `Pubsub` is dropped. A configuration that cannot
    /// be used ends the bus, which closes [`PgBus::connected`]. Must be called
    /// within a Tokio runtime.
    pub fn start(config: PgConfig, namespace: &str, context: BusContext<S>) -> Arc<Self> {
        Self::start_with_payload_limit(config, namespace, context, MAX_NOTIFY_PAYLOAD)
    }

    fn start_with_payload_limit(
        config: PgConfig,
        namespace: &str,
        context: BusContext<S>,
        payload_limit: usize,
    ) -> Arc<Self> {
        let channel = channel_name(namespace, config.schema.as_deref());
        let origin = Origin::new();
        let gap = Arc::new(Gap::default());
        let (outbound, queued) = mpsc::channel(OUTBOUND_CAPACITY);
        let (status, connected) = watch::channel(false);
        tokio::spawn(run(
            config,
            Peers {
                channel,
                origin: origin.clone(),
                gap: gap.clone(),
                delivery: context.delivery(),
                status,
            },
            queued,
            context.shutdown(),
        ));
        Arc::new(Self {
            origin,
            outbound,
            gap,
            payload_limit,
            connected,
            _spec: PhantomData,
        })
    }

    /// Whether the session is listening.
    ///
    /// Events from peers are missed while it is `false`. Every change
    /// notification, including one that leaves it `true`, means peer events
    /// may have been missed, so subscribers served by this instance need the
    /// current state. The receiver closes if the bus stops.
    pub fn connected(&self) -> watch::Receiver<bool> {
        self.connected.clone()
    }
}

impl<S> Bus<S> for PgBus<S>
where
    S: Spec + 'static,
{
    fn forward(&self, event: &S::Event) {
        match encode(&self.origin, event, self.payload_limit) {
            Ok(payload) => {
                if let Err(err) = self.outbound.try_send(payload) {
                    tracing::debug!("Dropping an event the PostgreSQL bus cannot queue: {err}");
                    self.gap.mark();
                }
            }
            Err(err @ Unsendable::Oversized(_)) => {
                tracing::warn!("Not forwarding an event to peers: {err}");
                self.gap.mark();
            }
            Err(err) => {
                tracing::error!("Not forwarding an event to peers: {err}");
                self.gap.mark();
            }
        }
    }
}

/// Channel shared by every instance of one deployment.
///
/// Hashed so that any namespace and schema give a valid identifier within
/// PostgreSQL's 63 byte limit.
fn channel_name(namespace: &str, schema: Option<&str>) -> String {
    let mut input = Vec::with_capacity(namespace.len() + 1 + schema.map_or(0, str::len));
    input.extend_from_slice(namespace.as_bytes());
    input.push(0);
    if let Some(schema) = schema {
        input.extend_from_slice(schema.as_bytes());
    }
    let digest = sha256::Hash::hash(&input).to_string();
    format!("cdk_{}", &digest[..40])
}

/// Why a session stopped.
enum Ended {
    /// The bus or its `Pubsub` is gone.
    Shutdown,
    /// The session failed and has to be reopened.
    Lost(Error),
}

/// What a session shares with the bus and with peers.
struct Peers<S>
where
    S: Spec + 'static,
{
    channel: String,
    origin: Origin,
    gap: Arc<Gap>,
    delivery: LocalDelivery<S>,
    status: watch::Sender<bool>,
}

async fn run<S>(
    config: PgConfig,
    peers: Peers<S>,
    mut queued: mpsc::Receiver<String>,
    shutdown: ShutdownSignal,
) where
    S: Spec + 'static,
{
    let settings = config
        .driver_config()
        .and_then(|driver| Ok((driver, config.connection_timeout()?)));
    let ((driver, tls), connect_timeout) = match settings {
        Ok(settings) => settings,
        Err(err) => {
            tracing::error!("Cannot start the PostgreSQL pub/sub bus: {err}");
            return;
        }
    };
    let mut backoff = MIN_BACKOFF;
    let mut lost = false;
    loop {
        let deadline = Instant::now() + connect_timeout;
        let connected = tokio::select! {
            _ = shutdown.clone().wait() => return,
            result = connect(&driver, tls.clone(), &peers.channel, deadline) => result,
        };
        let ended = match connected {
            Ok(session) => {
                if lost {
                    // Whatever was in flight is gone. The new session starts
                    // by telling peers to resynchronize, which also discards
                    // the events queued while there was none.
                    peers.gap.mark();
                }
                match session {
                    Session::NoTls(session) => session.serve(&mut queued, &peers, &shutdown).await,
                    Session::NativeTls(session) => {
                        session.serve(&mut queued, &peers, &shutdown).await
                    }
                }
            }
            Err(err) => Ended::Lost(err),
        };
        let was_connected = peers.status.send_replace(false);
        match ended {
            Ended::Shutdown => return,
            Ended::Lost(err) => {
                lost = true;
                if was_connected {
                    backoff = MIN_BACKOFF;
                }
                tracing::warn!(
                    "PostgreSQL pub/sub session lost, reconnecting in {}s: {err}",
                    backoff.as_secs()
                );
            }
        }
        tokio::select! {
            _ = shutdown.clone().wait() => return,
            _ = sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

enum Session {
    NoTls(Listener<<tokio_postgres::NoTls as MakeTlsConnect<Socket>>::Stream>),
    NativeTls(Listener<<postgres_native_tls::MakeTlsConnector as MakeTlsConnect<Socket>>::Stream>),
}

async fn connect(
    driver: &tokio_postgres::Config,
    tls: SslMode,
    channel: &str,
    deadline: Instant,
) -> Result<Session, Error> {
    let session = match tls {
        SslMode::NoTls(tls) => {
            Session::NoTls(Listener::open(driver, tls, channel, deadline).await?)
        }
        SslMode::NativeTls(tls) => {
            Session::NativeTls(Listener::open(driver, tls, channel, deadline).await?)
        }
    };
    Ok(session)
}

/// A listening session and the statement it notifies peers with.
struct Listener<T> {
    client: Arc<Client>,
    connection: Connection<Socket, T>,
    notify: Statement,
    channel: Arc<str>,
}

impl<T> Listener<T>
where
    T: tokio_postgres::tls::TlsStream + Unpin + Send + 'static,
{
    async fn open<M>(
        driver: &tokio_postgres::Config,
        tls: M,
        channel: &str,
        deadline: Instant,
    ) -> Result<Self, Error>
    where
        M: MakeTlsConnect<Socket, Stream = T>,
    {
        let (client, mut connection) = timeout_at(deadline, driver.connect(tls))
            .await
            .map_err(|_| timed_out())?
            .map_err(db_error)?;
        let notify = {
            let setup = async {
                let notify = client
                    .prepare("SELECT pg_catalog.pg_notify($1::text, $2::text)")
                    .await?;
                client
                    .batch_execute(&format!("LISTEN \"{channel}\""))
                    .await?;
                Ok::<_, tokio_postgres::Error>(notify)
            };
            tokio::pin!(setup);
            loop {
                tokio::select! {
                    result = &mut setup => break result.map_err(db_error)?,
                    message = poll_fn(|cx| connection.poll_message(cx)) => match message {
                        Some(Ok(_)) => {}
                        Some(Err(err)) => return Err(db_error(err)),
                        None => return Err(closed()),
                    },
                    _ = sleep_until(deadline) => return Err(timed_out()),
                }
            }
        };
        Ok(Self {
            client: Arc::new(client),
            connection,
            notify,
            channel: channel.into(),
        })
    }

    async fn serve<S>(
        mut self,
        queued: &mut mpsc::Receiver<String>,
        peers: &Peers<S>,
        shutdown: &ShutdownSignal,
    ) -> Ended
    where
        S: Spec + 'static,
    {
        peers.status.send_replace(true);
        // One request at a time, so peers receive this instance's events in
        // the order it published them.
        let mut in_flight: Option<(Request, Instant)> = None;
        let mut last_activity = Instant::now();
        let mut last_gap: Option<Instant> = None;
        loop {
            let idle = in_flight.is_none();
            let request = async {
                match in_flight.as_mut() {
                    Some((request, deadline)) => timeout_at(*deadline, request).await,
                    None => pending().await,
                }
            };
            let gap = async {
                if let Some(last_gap) = last_gap {
                    sleep_until(last_gap + GAP_INTERVAL).await;
                }
                peers.gap.wake.notified().await;
            };
            tokio::select! {
                biased;
                _ = shutdown.clone().wait() => return Ended::Shutdown,
                message = poll_fn(|cx| self.connection.poll_message(cx)) => match message {
                    Some(Ok(AsyncMessage::Notification(notification))) => {
                        last_activity = Instant::now();
                        let payload = notification.payload();
                        if let Some(from) = payload.strip_prefix(GAP_PREFIX) {
                            if from != peers.origin.as_str() {
                                // Leaves the state as it is but wakes every
                                // receiver, so subscribers resynchronize.
                                tracing::info!("A peer lost pub/sub events; subscribers resynchronize");
                                peers.status.send_replace(true);
                            }
                            continue;
                        }
                        match classify::<S::Event>(payload, &peers.origin) {
                            Inbound::Deliver(event) => peers.delivery.deliver(event),
                            Inbound::SelfEcho => {}
                            Inbound::Malformed(err) => {
                                tracing::warn!("Ignoring an undecodable PostgreSQL notification: {err}");
                            }
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => return Ended::Lost(db_error(err)),
                    None => return Ended::Lost(closed()),
                },
                result = request => {
                    in_flight = None;
                    last_activity = Instant::now();
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => return Ended::Lost(db_error(err)),
                        Err(_) => return Ended::Lost(timed_out()),
                    }
                }
                _ = gap, if idle => {
                    if peers.gap.take() {
                        // Peers read the current state once they see the
                        // marker. An event queued before it may be older than
                        // that state, and must not follow it. Bounded, so a
                        // busy publisher cannot hold the session here.
                        for _ in 0..OUTBOUND_CAPACITY {
                            if queued.try_recv().is_err() {
                                break;
                            }
                        }
                        last_gap = Some(Instant::now());
                        tracing::warn!("Some events did not reach peers; asking them to resynchronize");
                        let marker = format!("{GAP_PREFIX}{}", peers.origin);
                        in_flight = Some((self.send(vec![marker]), Instant::now() + REQUEST_TIMEOUT));
                    }
                }
                payload = queued.recv(), if idle => {
                    let Some(payload) = payload else {
                        return Ended::Shutdown;
                    };
                    let mut batch = vec![payload];
                    while batch.len() < MAX_BATCH {
                        match queued.try_recv() {
                            Ok(payload) => batch.push(payload),
                            Err(_) => break,
                        }
                    }
                    in_flight = Some((self.send(batch), Instant::now() + REQUEST_TIMEOUT));
                }
                _ = sleep_until(last_activity + PING_INTERVAL), if idle => {
                    // A listening session only reads, so a server or network
                    // path that vanished without resetting the connection
                    // would go unnoticed without a probe.
                    let client = self.client.clone();
                    in_flight = Some((
                        Box::pin(async move { client.simple_query("").await.map(|_| ()) }),
                        Instant::now() + REQUEST_TIMEOUT,
                    ));
                }
            }
        }
    }

    /// Send each event as its own notification.
    ///
    /// PostgreSQL folds identical notifications within one transaction, which
    /// would reorder a state that returns to an earlier value, so every event
    /// is its own statement. The statements are pipelined in order on the one
    /// connection, which keeps them in publish order.
    fn send(&self, batch: Vec<String>) -> Request {
        let client = self.client.clone();
        let notify = self.notify.clone();
        let channel = self.channel.clone();
        let sends = batch.into_iter().map(move |payload| {
            let client = client.clone();
            let notify = notify.clone();
            let channel = channel.clone();
            async move {
                client
                    .execute(&notify, &[&channel.as_ref(), &payload.as_str()])
                    .await
            }
        });
        Box::pin(async move { try_join_all(sends).await.map(|_| ()) })
    }
}

fn db_error(error: tokio_postgres::Error) -> Error {
    Error::Database(Box::new(error))
}

fn closed() -> Error {
    Error::Internal("PostgreSQL pub/sub connection closed".to_string())
}

fn timed_out() -> Error {
    Error::Internal("PostgreSQL pub/sub connection stopped responding".to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use cdk_common::pub_sub::test::{CustomPubSub, Message, SubscriptionReq};
    use cdk_common::pub_sub::Pubsub;
    use cdk_common::{bus_test, peer_bus_test};

    use super::*;

    fn test_config() -> PgConfig {
        let url = std::env::var("CDK_MINTD_DATABASE_URL")
            .or_else(|_| std::env::var("PG_DB_URL"))
            .unwrap_or_else(|_| {
                "host=localhost user=cdk_user password=cdk_password dbname=cdk_mint port=5432"
                    .to_owned()
            });
        PgConfig::from(url.as_str())
    }

    /// One node per payload limit on one channel, with its connection state,
    /// returned once each of them is listening, because a notification sent
    /// before a peer listens never reaches it.
    async fn provide_limited(
        test_id: &str,
        limits: &[usize],
    ) -> Vec<(Pubsub<CustomPubSub>, watch::Receiver<bool>)> {
        let mut built = Vec::with_capacity(limits.len());
        for &limit in limits {
            let slot = Arc::new(Mutex::new(None));
            let stash = slot.clone();
            let config = test_config();
            let namespace = test_id.to_owned();
            let pubsub = Pubsub::builder(CustomPubSub::new_instance(()))
                .with_bus(move |context| {
                    let bus = PgBus::start_with_payload_limit(config, &namespace, context, limit);
                    *stash.lock().expect("slot") = Some(bus.connected());
                    bus
                })
                .build();
            let mut connected = slot.lock().expect("slot").take().expect("bus started");
            tokio::time::timeout(Duration::from_secs(10), connected.wait_for(|up| *up))
                .await
                .expect("bus connects in time")
                .expect("bus is running");
            connected.mark_unchanged();
            built.push((pubsub, connected));
        }
        built
    }

    async fn provide_nodes(test_id: String, nodes: usize) -> Vec<Pubsub<CustomPubSub>> {
        provide_limited(&test_id, &vec![MAX_NOTIFY_PAYLOAD; nodes])
            .await
            .into_iter()
            .map(|(pubsub, _)| pubsub)
            .collect()
    }

    async fn provide_one(test_id: String) -> Pubsub<CustomPubSub> {
        provide_nodes(test_id, 1).await.pop().expect("one node")
    }

    bus_test!(provide_one);
    peer_bus_test!(provide_nodes);

    /// An event a peer cannot receive makes the peer resynchronize instead of
    /// silently missing it.
    #[tokio::test]
    async fn unforwardable_event_makes_peers_resynchronize() {
        let test_id = cdk_common::pub_sub::test::unique_id("gap");
        // The first node cannot fit any event in a notification.
        let mut nodes = provide_limited(&test_id, &[8, MAX_NOTIFY_PAYLOAD]).await;
        let (peer, mut peer_connected) = nodes.pop().expect("peer");
        let (publisher, publisher_connected) = nodes.pop().expect("publisher");
        let mut here = publisher
            .subscribe(SubscriptionReq::Foo(2))
            .expect("subscribe");
        let mut there = peer.subscribe(SubscriptionReq::Foo(2)).expect("subscribe");

        publisher.publish(Message { foo: 2, bar: 1 });

        assert_eq!(here.recv().await.expect("local delivery").bar, 1);
        tokio::time::timeout(Duration::from_secs(10), peer_connected.changed())
            .await
            .expect("peer told to resynchronize")
            .expect("peer bus running");
        assert!(*peer_connected.borrow(), "the peer stays connected");
        assert!(there.try_recv().is_none(), "the event itself never crossed");
        // The publisher ignores its own marker.
        sleep(Duration::from_millis(200)).await;
        assert!(!publisher_connected
            .has_changed()
            .expect("publisher bus running"));
    }

    /// Every marker makes all peers read from the database, so an instance that
    /// keeps losing events does not send one for each of them.
    #[tokio::test]
    async fn repeated_gaps_are_reported_once_per_interval() {
        let test_id = cdk_common::pub_sub::test::unique_id("gap_interval");
        let mut nodes = provide_limited(&test_id, &[8, MAX_NOTIFY_PAYLOAD]).await;
        let (_peer, mut peer_connected) = nodes.pop().expect("peer");
        let (publisher, _) = nodes.pop().expect("publisher");

        publisher.publish(Message { foo: 2, bar: 0 });
        tokio::time::timeout(Duration::from_secs(5), peer_connected.changed())
            .await
            .expect("the first gap is reported at once")
            .expect("peer bus running");
        let first = Instant::now();

        for bar in 1..=10 {
            publisher.publish(Message { foo: 2, bar });
            sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !peer_connected.has_changed().expect("peer bus running"),
            "a gap was reported again within the interval"
        );
        tokio::time::timeout(GAP_INTERVAL * 2, peer_connected.changed())
            .await
            .expect("the later gaps are reported")
            .expect("peer bus running");
        // Allows for the delay with which the first marker was seen.
        assert!(first.elapsed() > GAP_INTERVAL - Duration::from_secs(1));
    }

    /// Peers read the current state once they are told to resynchronize, so an
    /// event published before the lost one must not reach them afterwards.
    #[tokio::test]
    async fn older_events_do_not_follow_the_resynchronization() {
        let test_id = cdk_common::pub_sub::test::unique_id("gap_order");
        // Fits every event of this test except the one with the largest value.
        let limit = encode(&Origin::new(), &Message { foo: 2, bar: 9_999 }, usize::MAX)
            .expect("encode")
            .len();
        let mut nodes = provide_limited(&test_id, &[limit, MAX_NOTIFY_PAYLOAD]).await;
        let (peer, mut peer_connected) = nodes.pop().expect("peer");
        let (publisher, _) = nodes.pop().expect("publisher");
        let mut there = peer.subscribe(SubscriptionReq::Foo(2)).expect("subscribe");

        // Nothing here yields, so the older events are still queued when the
        // last one turns out not to fit.
        for bar in 1..=1_000 {
            publisher.publish(Message { foo: 2, bar });
        }
        publisher.publish(Message {
            foo: 2,
            bar: u64::MAX,
        });
        tokio::time::timeout(Duration::from_secs(10), peer_connected.changed())
            .await
            .expect("peer told to resynchronize")
            .expect("peer bus running");
        // Whatever arrived before the marker precedes the resynchronization.
        while there.try_recv().is_some() {}

        publisher.publish(Message { foo: 2, bar: 2_000 });
        let next = tokio::time::timeout(Duration::from_secs(10), there.recv())
            .await
            .expect("events flow again")
            .expect("subscription open");
        assert_eq!(next.bar, 2_000, "an event older than the gap followed it");
    }

    #[tokio::test]
    async fn session_is_reopened_after_the_server_drops_it() {
        let test_id = cdk_common::pub_sub::test::unique_id("reopen");
        let mut nodes = provide_limited(&test_id, &[MAX_NOTIFY_PAYLOAD; 2]).await;
        let (listener, mut listener_connected) = nodes.pop().expect("listener");
        let (publisher, mut publisher_connected) = nodes.pop().expect("publisher");
        let mut subscriber = listener
            .subscribe(SubscriptionReq::Foo(2))
            .expect("subscribe");

        // Drop both sessions listening on this test's channel. `LISTEN` is
        // the last statement of each until something is published.
        let channel = channel_name(&test_id, None);
        let (driver, _) = test_config().driver_config().expect("config");
        let (client, connection) = driver
            .connect(tokio_postgres::NoTls)
            .await
            .expect("admin connection");
        tokio::spawn(connection);
        let terminated = client
            .query_one(
                "SELECT count(pg_catalog.pg_terminate_backend(pid)) FROM pg_catalog.pg_stat_activity \
                 WHERE pid <> pg_catalog.pg_backend_pid() AND query = $1",
                &[&format!("LISTEN \"{channel}\"")],
            )
            .await
            .expect("terminate")
            .get::<_, i64>(0);
        assert_eq!(terminated, 2, "found both bus sessions");

        // Both sides notice, reconnect on their own and carry events again.
        // Each receiver was marked unchanged once connected, so a change since
        // then is the loss, even if it has already reconnected.
        for connected in [&mut listener_connected, &mut publisher_connected] {
            tokio::time::timeout(Duration::from_secs(10), connected.changed())
                .await
                .expect("loss noticed in time")
                .expect("bus running");
            tokio::time::timeout(Duration::from_secs(20), connected.wait_for(|up| *up))
                .await
                .expect("reconnected in time")
                .expect("bus running");
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut bar = 0;
        let received = loop {
            bar += 1;
            publisher.publish(Message { foo: 2, bar });
            match tokio::time::timeout(Duration::from_millis(500), subscriber.recv()).await {
                Ok(Some(message)) => break message,
                Ok(None) => panic!("subscription closed"),
                Err(_) => assert!(Instant::now() < deadline, "bus did not recover"),
            }
        };
        assert_eq!(received.foo, 2);
    }

    /// A proxy to the test database that can start dropping everything it
    /// relays while keeping both connections open, like a network path that
    /// vanished without a reset.
    async fn blackhole_proxy() -> (PgConfig, Arc<std::sync::atomic::AtomicBool>) {
        use std::sync::atomic::AtomicBool;

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        let (driver, _) = test_config().driver_config().expect("config");
        let target = match (driver.get_hosts().first(), driver.get_ports().first()) {
            (Some(tokio_postgres::config::Host::Tcp(host)), Some(port)) => format!("{host}:{port}"),
            _ => panic!("the test database must be reached over TCP"),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let dropping = Arc::new(AtomicBool::new(false));
        let flag = dropping.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let Ok(server) = TcpStream::connect(&target).await else {
                    continue;
                };
                let (client_read, client_write) = client.into_split();
                let (server_read, server_write) = server.into_split();
                for (mut from, mut to) in [(client_read, server_write), (server_read, client_write)]
                {
                    let flag = flag.clone();
                    tokio::spawn(async move {
                        let mut buffer = [0u8; 8192];
                        while let Ok(read) = from.read(&mut buffer).await {
                            if read == 0 {
                                break;
                            }
                            if flag.load(Ordering::Acquire) {
                                continue;
                            }
                            if to.write_all(&buffer[..read]).await.is_err() {
                                break;
                            }
                        }
                    });
                }
            }
        });
        let user = driver.get_user().unwrap_or("postgres");
        let password = driver
            .get_password()
            .map(|password| format!("password={} ", String::from_utf8_lossy(password)))
            .unwrap_or_default();
        let dbname = driver.get_dbname().unwrap_or(user);
        let config = PgConfig::from(
            format!("host=127.0.0.1 port={port} user={user} {password}dbname={dbname}").as_str(),
        );
        (config, dropping)
    }

    /// A session whose network path silently stops carrying anything is
    /// declared dead within about 15 seconds, so subscribers resynchronize
    /// instead of waiting for events that cannot arrive.
    #[tokio::test]
    async fn silently_cut_session_is_declared_dead_quickly() {
        let (config, dropping) = blackhole_proxy().await;
        let slot = Arc::new(Mutex::new(None));
        let stash = slot.clone();
        let namespace = cdk_common::pub_sub::test::unique_id("blackhole");
        let _pubsub = Pubsub::builder(CustomPubSub::new_instance(()))
            .with_bus(move |context| {
                let bus = PgBus::start(config, &namespace, context);
                *stash.lock().expect("slot") = Some(bus.connected());
                bus
            })
            .build();
        let mut connected = slot.lock().expect("slot").take().expect("bus started");
        tokio::time::timeout(Duration::from_secs(10), connected.wait_for(|up| *up))
            .await
            .expect("bus connects in time")
            .expect("bus is running");

        let cut = Instant::now();
        dropping.store(true, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(25), connected.wait_for(|up| !*up))
            .await
            .expect("the cut session is noticed")
            .expect("bus is running");
        let noticed = cut.elapsed();
        assert!(
            noticed <= PING_INTERVAL + REQUEST_TIMEOUT + Duration::from_secs(2),
            "noticed after {noticed:?}"
        );
    }

    /// A configuration the bus cannot use ends it at once, so a mint waiting
    /// for it does not wait for a connection that will never come.
    #[tokio::test]
    async fn unusable_configuration_ends_the_bus() {
        let config = PgConfig::new("host=localhost", Some("no-such-mode"), None, None);
        let slot = Arc::new(Mutex::new(None));
        let stash = slot.clone();
        let _pubsub = Pubsub::builder(CustomPubSub::new_instance(()))
            .with_bus(move |context| {
                let bus = PgBus::start(config, "unusable", context);
                *stash.lock().expect("slot") = Some(bus.connected());
                bus
            })
            .build();
        let mut connected = slot.lock().expect("slot").take().expect("bus started");
        let ended = tokio::time::timeout(Duration::from_secs(5), connected.changed())
            .await
            .expect("bus ends in time");
        assert!(ended.is_err(), "the bus stopped");
    }

    #[test]
    fn channel_is_a_short_identifier() {
        let channel = channel_name(&"n".repeat(200), Some(&"s".repeat(200)));
        assert!(channel.len() <= 63);
        assert!(channel
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'));
    }

    #[test]
    fn channel_separates_namespaces_and_schemas() {
        let base = channel_name("mint", Some("a"));
        assert_eq!(base, channel_name("mint", Some("a")));
        assert_ne!(base, channel_name("mint", Some("b")));
        assert_ne!(base, channel_name("wallet", Some("a")));
        // The separator keeps the two parts from running into each other.
        assert_ne!(channel_name("ab", Some("c")), channel_name("a", Some("bc")));
    }
}
