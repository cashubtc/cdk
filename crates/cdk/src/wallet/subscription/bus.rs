//! The wallet's end of the pub/sub seam.
//!
//! A wallet receives a mint's notifications and publishes none of its own, so
//! this bus forwards nothing and exists for its ingress: one supervised task
//! holds a connection to the mint and delivers what arrives into the local
//! subscriber set.
//!
//! A mint may not serve `/v1/ws`, so there are two ways to reach one and the
//! task downgrades between them. Which one is in use is decided at runtime,
//! from what the mint answers, so it belongs to this bus rather than to
//! anything handed to it: another way of reaching a mint is another
//! [`Bus`], installed through
//! [`Pubsub::builder`](cdk_common::pub_sub::Pubsub::builder).

use std::sync::Arc;
use std::time::Duration;

use cdk_common::pub_sub::{
    Bus, BusContext, DemandHandle, Error as PubsubError, LocalDelivery, ShutdownSignal,
};
use cdk_common::task::{sleep, spawn, Instant};

use super::stream::Outcome;
use super::{poll, stream, MintSubTopics};
use crate::mint_url::MintUrl;
use crate::wallet::MintConnector;

/// Wait before the first stream retry. The drop of a socket that lasted
/// [`HEALTHY_FOR`] resets the backoff to this floor.
const INITIAL_BACKOFF: Duration = Duration::from_millis(2_000);

/// Cap on the stream retry backoff.
const MAX_BACKOFF: Duration = Duration::from_millis(30_000);

/// Gap between polls while no stream is up.
const POLL_INTERVAL: Duration = Duration::from_millis(2_000);

/// How long an open socket has to last for its drop to count as the failure of
/// a connection that worked. A socket that outlived the longest retry gap was
/// carrying notifications, whether or not the mint sent any.
const HEALTHY_FOR: Duration = MAX_BACKOFF;

/// How long the bus polls before it asks a mint that served no stream whether
/// it will serve one now.
///
/// A browser cannot read the status of the refusal, so a mint that is only at
/// capacity looks exactly like one with no websocket route, and the refusal
/// cannot be final. A mint that really has none pays one handshake per
/// interval.
const STREAM_UNSUPPORTED_REPROBE: Duration = Duration::from_millis(300_000);

/// The wallet's connection to one mint, carrying its notifications into this
/// process and nothing outward.
#[derive(Debug)]
pub(super) struct MintBus {
    /// Shared by the stream and the poll, which is why it sits here rather
    /// than in either transport.
    pub(super) connector: Arc<dyn MintConnector + Send + Sync>,
    /// The mint this bus belongs to.
    pub(super) mint_url: MintUrl,
}

impl Bus<MintSubTopics> for MintBus {}

impl MintBus {
    /// Install this bus on a [`Pubsub`](cdk_common::pub_sub::Pubsub) and start
    /// its task.
    pub(super) fn connect(
        self: Arc<Self>,
        prefer_http: bool,
        context: BusContext<MintSubTopics>,
    ) -> Arc<dyn Bus<MintSubTopics>> {
        spawn(supervise(
            self.clone(),
            prefer_http,
            context.delivery(),
            context.demand(),
            context.shutdown(),
        ));

        self
    }
}

/// Whether a failure says the mint will never serve this way, so retrying it
/// only wastes requests.
fn permanent(err: &PubsubError) -> bool {
    matches!(err, PubsubError::NotSupported | PubsubError::Terminal(_))
}

/// What the bus knows about reaching the mint over a stream, which decides
/// whether it dials now, later or never again.
///
/// The waits are deadlines rather than counts of poll wake-ups, because the
/// loop parks on demand: a wallet with nothing subscribed wakes for nothing,
/// and a gap counted in wake-ups would then survive an idle hour and make the
/// next subscriber poll over HTTP for a mint that has been reachable all along.
enum StreamState {
    /// Nothing stands against dialling the mint now.
    Ready,
    /// The last attempt failed in a way that can pass, so the next one waits
    /// out [`Self::backoff`].
    Backoff {
        failed_at: Instant,
        /// Failures in a row since a socket last worked. Zero when the failure
        /// was the drop of a socket that had worked.
        failures: u32,
    },
    /// The mint served no stream, and is asked again once
    /// [`STREAM_UNSUPPORTED_REPROBE`] elapses.
    Unsupported { refused_at: Instant },
    /// The mint will never serve a stream this wallet can use.
    Disabled,
}

impl StreamState {
    /// The wait after `failures` in a row: the floor, doubling from the second
    /// failure on, up to the cap.
    fn backoff(failures: u32) -> Duration {
        INITIAL_BACKOFF
            .saturating_mul(2u32.saturating_pow(failures.saturating_sub(1)))
            .min(MAX_BACKOFF)
    }

