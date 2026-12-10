//! Endpoint identity, discovery, and lifecycle.

use std::{fmt, sync::Arc};

use iroh::{
    address_lookup::{memory::MemoryLookup, DnsAddressLookup, PkarrResolver},
    endpoint::{presets, Builder, QuicTransportConfig, VarInt},
    Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey,
};
use tokio::sync::OnceCell;

use crate::{
    address::peer_fingerprint, config::DiscoveryMode, metrics::MetricsInner, pool::ConnectionPool,
    EndpointTicket, Error, IrohConfig, MetricsSnapshot,
};

#[derive(Debug)]
struct NodeInner {
    endpoint: Endpoint,
    lookup: MemoryLookup,
    config: IrohConfig,
    role: EndpointRole,
    pool: ConnectionPool,
    metrics: Arc<MetricsInner>,
    self_dial_endpoint: OnceCell<Endpoint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndpointRole {
    Client,
    Server,
}

/// A clone-shared Iroh endpoint with explicit identity and discovery lifecycle.
#[derive(Clone)]
pub struct IrohNode {
    inner: Arc<NodeInner>,
}

impl IrohNode {
    /// Creates a listener-capable endpoint with a newly generated ephemeral identity.
    pub async fn ephemeral(config: IrohConfig) -> Result<Self, Error> {
        Self::bind(config, None, EndpointRole::Server).await
    }

    /// Creates an outgoing-only endpoint with a newly generated ephemeral identity.
    ///
    /// N0 clients resolve mint addresses and may use relays for reachability, but
    /// do not publish their own address.
    pub async fn client(config: IrohConfig) -> Result<Self, Error> {
        Self::bind(config, None, EndpointRole::Client).await
    }

    /// Creates an endpoint with an operator-provided persistent identity.
    pub async fn persistent(config: IrohConfig, secret_key: SecretKey) -> Result<Self, Error> {
        Self::bind(config, Some(secret_key), EndpointRole::Server).await
    }

    async fn bind(
        config: IrohConfig,
        secret_key: Option<SecretKey>,
        role: EndpointRole,
    ) -> Result<Self, Error> {
        validate_config(&config)?;
        let lookup = static_lookup(&config);
        let builder = discovery_builder(&config, role);
        Self::finish_bind(config, secret_key, lookup, builder, role).await
    }

    async fn finish_bind(
        config: IrohConfig,
        secret_key: Option<SecretKey>,
        lookup: MemoryLookup,
        builder: Builder,
        role: EndpointRole,
    ) -> Result<Self, Error> {
        let endpoint = bind_endpoint(&config, secret_key, &lookup, builder, role).await?;
        let metrics = Arc::new(MetricsInner::default());
        metrics.set_online(true);
        let pool = ConnectionPool::new(
            config.timeouts,
            config.limits.max_pooled_connections,
            metrics.clone(),
        );
        tracing::info!(peer = %endpoint.id().fmt_short(), discovery = ?config.discovery, "Iroh endpoint online");
        Ok(Self {
            inner: Arc::new(NodeInner {
                endpoint,
                lookup,
                config,
                role,
                pool,
                metrics,
                self_dial_endpoint: OnceCell::new(),
            }),
        })
    }

    #[cfg(test)]
    async fn persistent_with_test_relay(
        config: IrohConfig,
        secret_key: SecretKey,
        relay_map: iroh::RelayMap,
        role: EndpointRole,
    ) -> Result<Self, Error> {
        validate_config(&config)?;
        let lookup = static_lookup(&config);
        let builder = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Custom(relay_map))
            .clear_address_lookup()
            .ca_tls_config(iroh::tls::CaTlsConfig::insecure_skip_verify());
        Self::finish_bind(config, Some(secret_key), lookup, builder, role).await
    }

    /// Returns the authenticated endpoint ID.
    pub fn endpoint_id(&self) -> EndpointId {
        self.inner.endpoint.id()
    }

    /// Returns the currently advertised endpoint addresses.
    pub fn endpoint_addr(&self) -> EndpointAddr {
        self.inner.endpoint.addr()
    }

    /// Returns a standard bootstrap ticket for this endpoint's current address.
    pub fn endpoint_ticket(&self) -> EndpointTicket {
        self.endpoint_addr().into()
    }

    /// Adds or refreshes out-of-band address information for a peer.
    pub fn add_ticket(&self, ticket: EndpointTicket) {
        self.inner
            .lookup
            .add_endpoint_info(ticket.endpoint_addr().clone());
    }

