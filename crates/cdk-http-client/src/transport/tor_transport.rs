//! Tor transport implementation (non-wasm32 only)

use core::fmt;
use std::sync::{Arc, OnceLock};

use arti_client::{TorClient, TorClientConfig};
use async_trait::async_trait;
use bytes::Bytes;
use cashu::nuts::nut22::AuthToken;
#[cfg(feature = "bip353")]
use dnssec_prover::query::{ProofBuilder, QueryBuf};
#[cfg(feature = "bip353")]
use dnssec_prover::rr::TXT_TYPE;
use http::header::{self, HeaderName, HeaderValue};
use http::{Method, Request};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use rustls_pki_types::ServerName;
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::OnceCell;
use tokio_rustls::TlsConnector;
use url::Url;

use crate::transport::Transport;
use crate::{HttpError, RawResponse};

/// Fixed-size pool size.
pub const DEFAULT_TOR_POOL_SIZE: usize = 5;

static TLS_CONNECTOR: OnceLock<Result<TlsConnector, String>> = OnceLock::new();

#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn load_root_store() -> rustls::RootCertStore {
    let mut root_store = rustls::RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();

    for err in &native.errors {
        tracing::warn!("Failed to load a native root certificate: {err}");
    }

    let (added, ignored) = root_store.add_parsable_certificates(native.certs);
    if ignored > 0 {
        tracing::debug!("Ignored {ignored} unparsable native root certificate(s)");
    }

    if added == 0 {
        tracing::warn!("No native root certificates found; falling back to bundled webpki-roots");
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }

    root_store
}

#[cfg(any(target_os = "ios", target_os = "android"))]
fn load_root_store() -> rustls::RootCertStore {
    let mut root_store = rustls::RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    root_store
}

fn build_tls_config() -> Result<rustls::ClientConfig, String> {
    let root_store = load_root_store();

    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| e.to_string())?
    .with_root_certificates(root_store)
    .with_no_client_auth();

    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    // Do not carry TLS session state across isolated Tor circuits.
    config.resumption = rustls::client::Resumption::disabled();

    Ok(config)
}

fn tls_connector() -> Result<TlsConnector, HttpError> {
    let result = TLS_CONNECTOR.get_or_init(|| {
        let config = build_tls_config()?;
        Ok(TlsConnector::from(Arc::new(config)))
    });

    result.clone().map_err(HttpError::Other)
}

#[derive(Debug, PartialEq, Eq)]
struct RequestEndpoint {
    connect_host: String,
    port: u16,
    host_header: String,
    path_and_query: String,
    use_tls: bool,
}

fn extract_endpoint(url: &Url) -> Result<RequestEndpoint, HttpError> {
    let (use_tls, default_port) = match url.scheme() {
        "http" => (false, 80),
        "https" => (true, 443),
        scheme => {
            return Err(HttpError::Other(format!(
                "Unsupported URL scheme for Tor transport: {scheme}"
            )));
        }
    };

    let raw_host = url
        .host_str()
        .ok_or_else(|| HttpError::Other("URL must include a host".to_owned()))?;

    let port = url.port().unwrap_or(default_port);

    // `url::Url::host_str()` wraps IPv6 addresses in brackets (e.g. `[::1]`),
    // which HTTP `Host` headers expect but `TorClient::connect` and
    // `rustls_pki_types::ServerName` expect without brackets.
    let connect_host = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host)
        .to_owned();

    let host_header = if port == default_port {
        raw_host.to_owned()
    } else {
        format!("{raw_host}:{port}")
    };

    let path_and_query = match url.query() {
        Some(query) => format!("{}?{}", url.path(), query),
        None => url.path().to_owned(),
    };

    Ok(RequestEndpoint {
        connect_host,
        port,
        host_header,
        path_and_query,
        use_tls,
    })
}