    /// Whether the mint is worth dialling now.
    fn may_dial(&self) -> bool {
        match self {
            Self::Ready => true,
            Self::Backoff {
                failed_at,
                failures,
            } => failed_at.elapsed() >= Self::backoff(*failures),
            Self::Unsupported { refused_at } => refused_at.elapsed() >= STREAM_UNSUPPORTED_REPROBE,
            Self::Disabled => false,
        }
    }

    /// A socket that worked dropped, so the next attempt waits the floor.
    fn dropped_after_working(&mut self) {
        *self = Self::Backoff {
            failed_at: Instant::now(),
            failures: 0,
        };
    }

    /// An attempt failed in a way that can pass.
    fn failed(&mut self) {
        let before = match self {
            Self::Backoff { failures, .. } => *failures,
            Self::Ready | Self::Unsupported { .. } | Self::Disabled => 0,
        };

        *self = Self::Backoff {
            failed_at: Instant::now(),
            failures: before.saturating_add(1),
        };
    }

    /// The mint served no stream, which may change.
    fn refused(&mut self) {
        *self = Self::Unsupported {
            refused_at: Instant::now(),
        };
    }
}

/// Keep one connection to the mint for as long as anything is subscribed.
///
/// Opens nothing while nothing is subscribed, so an idle wallet holds no socket
/// and wakes for nothing. Polling covers the gaps between stream attempts,
/// which is why a failed stream schedules its retry rather than sleeping here.
///
/// A socket that lasted [`HEALTHY_FOR`] reconnects at the floor every time it
/// drops, because a connection that worked says nothing about how reachable the
/// mint is now. A shorter one backs off like a failed connect, so a mint or a
/// proxy that accepts the upgrade and closes at once cannot hold the wallet in
/// a two-second reconnect loop.
async fn supervise(
    bus: Arc<MintBus>,
    prefer_http: bool,
    delivery: LocalDelivery<MintSubTopics>,
    mut demand: DemandHandle<MintSubTopics>,
    shutdown: ShutdownSignal,
) {
    let mut stream_state = StreamState::Ready;
    let mut poll_supported = true;

    let stop = shutdown.clone().wait();
    tokio::pin!(stop);

    loop {
        if matches!(stream_state, StreamState::Disabled) && !poll_supported {
            tracing::warn!("The mint serves notifications neither way; giving up");
            return;
        }

        let demanded = tokio::select! {
            biased;
            _ = &mut stop => return,
            demanded = demand.wait_for_demand() => demanded,
        };

        if !demanded {
            return;
        }

        if !prefer_http && stream_state.may_dial() {
            match stream::run(&bus, &mut demand, &delivery, shutdown.clone()).await {
                Outcome::Done => stream_state = StreamState::Ready,
                Outcome::ConnectFailed(err) | Outcome::Dropped { err, .. }
                    if matches!(&err, PubsubError::NotSupported) =>
                {
                    tracing::debug!("Falling back to polling the mint for now: {err}");
                    stream_state.refused();
                }
                Outcome::ConnectFailed(err) | Outcome::Dropped { err, .. } if permanent(&err) => {
                    tracing::debug!("Falling back to polling the mint: {err}");
                    stream_state = StreamState::Disabled;
                }
                Outcome::Dropped { err, lasted } if lasted >= HEALTHY_FOR => {
                    tracing::warn!("The notification stream dropped, reconnecting: {err}");
                    stream_state.dropped_after_working();
                }
                Outcome::ConnectFailed(err) | Outcome::Dropped { err, .. } => {
                    tracing::warn!("The notification stream failed, retrying: {err}");
                    stream_state.failed();
                }
            }
        }

        if demand.is_idle() {
            continue;
        }

        if poll_supported {
            let wanted: Vec<_> = demand.topics().keys().cloned().collect();
            let polled = tokio::select! {
                biased;
                _ = &mut stop => return,
                polled = poll::run(&bus, &wanted, &delivery) => polled,
            };

            if let Err(err) = polled {
                if permanent(&err) {
                    poll_supported = false;
                }
                tracing::warn!("Polling the mint for notifications failed: {err}");
            }
        }

        tokio::select! {
            biased;
            _ = &mut stop => return,
            _ = sleep(POLL_INTERVAL) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use cdk_common::nut17::ws::{WsMethodRequest, WsRequest};
    use cdk_common::nut17::Kind;
    use cdk_common::nuts::{ProofState, PublicKey, State};
    use cdk_common::pub_sub::{Pubsub, Spec};
    use cdk_common::subscription::WalletParams;
    use cdk_common::ws_client::{from_websocket_stream, WsError, WsReceiver, WsSender};
    use cdk_common::CheckStateResponse;
    use futures::{SinkExt, StreamExt};
    use serde_json::json;
    use tokio::io::DuplexStream;
    use tokio::sync::Notify;
    use tokio::time::timeout;
    use tokio_tungstenite::tungstenite::protocol::{Message, Role};
    use tokio_tungstenite::WebSocketStream;

    use super::*;
    use crate::wallet::subscription::NotificationPayload;
    use crate::wallet::test_utils::{test_mint_url, MockMintConnector};

    /// A y value the NUT-17 proof-state filter parser accepts.
    const PROOF_Y: &str = "02194603ffa062682c4f10e2dfe8f53e17d5d0329db51c8d3935cc74a4c0e0d4cb";

    /// A `Pubsub` wired to a mock mint, holding the connector it answers from.
    struct Harness {
        pubsub: Pubsub<MintSubTopics>,
        connector: Arc<MockMintConnector>,
    }

    impl Harness {
        /// A mint that serves no websocket, which is the mock's default.
        fn new() -> Self {
            Self::build(None, false)
        }

        /// A mint this wallet will only reach over HTTP.
        fn http_only() -> Self {
            Self::build(None, true)
        }

        fn with_websocket_error(error: fn() -> WsError) -> Self {
            Self::build(Some(error), false)
        }

        fn build(error: Option<fn() -> WsError>, prefer_http: bool) -> Self {
            let connector = Arc::new(MockMintConnector::new());
            connector.set_standing_check_state_response(CheckStateResponse { states: vec![] });

            if let Some(error) = error {
                connector.set_websocket_error(error);
            }

            let bus = Arc::new(MintBus {
                connector: connector.clone(),
                mint_url: test_mint_url(),
            });

            let pubsub = Pubsub::builder(MintSubTopics::new_instance(()))
                .with_latest_cache()
                .with_bus(move |context| bus.connect(prefer_http, context))
                .build();

            Self { pubsub, connector }
        }

        fn subscribe(&self) -> cdk_common::pub_sub::ActiveSubscription<MintSubTopics> {
            self.pubsub
                .subscribe(WalletParams {
                    kind: Kind::ProofState,
                    filters: vec![PROOF_Y.to_string()],
                    id: Arc::new("bus-test".to_string()),
                })
                .expect("subscribe")
        }

        fn streams(&self) -> usize {
            self.connector.websocket_attempts()
        }

        fn polls(&self) -> usize {
            self.connector.check_state_requests().len()
        }
    }

    /// Wake-ups the bus let pass before it dialled the mint again.
    async fn wakes_until_the_next_attempt(harness: &Harness) -> usize {
        let before = harness.streams();

        for wake in 1..=32 {
            tokio::time::advance(POLL_INTERVAL).await;
            settle().await;

            if harness.streams() > before {
                return wake;
            }
        }

        panic!("the bus never dialled the mint again");
    }

    /// Let the bus task run to its next await point.
    async fn settle() {
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
    }

    /// An idle wallet holds no connection and wakes for nothing.
    ///
    /// The bus this replaced woke ten times a second per mint, for the life of
    /// the process, whether or not anything was subscribed.
    #[tokio::test(start_paused = true)]
    async fn nothing_is_opened_until_something_subscribes() {
        let harness = Harness::new();

        settle().await;
        tokio::time::advance(Duration::from_secs(60)).await;
        settle().await;

        assert_eq!(harness.streams(), 0);
        assert_eq!(harness.polls(), 0);

        let _subscription = harness.subscribe();
        settle().await;

        assert_eq!(harness.streams(), 1);
        assert_eq!(harness.polls(), 1);
    }

    /// A mint serving no websocket is polled, and not asked again for a while.
    #[tokio::test(start_paused = true)]
    async fn falls_back_to_polling_when_the_mint_serves_no_websocket() {
        let harness = Harness::new();
        let _subscription = harness.subscribe();

        settle().await;
        for _ in 0..3 {
            tokio::time::advance(POLL_INTERVAL).await;
            settle().await;
        }

        assert_eq!(
            harness.streams(),
            1,
            "a mint that serves no websocket must not be asked twice"
        );
        assert!(harness.polls() >= 3, "polled {} times", harness.polls());
    }

    /// A mint that served no stream is asked again once the reprobe elapses.
    ///
    /// A wallet in a browser cannot tell a mint with no websocket route from
    /// one that was merely full, so it must not retire the stream for good.
    #[tokio::test(start_paused = true)]
    async fn a_mint_that_served_no_stream_is_asked_again_much_later() {
        let harness = Harness::new();
        let _subscription = harness.subscribe();

        settle().await;
        assert_eq!(harness.streams(), 1, "the first attempt is immediate");

        tokio::time::advance(STREAM_UNSUPPORTED_REPROBE / 2).await;
        settle().await;
        assert_eq!(
            harness.streams(),
            1,
            "the mint was dialled again before the reprobe elapsed"
        );

        tokio::time::advance(STREAM_UNSUPPORTED_REPROBE).await;
        settle().await;
        assert_eq!(harness.streams(), 2, "the mint was never asked again");
    }

    /// A terminal failure is never retried, however long the bus runs.
    #[tokio::test(start_paused = true)]
    async fn a_terminal_stream_failure_is_not_retried() {
        let harness =
            Harness::with_websocket_error(|| WsError::Terminal("attestation failed".to_string()));
        let _subscription = harness.subscribe();

        settle().await;
        for _ in 0..5 {
            tokio::time::advance(POLL_INTERVAL).await;
            settle().await;
        }

        assert_eq!(harness.streams(), 1);
        assert!(harness.polls() >= 3);
    }

    /// A transient failure is retried, and the gap between attempts doubles.
    ///
    /// The loop wakes every `POLL_INTERVAL` to poll and retries the stream only
    /// once the backoff has elapsed, so with both at two seconds the attempts
    /// land on the 1st, 2nd, 4th and 8th wake-up: gaps of 2s, 4s and 8s.
    #[tokio::test(start_paused = true)]
    async fn transient_stream_failures_back_off() {
        let harness =
            Harness::with_websocket_error(|| WsError::Transient("disconnected".to_string()));
        let _subscription = harness.subscribe();

        settle().await;
        assert_eq!(harness.streams(), 1, "the first attempt is immediate");

        let mut attempts_at = Vec::new();
        for wake in 1..=8 {
            let before = harness.streams();
            tokio::time::advance(POLL_INTERVAL).await;
            settle().await;

            if harness.streams() > before {
                attempts_at.push(wake);
            }
        }

        assert_eq!(
            attempts_at,
            vec![1, 3, 7],
            "attempts landed on wake-ups {attempts_at:?}"
        );
        assert_eq!(harness.streams(), 4);
    }

    /// A socket that lasted drops the grown backoff back to the floor, and it
    /// does so every time: a wallet subscribed for hours is never left at the
    /// maximum gap by reconnects it recovered from long before.
    ///
    /// Each round grows the gap with failed connects first, so the reconnect
    /// landing on the next wake-up is the floor and not the gap in force.
    #[tokio::test(start_paused = true)]
    async fn a_socket_that_lasted_reconnects_at_the_floor() {
        let harness = Harness::with_websocket_error(|| {
            WsError::Transient("the test staged no socket".to_string())
        });

        let _subscription = harness.subscribe();
        settle().await;
        assert_eq!(harness.streams(), 1, "the first attempt is immediate");

        for round in 1..=3usize {
            wakes_until_the_next_attempt(&harness).await;
            let grown = wakes_until_the_next_attempt(&harness).await;
            assert!(grown > 1, "round {round}: the gap never grew");

            let (mint, pair) = socket_pair().await;
            harness.connector.set_websocket_pair(pair);
            wakes_until_the_next_attempt(&harness).await;
            answer_the_subscribe_hold_then_close(mint).await;

            assert_eq!(
                wakes_until_the_next_attempt(&harness).await,
                1,
                "round {round}: a socket that worked waited out a backoff it never earned"
            );
        }
    }

    /// A backoff that grew before the mint refused the stream says nothing
    /// about the mint the reprobe reaches, so the first transient failure after
    /// it waits the floor.
    #[tokio::test(start_paused = true)]
    async fn a_reprobe_forgets_the_backoff_grown_before_the_refusal() {
        let harness =
            Harness::with_websocket_error(|| WsError::Transient("disconnected".to_string()));
        let _subscription = harness.subscribe();

        settle().await;
        assert_eq!(harness.streams(), 1, "the first attempt is immediate");

        wakes_until_the_next_attempt(&harness).await;
        let grown = wakes_until_the_next_attempt(&harness).await;
        assert!(grown > 1, "the gap never grew");

        harness
            .connector
            .set_websocket_error(|| WsError::NotSupported("no route".to_string()));
        wakes_until_the_next_attempt(&harness).await;
        let refused_at = harness.streams();

        harness
            .connector
            .set_websocket_error(|| WsError::Transient("disconnected".to_string()));
        tokio::time::advance(STREAM_UNSUPPORTED_REPROBE).await;
        settle().await;
        assert_eq!(
            harness.streams(),
            refused_at + 1,
            "the mint was not asked again once the reprobe elapsed"
        );

        let wakes = wakes_until_the_next_attempt(&harness).await;
        assert_eq!(
            wakes, 1,
            "the retry after the reprobe waited out a backoff from before the refusal"
        );
    }

    /// A backoff elapses while the wallet holds no subscription, so a mint that
    /// was unreachable an hour ago is reached over the socket at once rather
    /// than polled over HTTP until a gap nobody waited on runs out.
    #[tokio::test(start_paused = true)]
    async fn the_backoff_elapses_while_the_wallet_is_idle() {
        let harness =
            Harness::with_websocket_error(|| WsError::Transient("disconnected".to_string()));
        let subscription = harness.subscribe();

        settle().await;
        tokio::time::advance(POLL_INTERVAL).await;
        settle().await;
        assert_eq!(
            harness.streams(),
            2,
            "the gap after the second failure is longer than one wake-up"
        );

        drop(subscription);
        settle().await;
        tokio::time::advance(MAX_BACKOFF).await;
        settle().await;

        let _resubscribed = harness.subscribe();
        settle().await;

        assert_eq!(
            harness.streams(),
            3,
            "the new subscriber was polled over HTTP for a gap that had elapsed"
        );
    }

    /// A refusal ages while the wallet holds no subscription too, so the next
    /// subscriber reaches the mint over the socket at once rather than after a
    /// round of polling.
    #[tokio::test(start_paused = true)]
    async fn the_reprobe_elapses_while_the_wallet_is_idle() {
        let harness = Harness::new();
        let subscription = harness.subscribe();

        settle().await;
        assert_eq!(harness.streams(), 1, "the first attempt is immediate");

        drop(subscription);
        tokio::time::advance(POLL_INTERVAL).await;
        settle().await;
        tokio::time::advance(STREAM_UNSUPPORTED_REPROBE).await;
        settle().await;
        assert_eq!(harness.streams(), 1, "an idle wallet dialled the mint");

        let _resubscribed = harness.subscribe();
        settle().await;

        assert_eq!(
            harness.streams(),
            2,
            "the new subscriber was polled over HTTP for a refusal that had expired"
        );
    }

    /// The wait doubles from the second failure on and stops at the cap,
    /// however long the mint stays unreachable.
    #[test]
    fn the_backoff_doubles_up_to_the_cap() {
        let waits =
            [0, 1, 2, 3, 4, 5, u32::MAX].map(|failures| StreamState::backoff(failures).as_secs());

        assert_eq!(waits, [2, 2, 4, 8, 16, 30, 30]);
    }

    /// A socket dropped before the mint answers anything is retried like a
    /// failed connect, so a mint or a proxy that accepts the upgrade and closes
    /// at once cannot hold a wallet in a two-second reconnect loop.
    #[tokio::test(start_paused = true)]
    async fn sockets_dropped_before_the_mint_answers_back_off() {
        let harness = Harness::with_websocket_error(|| {
            WsError::Transient("the test staged no socket".to_string())
        });
        harness.connector.set_websocket_pair(dropped_socket().await);

        let _subscription = harness.subscribe();

        settle().await;
        assert_eq!(harness.streams(), 1, "the first attempt is immediate");

        let mut attempts_at = Vec::new();
        for wake in 1..=7 {
            harness.connector.set_websocket_pair(dropped_socket().await);
            let before = harness.streams();
            tokio::time::advance(POLL_INTERVAL).await;
            settle().await;

            if harness.streams() > before {
                attempts_at.push(wake);
            }
        }

        assert_eq!(
            attempts_at,
            vec![1, 3, 7],
            "attempts landed on wake-ups {attempts_at:?}"
        );
    }

    /// A mint that answers the subscribe and closes at once is backed off like
    /// any other failure, because the socket carried nothing for long enough to
    /// count as a connection that worked.
    #[tokio::test(start_paused = true)]
    async fn sockets_closed_right_after_the_answer_back_off() {
        let (mint, pair) = socket_pair().await;
        let harness = Harness::with_websocket_error(|| {
            WsError::Transient("the test staged no socket".to_string())
        });
        harness.connector.set_websocket_pair(pair);

        let _subscription = harness.subscribe();

        settle().await;
        assert_eq!(harness.streams(), 1, "the first attempt is immediate");
        answer_the_subscribe_then_close(mint).await;

        let mut attempts_at = Vec::new();
        for wake in 1..=7 {
            let (mint, pair) = socket_pair().await;
            harness.connector.set_websocket_pair(pair);

            let before = harness.streams();
            tokio::time::advance(POLL_INTERVAL).await;
            settle().await;

            if harness.streams() > before {
                attempts_at.push(wake);
                answer_the_subscribe_then_close(mint).await;
            }
        }

        assert_eq!(
            attempts_at,
            vec![1, 3, 7],
            "attempts landed on wake-ups {attempts_at:?}"
        );
    }

    /// The bus polls exactly what is subscribed, so many subscribers to one
    /// topic cost one upstream ask.
    #[tokio::test(start_paused = true)]
    async fn polling_asks_for_each_subscribed_topic_once() {
        let harness = Harness::new();
        let first = harness.subscribe();
        let second = harness.subscribe();

        settle().await;
        tokio::time::advance(POLL_INTERVAL).await;
        settle().await;

        let asked = harness.connector.check_state_requests();
        assert!(!asked.is_empty(), "the bus never polled");
        for request in asked {
            assert_eq!(request.ys.len(), 1, "polled {:?}", request.ys);
        }

        drop(first);
        drop(second);
    }

    /// An in-memory WebSocket: the mint's end, and the pair the connector hands
    /// the bus when it dials.
    async fn socket_pair() -> (WebSocketStream<DuplexStream>, (WsSender, WsReceiver)) {
        let (wallet_io, mint_io) = tokio::io::duplex(64 * 1024);
        let wallet = WebSocketStream::from_raw_socket(wallet_io, Role::Client, None).await;
        let mint = WebSocketStream::from_raw_socket(mint_io, Role::Server, None).await;

        (mint, from_websocket_stream(wallet))
    }

    /// A socket the mint is already gone from, so an attempt connects and
    /// then fails.
    async fn dropped_socket() -> (WsSender, WsReceiver) {
        let (mint, pair) = socket_pair().await;
        drop(mint);

        pair
    }

    /// Answer the wallet's subscribe request and then close the socket, so the
    /// attempt counts as one that failed before it was worth anything.
    ///
    /// The mint closes with a handshake rather than a reset, because a reset
    /// reaches the wallet as a protocol error, which is terminal and retires
    /// the stream instead of retrying it.
    async fn answer_the_subscribe_then_close(mut mint: WebSocketStream<DuplexStream>) {
        answer_the_subscribe(&mut mint).await;
        close_the_socket(mint).await;
    }

    /// Answer the subscribe, hold the socket past [`HEALTHY_FOR`], and then
    /// close it, so the attempt counts as a connection that worked.
    async fn answer_the_subscribe_hold_then_close(mut mint: WebSocketStream<DuplexStream>) {
        answer_the_subscribe(&mut mint).await;

        tokio::time::advance(HEALTHY_FOR).await;
        settle().await;

        close_the_socket(mint).await;
    }

    async fn answer_the_subscribe(mint: &mut WebSocketStream<DuplexStream>) {
        let request = next_request(mint).await;
        let WsMethodRequest::Subscribe(params) = request.method else {
            panic!("the wallet's first frame must be a subscribe");
        };

        send(mint, subscribe_ok(request.id, &params.id)).await;
        settle().await;
    }

    async fn close_the_socket(mut mint: WebSocketStream<DuplexStream>) {
        mint.close(None)
            .await
            .expect("the wallet's end is still open");
        settle().await;
    }

    /// The next request the wallet puts on the socket.
    async fn next_request(mint: &mut WebSocketStream<DuplexStream>) -> WsRequest<Arc<String>> {
        let frame = match timeout(Duration::from_secs(5), mint.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => text.to_string(),
            other => panic!("expected a text frame, got {other:?}"),
        };

        serde_json::from_str(&frame).expect("a NUT-17 request")
    }

    /// The next frame on the mint's end, or `None` once the socket is done.
    async fn next_frame(mint: &mut WebSocketStream<DuplexStream>) -> Option<Message> {
        match timeout(Duration::from_secs(5), mint.next()).await {
            Ok(Some(Ok(frame))) => Some(frame),
            Ok(None) => None,
            other => panic!("expected a frame or the end of the socket, got {other:?}"),
        }
    }

    async fn send(mint: &mut WebSocketStream<DuplexStream>, frame: String) {
        mint.send(Message::Text(frame.into()))
            .await
            .expect("the wallet's end is still open");
    }

    /// The mint's answer to a subscribe request.
    fn subscribe_ok(id: usize, sub_id: &str) -> String {
        json!({
            "jsonrpc": "2.0",
            "result": { "status": "OK", "subId": sub_id },
            "id": id
        })
        .to_string()
    }

    /// A proof state notification for the y this harness subscribes to.
    fn proof_state_notification(sub_id: &str) -> String {
        json!({
            "jsonrpc": "2.0",
            "method": "subscribe",
            "params": {
                "subId": sub_id,
                "payload": { "Y": PROOF_Y, "state": "UNSPENT", "witness": null }
            }
        })
        .to_string()
    }

    /// A wallet configured for HTTP opens no socket, whatever the mint serves.
    #[tokio::test(start_paused = true)]
    async fn prefer_http_opens_no_websocket() {
        let harness = Harness::http_only();
        let _subscription = harness.subscribe();

        settle().await;
        for _ in 0..3 {
            tokio::time::advance(POLL_INTERVAL).await;
            settle().await;
        }

        assert_eq!(harness.streams(), 0, "prefer_http must open no websocket");
        assert!(harness.polls() >= 3, "polled {} times", harness.polls());
    }

    /// What the mint sends on the socket reaches a subscriber, and dropping the
    /// last subscriber unsubscribes upstream.
    ///
    /// The frame builders and the frame handler have unit tests of their own.
    /// This is the one test that runs the whole loop over a real WebSocket.
    #[tokio::test(start_paused = true)]
    async fn a_notification_on_the_socket_reaches_the_subscriber() {
        let (mut mint, pair) = socket_pair().await;
        let harness = Harness::new();
        harness.connector.set_websocket_pair(pair);

        let mut subscription = harness.subscribe();
        settle().await;

        let request = next_request(&mut mint).await;
        let WsMethodRequest::Subscribe(params) = request.method else {
            panic!("the wallet's first frame must be a subscribe");
        };
        assert_eq!(params.kind, Kind::ProofState);
        assert_eq!(params.filters, vec![PROOF_Y.to_string()]);

        send(&mut mint, subscribe_ok(request.id, &params.id)).await;
        send(&mut mint, proof_state_notification(&params.id)).await;

        let event = timeout(Duration::from_secs(5), subscription.recv())
            .await
            .expect("an event before the timeout")
            .expect("the subscription outlives its first event");

        match event.into_inner() {
            NotificationPayload::ProofState(state) => {
                assert_eq!(state.y.to_string(), PROOF_Y);
            }
            other => panic!("expected a proof state, got {other:?}"),
        }

        drop(subscription);
        settle().await;

        let request = next_request(&mut mint).await;
        let WsMethodRequest::Unsubscribe(unsubscribe) = request.method else {
            panic!("dropping the last subscriber must unsubscribe upstream");
        };
        assert_eq!(unsubscribe.sub_id, params.id);

        assert!(
            matches!(next_frame(&mut mint).await, Some(Message::Close(_)) | None),
            "the socket outlived the last subscriber"
        );
    }

    /// An `ActiveSubscription` can outlive the `Pubsub` that made it, which
    /// fires shutdown while demand is still non-empty. Polling has to stop
    /// anyway: the owner is gone, and `BusContext::shutdown` says so.
    ///
    /// The subscription that outlives it still hands over the event it holds,
    /// and then ends, so a wallet caller awaiting it is released rather than
    /// parked on a mint nothing is connected to any more.
    #[tokio::test(start_paused = true)]
    async fn dropping_the_pubsub_stops_the_polling_bus() {
        let harness = Harness::new();
        let mut subscription = harness.subscribe();

        settle().await;
        tokio::time::advance(POLL_INTERVAL).await;
        settle().await;
        assert!(harness.polls() >= 1, "the bus never polled");

        let Harness { pubsub, connector } = harness;
        pubsub
            .publish_now(ProofState {
                y: PublicKey::from_str(PROOF_Y).expect("a valid y"),
                state: State::Unspent,
                witness: None,
            })
            .expect("publish");
        drop(pubsub);
        settle().await;

        let polled = connector.check_state_requests().len();
        for _ in 0..5 {
            tokio::time::advance(POLL_INTERVAL).await;
            settle().await;
        }

        assert_eq!(
            connector.check_state_requests().len(),
            polled,
            "the bus kept polling after its Pubsub was dropped"
        );

        let queued = timeout(Duration::from_secs(5), subscription.recv())
            .await
            .expect("the queued event before the timeout")
            .expect("the subscription outlives the Pubsub");

        match queued.into_inner() {
            NotificationPayload::ProofState(state) => {
                assert_eq!(state.y.to_string(), PROOF_Y);
            }
            other => panic!("expected a proof state, got {other:?}"),
        }

        assert!(
            timeout(Duration::from_secs(5), subscription.recv())
                .await
                .expect("the subscription never ended")
                .is_none(),
            "the subscription kept waiting for a Pubsub that is gone"
        );
    }

    /// Shutdown while the stream is up ends the supervisor rather than letting
    /// it dial the mint again for an owner that is gone.
    #[tokio::test(start_paused = true)]
    async fn dropping_the_pubsub_stops_the_streaming_bus() {
        let (mut mint, pair) = socket_pair().await;
        let harness = Harness::new();
        harness.connector.set_websocket_pair(pair);

        let subscription = harness.subscribe();
        settle().await;

        let request = next_request(&mut mint).await;
        let WsMethodRequest::Subscribe(params) = request.method else {
            panic!("the wallet's first frame must be a subscribe");
        };
        send(&mut mint, subscribe_ok(request.id, &params.id)).await;
        settle().await;

        let Harness { pubsub, connector } = harness;
        drop(pubsub);
        settle().await;

        for _ in 0..5 {
            tokio::time::advance(POLL_INTERVAL).await;
            settle().await;
        }

        assert_eq!(
            connector.websocket_attempts(),
            1,
            "the bus dialled the mint again after shutdown"
        );
        assert!(
            connector.check_state_requests().is_empty(),
            "the bus polled the mint after shutdown"
        );

        drop(subscription);
    }

    /// Shutdown during the connect phase abandons it, so a mint is never
    /// dialled and subscribed on behalf of an owner that is already gone.
    ///
    /// Resolving the auth headers can ask the auth wallet to mint a blind
    /// token, which is why this phase is raced rather than left to finish.
    #[tokio::test(start_paused = true)]
    async fn shutdown_during_the_connect_phase_subscribes_to_nothing() {
        let (mut mint, pair) = socket_pair().await;
        let harness = Harness::new();
        let gate = Arc::new(Notify::new());
        harness.connector.set_websocket_connect_gate(gate.clone());
        harness.connector.set_websocket_pair(pair);

        let subscription = harness.subscribe();
        settle().await;
        assert_eq!(harness.streams(), 1, "the bus never reached the connect");

        let Harness { pubsub, connector } = harness;
        drop(pubsub);
        settle().await;

        gate.notify_waiters();
        settle().await;

        assert!(
            timeout(Duration::from_secs(1), mint.next()).await.is_err(),
            "the wallet subscribed on a connection it opened after shutdown"
        );
        assert!(
            connector.check_state_requests().is_empty(),
            "the bus polled the mint after shutdown"
        );

        drop(subscription);
    }

    /// A topic re-demanded before the stream wakes is subscribed again.
    ///
    /// The drop and the subscribe coalesce in the demand set, so without the
    /// epoch the loop sees nothing to do: the new subscriber holds no state, the
    /// cache forgot what the retired one was told, and a quote that is already
    /// final sends no further event.
    #[tokio::test(start_paused = true)]
    async fn a_topic_re_demanded_before_the_stream_wakes_is_subscribed_again() {
        let (mut mint, pair) = socket_pair().await;
        let harness = Harness::new();
        harness.connector.set_websocket_pair(pair);

        let subscription = harness.subscribe();
        settle().await;

        let request = next_request(&mut mint).await;
        let WsMethodRequest::Subscribe(first) = request.method else {
            panic!("the wallet's first frame must be a subscribe");
        };
        send(&mut mint, subscribe_ok(request.id, &first.id)).await;
        settle().await;

        drop(subscription);
        let _resubscribed = harness.subscribe();
        settle().await;

        let request = next_request(&mut mint).await;
        let WsMethodRequest::Unsubscribe(unsubscribe) = request.method else {
            panic!("the retired subscription must be dropped upstream");
        };
        assert_eq!(unsubscribe.sub_id, first.id);

        let request = next_request(&mut mint).await;
        let WsMethodRequest::Subscribe(second) = request.method else {
            panic!("the new subscriber must be subscribed upstream again");
        };
        assert_eq!(second.kind, first.kind);
        assert_eq!(second.filters, first.filters);
        assert_ne!(second.id, first.id);

        assert_eq!(
            harness.streams(),
            1,
            "the socket was dropped instead of carrying the new subscription"
        );
    }

    /// A subscriber arriving after the socket closed reopens it at once, which
    /// is only true of a bus parked on demand rather than on its next poll.
    #[tokio::test(start_paused = true)]
    async fn a_new_subscriber_reopens_the_socket_at_once() {
        let (mut mint, pair) = socket_pair().await;
        let harness = Harness::new();
        harness.connector.set_websocket_pair(pair);

        let subscription = harness.subscribe();
        settle().await;

        let request = next_request(&mut mint).await;
        let WsMethodRequest::Subscribe(params) = request.method else {
            panic!("the wallet's first frame must be a subscribe");
        };
        send(&mut mint, subscribe_ok(request.id, &params.id)).await;
        settle().await;

        drop(subscription);
        settle().await;
        assert_eq!(harness.streams(), 1);

        let (_second_mint, second_pair) = socket_pair().await;
        harness.connector.set_websocket_pair(second_pair);

        let _resubscribed = harness.subscribe();
        settle().await;

        assert_eq!(
            harness.streams(),
            2,
            "the bus sat out its poll interval instead of taking the new subscriber"
        );
    }
}