    /// Returns a point-in-time bounded-cardinality metrics snapshot.
    pub fn metrics(&self) -> MetricsSnapshot {
        let discovery_mode = match &self.inner.config.discovery {
            DiscoveryMode::N0 => "n0",
            DiscoveryMode::Static => "static",
            DiscoveryMode::Custom { .. } => "custom",
        };
        self.inner.metrics.snapshot(discovery_mode)
    }

    /// Gracefully closes this endpoint and all of its connections.
    pub async fn close(&self) {
        if let Some(self_dial_endpoint) = self.inner.self_dial_endpoint.get() {
            self_dial_endpoint.close().await;
        }
        self.inner.metrics.set_online(false);
        self.inner.endpoint.close().await;
    }

    /// Returns an endpoint capable of dialing `target`.
    ///
    /// Iroh endpoints cannot connect to their own endpoint ID. Federation
    /// protocols deliberately send the same signed request to every member,
    /// including the local member, so that case uses one lazy internal
    /// companion endpoint. The advertised persistent identity and the shared
    /// connection pool remain unchanged for all remote traffic.
    pub(crate) async fn dial_endpoint(&self, target: EndpointId) -> Result<&Endpoint, Error> {
        if target != self.endpoint_id() {
            return Ok(&self.inner.endpoint);
        }
        self.inner
            .self_dial_endpoint
            .get_or_try_init(|| async {
                let mut config = self.inner.config.clone();
                config.bind_addr = None;
                let lookup = static_lookup(&config);
                lookup.add_endpoint_info(self.endpoint_addr());
                let builder = discovery_builder(&config, EndpointRole::Client);
                bind_endpoint(&config, None, &lookup, builder, EndpointRole::Client).await
            })
            .await
    }

    #[cfg(any(test, feature = "server"))]
    pub(crate) fn endpoint(&self) -> &Endpoint {
        &self.inner.endpoint
    }

    pub(crate) fn config(&self) -> &IrohConfig {
        &self.inner.config
    }

    pub(crate) fn pool(&self) -> &ConnectionPool {
        &self.inner.pool
    }

    pub(crate) fn metrics_inner(&self) -> Arc<MetricsInner> {
        self.inner.metrics.clone()
    }
}

fn discovery_builder(config: &IrohConfig, role: EndpointRole) -> Builder {
    let builder = match (&config.discovery, role) {
        (DiscoveryMode::N0, EndpointRole::Server) => Endpoint::builder(presets::N0),
        (DiscoveryMode::N0, EndpointRole::Client) => Endpoint::builder(presets::Minimal)
            .relay_mode(iroh::endpoint::default_relay_mode())
            .clear_address_lookup()
            .address_lookup(PkarrResolver::n0_dns())
            .address_lookup(DnsAddressLookup::n0_dns()),
        (DiscoveryMode::Static, _) => Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .clear_address_lookup(),
        (DiscoveryMode::Custom { relay_urls }, _) => Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::custom(relay_urls.clone()))
            .clear_address_lookup(),
    };
    #[cfg(target_os = "android")]
    let builder = builder.dns_resolver(crate::android_dns::system_dns_resolver());
    builder
}

async fn bind_endpoint(
    config: &IrohConfig,
    secret_key: Option<SecretKey>,
    lookup: &MemoryLookup,
    mut builder: Builder,
    role: EndpointRole,
) -> Result<Endpoint, Error> {
    builder = builder.address_lookup(lookup.clone());
    builder = builder.alpns(vec![crate::protocol::ALPN.to_vec()]);
    let incoming_streams = match role {
        EndpointRole::Client => 0,
        EndpointRole::Server => {
            u32::try_from(config.limits.max_streams_per_connection).map_err(|error| {
                tracing::debug!(error = %error, "max_streams_per_connection overflows u32");
                Error::Endpoint
            })?
        }
    };
    let transport_config = QuicTransportConfig::builder()
        .max_concurrent_bidi_streams(VarInt::from_u32(incoming_streams))
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .build();
    builder = builder.transport_config(transport_config);
    if let Some(bind_addr) = config.bind_addr {
        builder = apply_bind_addr(builder, bind_addr)?;
    }
    if let Some(secret_key) = secret_key {
        builder = builder.secret_key(secret_key);
    }
    builder.bind().await.map_err(|error| {
        tracing::debug!(error = %error, "failed to bind Iroh endpoint");
        Error::Endpoint
    })
}