fn build_http_request(
    method: Method,
    endpoint: &RequestEndpoint,
    auth: Option<AuthToken>,
    body: Option<(Vec<u8>, &'static str)>,
    accept: &'static str,
) -> Result<Request<Full<Bytes>>, HttpError> {
    let builder = Request::builder()
        .method(method)
        .uri(&endpoint.path_and_query)
        .header(header::HOST, &endpoint.host_header)
        .header(header::ACCEPT, accept)
        .header(header::CONNECTION, "close");

    let mut req = match body {
        Some((body, content_type)) => builder
            .header(header::CONTENT_TYPE, content_type)
            .body(Full::new(Bytes::from(body)))
            .map_err(|e| HttpError::Other(e.to_string()))?,
        None => builder
            .body(Full::new(Bytes::new()))
            .map_err(|e| HttpError::Other(e.to_string()))?,
    };

    if let Some(auth) = auth {
        let key = auth.header_key();
        let val = auth.to_string();
        req.headers_mut().insert(
            HeaderName::from_bytes(key.as_bytes()).map_err(|e| HttpError::Other(e.to_string()))?,
            HeaderValue::from_str(&val).map_err(|e| HttpError::Other(e.to_string()))?,
        );
    }

    Ok(req)
}

async fn send_http1_request<S>(
    stream: S,
    req: Request<Full<Bytes>>,
) -> Result<RawResponse, HttpError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| HttpError::Connection(e.to_string()))?;

    tokio::spawn(async move {
        if let Err(err) = conn.await {
            tracing::debug!("Tor HTTP/1.1 connection error: {}", err);
        }
    });

    let resp = sender
        .send_request(req)
        .await
        .map_err(|e| HttpError::Connection(e.to_string()))?;

    let status = resp.status().as_u16();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| HttpError::Other(e.to_string()))?
        .to_bytes();

    Ok(RawResponse::new(status, bytes.to_vec()))
}

/// Tor transport that maintains a pool of isolated TorClient handles.
#[derive(Clone)]
pub struct TorAsync {
    salt: [u8; 4],
    size: usize,
    pool: Arc<OnceCell<Vec<Arc<TorClient<tor_rtcompat::PreferredRuntime>>>>>,
}

impl fmt::Debug for TorAsync {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pool_len = self.pool.get().map(|p| p.len());
        f.debug_struct("TorAsync")
            .field("configured_pool_size", &self.size)
            .field("initialized_pool_size", &pool_len)
            .finish()
    }
}

#[inline]
fn gen_salt() -> [u8; 4] {
    let mut s = [0u8; 4];
    getrandom::fill(&mut s).expect("failed to obtain random bytes for TorAsync salt");
    s
}

impl Default for TorAsync {
    fn default() -> Self {
        Self {
            size: DEFAULT_TOR_POOL_SIZE,
            pool: Arc::new(OnceCell::new()),
            salt: gen_salt(),
        }
    }
}

impl TorAsync {
    /// Create a TorAsync with default pool size.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a TorAsync with the given pool size.
    pub fn with_pool_size(size: usize) -> Self {
        let size = size.max(1);
        Self {
            size,
            pool: Arc::new(OnceCell::new()),
            salt: gen_salt(),
        }
    }

    async fn ensure_pool(
        &self,
    ) -> Result<&[Arc<TorClient<tor_rtcompat::PreferredRuntime>>], HttpError> {
        let size = self.size;
        let pool_ref = self
            .pool
            .get_or_try_init(|| async move {
                // `tor-rtcompat` 0.49 requires a process-default rustls
                // CryptoProvider before constructing its `RustlsProvider`.
                crate::backends::install_rustls_crypto_provider();
                let base = TorClient::create_bootstrapped(TorClientConfig::default())
                    .await
                    .map_err(|e| HttpError::Other(e.to_string()))?;
                let mut clients = Vec::with_capacity(size);
                for _ in 0..size {
                    clients.push(base.isolated_client());
                }
                Ok::<Vec<Arc<TorClient<tor_rtcompat::PreferredRuntime>>>, HttpError>(clients)
            })
            .await?;
        Ok(pool_ref.as_slice())
    }