fn static_lookup(config: &IrohConfig) -> MemoryLookup {
    let lookup = MemoryLookup::new();
    for ticket in &config.static_tickets {
        lookup.add_endpoint_info(ticket.endpoint_addr().clone());
    }
    lookup
}

fn apply_bind_addr(builder: Builder, bind_addr: std::net::SocketAddr) -> Result<Builder, Error> {
    builder.bind_addr(bind_addr).map_err(|error| {
        tracing::debug!(error = %error, "failed to apply Iroh bind_addr");
        Error::Endpoint
    })
}

fn validate_config(config: &IrohConfig) -> Result<(), Error> {
    let limits = config.limits;
    let timeouts = config.timeouts;
    let invalid = [
        (
            limits.max_connections == 0,
            "limits.max_connections",
            "must be non-zero",
        ),
        (
            limits.max_pooled_connections == 0,
            "limits.max_pooled_connections",
            "must be non-zero",
        ),
        (
            limits.max_connections_per_peer == 0,
            "limits.max_connections_per_peer",
            "must be non-zero",
        ),
        (
            limits.max_streams == 0,
            "limits.max_streams",
            "must be non-zero",
        ),
        (
            limits.max_streams_per_connection == 0,
            "limits.max_streams_per_connection",
            "must be non-zero",
        ),
        (
            limits.max_header_bytes < 8_192,
            "limits.max_header_bytes",
            "must be at least 8192 bytes",
        ),
        (
            limits.max_request_body_bytes == 0,
            "limits.max_request_body_bytes",
            "must be non-zero",
        ),
        (
            limits.max_response_body_bytes == 0,
            "limits.max_response_body_bytes",
            "must be non-zero",
        ),
        (
            timeouts.connect.is_zero(),
            "timeouts.connect",
            "must be non-zero",
        ),
        (
            timeouts.stream_open.is_zero(),
            "timeouts.stream_open",
            "must be non-zero",
        ),
        (
            timeouts.response_headers.is_zero(),
            "timeouts.response_headers",
            "must be non-zero",
        ),
        (
            timeouts.body_progress.is_zero(),
            "timeouts.body_progress",
            "must be non-zero",
        ),
        (
            timeouts.request.is_zero(),
            "timeouts.request",
            "must be non-zero",
        ),
        (
            timeouts.connection_idle.is_zero(),
            "timeouts.connection_idle",
            "must be non-zero",
        ),
        (
            timeouts.shutdown.is_zero(),
            "timeouts.shutdown",
            "must be non-zero",
        ),
        (
            matches!(&config.discovery, DiscoveryMode::Custom { relay_urls } if relay_urls.is_empty()),
            "discovery.relay_urls",
            "custom discovery requires at least one relay URL",
        ),
    ];
    if let Some((_, field, reason)) = invalid.into_iter().find(|(failed, _, _)| *failed) {
        tracing::debug!(field, reason, "invalid Iroh configuration");
        return Err(Error::Endpoint);
    }
    Ok(())
}

impl fmt::Debug for IrohNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IrohNode")
            .field("peer", &peer_fingerprint(self.endpoint_id()))
            .field("role", &self.inner.role)
            .field("discovery", &self.inner.config.discovery)
            .field("online", &self.metrics().endpoint_online)
            .finish()
    }
}

#[cfg(all(test, feature = "server"))]
mod tests {
    use std::{
        net::SocketAddr,
        time::{Duration, Instant},
    };

    use axum::{routing::get, Router};
    use iroh::{EndpointAddr, TransportAddr};

    use super::*;
    use crate::{IrohClient, IrohServer};