    #[inline]
    fn index_for_request(
        &self,
        method: &Method,
        url: &Url,
        body: Option<&[u8]>,
        pool_len: usize,
    ) -> usize {
        const FNV_OFFSET: u64 = 0xcbf29ce484222325;
        const FNV_PRIME: u64 = 0x0000_0100_0000_01B3;

        fn fnv1a(mut h: u64, bytes: &[u8]) -> u64 {
            for &b in bytes {
                h ^= b as u64;
                h = h.wrapping_mul(FNV_PRIME);
            }
            h
        }

        let mut h = FNV_OFFSET;

        h = fnv1a(h, &self.salt);
        h = fnv1a(h, url.scheme().as_bytes());
        h = fnv1a(h, b"://");
        if let Some(host) = url.host_str() {
            h = fnv1a(h, host.as_bytes());
        }
        if let Some(port) = url.port() {
            h = fnv1a(h, b":");
            let p = port.to_string();
            h = fnv1a(h, p.as_bytes());
        }

        h = fnv1a(h, method.as_str().as_bytes());
        h = fnv1a(h, b" ");
        h = fnv1a(h, url.path().as_bytes());
        if let Some(q) = url.query() {
            h = fnv1a(h, b"?");
            h = fnv1a(h, q.as_bytes());
        }

        if let Some(b) = body {
            h = fnv1a(h, b);
        }

        (h as usize) % pool_len.max(1)
    }