    #[test]
    fn config_debug_redacts_addresses_and_tickets() {
        let relay: iroh::RelayUrl = "https://relay.example.invalid"
            .parse()
            .expect("valid relay URL");
        let config = IrohConfig {
            discovery: DiscoveryMode::Custom {
                relay_urls: vec![relay],
            },
            bind_addr: Some("127.0.0.1:9000".parse().expect("valid address")),
            ..IrohConfig::default()
        };
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("relay.example"));
        assert!(!rendered.contains("127.0.0.1"));
        assert!(rendered.contains("relay_count: 1"));
        assert!(rendered.contains("has_explicit_bind: true"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn relay_bootstrap_migrates_direct_and_survives_relay_loss() {
        let file_descriptors_before = file_descriptor_count();
        let (relay_map, _relay_url, relay_server) = iroh::test_utils::run_relay_server()
            .await
            .expect("test relay starts");
        let loopback: SocketAddr = "127.0.0.1:0".parse().expect("loopback address");
        let server_node = IrohNode::persistent_with_test_relay(
            IrohConfig::static_only().with_bind_addr(loopback),
            SecretKey::generate(),
            relay_map.clone(),
            EndpointRole::Server,
        )
        .await
        .expect("server endpoint");
        server_node.endpoint().online().await;
        let full_addr = server_node.endpoint_addr();
        let relay_only_addr = EndpointAddr::from_parts(
            server_node.endpoint_id(),
            full_addr
                .addrs
                .iter()
                .filter(|address| matches!(address, TransportAddr::Relay(_)))
                .cloned(),
        );
        assert!(relay_only_addr.addrs.iter().all(TransportAddr::is_relay));
        assert!(!relay_only_addr.addrs.is_empty());

        let client_node = IrohNode::persistent_with_test_relay(
            IrohConfig {
                static_tickets: vec![relay_only_addr.into()],
                bind_addr: Some(loopback),
                ..IrohConfig::static_only()
            },
            SecretKey::generate(),
            relay_map,
            EndpointRole::Client,
        )
        .await
        .expect("client endpoint");
        client_node.endpoint().online().await;
        let server = IrohServer::start(
            server_node.clone(),
            Router::new().route("/relay", get(|| async { "relay-to-direct" })),
        );
        let relay_bytes_before = relay_server.metrics().server.bytes_sent.get()
            + relay_server.metrics().server.bytes_recv.get();
        let connection_started = Instant::now();
        let connection = client_node
            .pool()
            .connect(client_node.endpoint(), server_node.endpoint_id())
            .await
            .expect("relay bootstrap connection");
        let connection_setup = connection_started.elapsed();
        assert!(connection.paths().iter().any(|path| path.is_relay()));
        assert_eq!(client_node.metrics().relay_connections, 1);

        let client = IrohClient::new(client_node.clone());
        let url = url::Url::parse(&format!("iroh://{}/relay", server_node.endpoint_id()))
            .expect("Iroh URL");
        let relay_request_started = Instant::now();
        assert_eq!(
            client
                .get_raw(url.clone(), None)
                .await
                .expect("relay request")
                .text()
                .await
                .expect("relay response"),
            "relay-to-direct"
        );
        let relay_request = relay_request_started.elapsed();
        let relay_bytes_after = relay_server.metrics().server.bytes_sent.get()
            + relay_server.metrics().server.bytes_recv.get();
        assert!(relay_bytes_after > relay_bytes_before);

        client_node.add_ticket(full_addr.into());
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if connection
                    .paths()
                    .iter()
                    .any(|path| path.is_selected() && !path.is_relay())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("connection migrates to a direct path");

        drop(relay_server);
        let direct_request_started = Instant::now();
        assert_eq!(
            client
                .get_raw(url, None)
                .await
                .expect("direct request after relay loss")
                .text()
                .await
                .expect("direct response"),
            "relay-to-direct"
        );
        let direct_request = direct_request_started.elapsed();
        let peak_file_descriptors = file_descriptor_count();

        server.shutdown().await.expect("server shutdown");
        client_node.close().await;
        let file_descriptors_after = file_descriptor_count();
        let file_descriptors_before = file_descriptor_text(file_descriptors_before);
        let peak_file_descriptors = file_descriptor_text(peak_file_descriptors);
        let file_descriptors_after = file_descriptor_text(file_descriptors_after);
        eprintln!(
            "iroh relay evidence: setup_us={} relay_request_us={} direct_request_us={} relay_bytes={} fd_before={file_descriptors_before} fd_peak={peak_file_descriptors} fd_after={file_descriptors_after}",
            connection_setup.as_micros(),
            relay_request.as_micros(),
            direct_request.as_micros(),
            relay_bytes_after - relay_bytes_before,
        );
    }

    fn file_descriptor_count() -> Option<usize> {
        ["/proc/self/fd", "/dev/fd"]
            .into_iter()
            .find_map(|path| std::fs::read_dir(path).ok().map(Iterator::count))
    }

    fn file_descriptor_text(count: Option<usize>) -> String {
        count.map_or_else(|| "unavailable".to_owned(), |count| count.to_string())
    }
}