    async fn raw_request(
        &self,
        method: Method,
        url: Url,
        auth: Option<AuthToken>,
        body: Option<(Vec<u8>, &'static str)>,
    ) -> Result<RawResponse, HttpError> {
        self.raw_request_with_accept(method, url, auth, body, "application/json")
            .await
    }

    async fn raw_request_with_accept(
        &self,
        method: Method,
        url: Url,
        auth: Option<AuthToken>,
        body: Option<(Vec<u8>, &'static str)>,
        accept: &'static str,
    ) -> Result<RawResponse, HttpError> {
        let endpoint = extract_endpoint(&url)?;

        let pool = self.ensure_pool().await?;
        let idx = self.index_for_request(
            &method,
            &url,
            body.as_ref().map(|(bytes, _)| bytes.as_slice()),
            pool.len(),
        );
        let client_for_request = Arc::clone(&pool[idx]);

        let req = build_http_request(method, &endpoint, auth, body, accept)?;

        let stream = client_for_request
            .connect((endpoint.connect_host.as_str(), endpoint.port))
            .await
            .map_err(|e| HttpError::Connection(e.to_string()))?;

        if endpoint.use_tls {
            let connector = tls_connector()?;
            let server_name = ServerName::try_from(endpoint.connect_host)
                .map_err(|e| HttpError::Other(format!("Invalid TLS server name: {e}")))?;
            let tls_stream = connector
                .connect(server_name, stream)
                .await
                .map_err(|e| HttpError::Connection(e.to_string()))?;
            send_http1_request(tls_stream, req).await
        } else {
            send_http1_request(stream, req).await
        }
    }
}

#[async_trait]
impl Transport for TorAsync {
    fn with_proxy(
        &mut self,
        _proxy: Url,
        _host_matcher: Option<&str>,
        _accept_invalid_certs: bool,
    ) -> Result<(), HttpError> {
        Err(HttpError::Proxy(
            "proxy configuration is not supported with TorAsync transport".to_string(),
        ))
    }

    #[cfg(all(feature = "bip353", not(target_arch = "wasm32")))]
    async fn resolve_dns_txt(&self, domain: &str) -> Result<Vec<String>, HttpError> {
        let name = crate::dns::name_from_domain(domain)?;
        let (mut proof_builder, initial_query) = ProofBuilder::new(&name, TXT_TYPE);
        let mut pending_queries = vec![initial_query];
        let url = Url::parse("https://dns.google/dns-query")
            .map_err(|e| HttpError::Other(e.to_string()))?;

        while let Some(query) = pending_queries.pop() {
            let response = self
                .raw_request_with_accept(
                    Method::POST,
                    url.clone(),
                    None,
                    Some((query.into_vec(), "application/dns-message")),
                    "application/dns-message",
                )
                .await?;
            if !response.is_success() {
                return Err(HttpError::Status {
                    status: response.status(),
                    message: response.body_lossy(),
                });
            }

            let mut answer = QueryBuf::new_zeroed(0);
            answer.extend_from_slice(&response.bytes().await?);
            let queries = proof_builder
                .process_response(&answer)
                .map_err(|_| HttpError::Other("Invalid DNS-over-HTTPS response".to_owned()))?;
            pending_queries.extend(queries);
        }

        let (proof, _ttl) = proof_builder.finish_proof().map_err(|()| {
            HttpError::Other("Too many queries required to build DNSSEC proof".to_owned())
        })?;

        crate::dns::validated_txt_records(&name, &proof)
    }

    async fn ws_connect(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<(crate::ws::WsSender, crate::ws::WsReceiver), crate::ws::WsError> {
        let parsed_url = Url::parse(url)
            .map_err(|e| crate::ws::WsError::Terminal(format!("Invalid URL: {e}")))?;
        let pool = self
            .ensure_pool()
            .await
            .map_err(|e| crate::ws::WsError::Transient(e.to_string()))?;
        let idx = self.index_for_request(&Method::GET, &parsed_url, None, pool.len());

        crate::ws::connect_tor(Arc::clone(&pool[idx]), url, headers).await
    }

    async fn http_get(&self, url: Url, auth: Option<AuthToken>) -> Result<RawResponse, HttpError> {
        self.raw_request(Method::GET, url, auth, None).await
    }

    async fn http_post<P>(
        &self,
        url: Url,
        auth_token: Option<AuthToken>,
        payload: &P,
    ) -> Result<RawResponse, HttpError>
    where
        P: Serialize + Send + Sync,
    {
        let body =
            serde_json::to_vec(payload).map_err(|e| HttpError::Serialization(e.to_string()))?;
        self.raw_request(
            Method::POST,
            url,
            auth_token,
            Some((body, "application/json")),
        )
        .await
    }

    async fn http_post_form<P>(
        &self,
        url: Url,
        auth_token: Option<AuthToken>,
        payload: &P,
    ) -> Result<RawResponse, HttpError>
    where
        P: Serialize + Send + Sync,
    {
        let body = serde_urlencoded::to_string(payload)
            .map_err(|e| HttpError::Serialization(e.to_string()))?;
        self.raw_request(
            Method::POST,
            url,
            auth_token,
            Some((body.into_bytes(), "application/x-www-form-urlencoded")),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[test]
    fn extract_endpoint_handles_http_https_ports_ipv6_and_queries() {
        let https = extract_endpoint(&Url::parse("https://mint.example/v1/info").unwrap()).unwrap();
        assert_eq!(
            https,
            RequestEndpoint {
                connect_host: "mint.example".to_owned(),
                port: 443,
                host_header: "mint.example".to_owned(),
                path_and_query: "/v1/info".to_owned(),
                use_tls: true,
            }
        );

        let custom =
            extract_endpoint(&Url::parse("https://mint.example:8443/v1/info?a=1&b=2").unwrap())
                .unwrap();
        assert_eq!(custom.port, 8443);
        assert_eq!(custom.host_header, "mint.example:8443");
        assert_eq!(custom.path_and_query, "/v1/info?a=1&b=2");

        let onion = extract_endpoint(&Url::parse("http://example.onion/v1/keys").unwrap()).unwrap();
        assert_eq!(onion.port, 80);
        assert_eq!(onion.host_header, "example.onion");
        assert!(!onion.use_tls);

        let ipv6 = extract_endpoint(&Url::parse("https://[::1]:8443/v1/info").unwrap()).unwrap();
        assert_eq!(ipv6.connect_host, "::1");
        assert_eq!(ipv6.host_header, "[::1]:8443");
        assert!(ipv6.use_tls);

        let err = extract_endpoint(&Url::parse("ftp://mint.example/v1/info").unwrap()).unwrap_err();
        assert!(err.to_string().contains("Unsupported URL scheme"));
    }

    #[test]
    fn tls_connector_initializes_without_global_crypto_provider() {
        assert!(tls_connector().is_ok());
    }

    #[test]
    fn preferred_runtime_initializes_after_installing_crypto_provider() {
        crate::backends::install_rustls_crypto_provider();
        assert!(tor_rtcompat::PreferredRuntime::create().is_ok());
    }

    #[tokio::test]
    async fn send_http1_request_sends_headers_body_and_does_not_follow_redirects() {
        let (client, mut server) = tokio::io::duplex(4096);

        let endpoint =
            extract_endpoint(&Url::parse("http://mint.example:3338/v1/swap?x=1").unwrap()).unwrap();
        let req = build_http_request(
            Method::POST,
            &endpoint,
            Some(AuthToken::ClearAuth("token-123".to_owned())),
            Some((br#"{"hello":"world"}"#.to_vec(), "application/json")),
            "application/json",
        )
        .unwrap();

        let server_task = tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            let n = server.read(&mut buf).await.unwrap();
            let raw_req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let resp = concat!(
                "HTTP/1.1 302 Found\r\n",
                "Location: https://other.example/steal\r\n",
                "Content-Length: 11\r\n",
                "Connection: close\r\n",
                "\r\n",
                "redirected!",
            );
            server.write_all(resp.as_bytes()).await.unwrap();
            server.shutdown().await.unwrap();
            raw_req
        });

        let response = send_http1_request(client, req).await.unwrap();
        let raw_req = server_task.await.unwrap();

        assert!(raw_req.starts_with("POST /v1/swap?x=1 HTTP/1.1\r\n"));
        assert!(raw_req
            .to_ascii_lowercase()
            .contains("host: mint.example:3338\r\n"));
        assert!(raw_req
            .to_ascii_lowercase()
            .contains("accept: application/json\r\n"));
        assert!(raw_req
            .to_ascii_lowercase()
            .contains("content-type: application/json\r\n"));
        assert!(raw_req
            .to_ascii_lowercase()
            .contains("clear-auth: token-123\r\n"));
        assert!(raw_req.ends_with(r#"{"hello":"world"}"#));

        assert_eq!(response.status(), 302);
        assert_eq!(response.body_lossy(), "redirected!");
    }

    #[tokio::test]
    async fn send_http1_get_omits_content_length_and_reads_chunked_body() {
        let (client, mut server) = tokio::io::duplex(4096);

        let endpoint =
            extract_endpoint(&Url::parse("http://mint.example/v1/info").unwrap()).unwrap();
        let req =
            build_http_request(Method::GET, &endpoint, None, None, "application/json").unwrap();

        let server_task = tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            let n = server.read(&mut buf).await.unwrap();
            let raw_req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let resp = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Transfer-Encoding: chunked\r\n",
                "Connection: close\r\n",
                "\r\n",
                "5\r\n",
                "hello\r\n",
                "0\r\n\r\n",
            );
            server.write_all(resp.as_bytes()).await.unwrap();
            server.shutdown().await.unwrap();
            raw_req
        });

        let response = send_http1_request(client, req).await.unwrap();
        let raw_req = server_task.await.unwrap();

        assert!(raw_req.starts_with("GET /v1/info HTTP/1.1\r\n"));
        assert!(!raw_req.to_ascii_lowercase().contains("content-length:"));
        assert_eq!(response.status(), 200);
        assert_eq!(response.body_lossy(), "hello");
    }

    #[test]
    fn tls_config_disables_session_resumption() {
        let config = build_tls_config().unwrap();
        assert_eq!(config.alpn_protocols, vec![b"http/1.1".to_vec()]);
        assert_eq!(
            format!("{:?}", config.resumption),
            format!("{:?}", rustls::client::Resumption::disabled())
        );
        assert_ne!(
            format!("{:?}", config.resumption),
            format!("{:?}", rustls::client::Resumption::in_memory_sessions(256))
        );
    }
}
