//! One-stream-per-transaction HTTP and WebSocket client.

use std::{sync::atomic::Ordering, time::Instant};

use bytes::{Bytes, BytesMut};
use cashu::nuts::nut22::AuthToken;
use cdk_http_client::{HttpError, RawResponse};
use http_body_util::{BodyExt, Full};
use hyper::{
    body::Incoming,
    header::{self, HeaderName, HeaderValue},
    Method, Request, Response,
};
use hyper_util::rt::TokioIo;
use serde::{de::DeserializeOwned, Serialize};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::task::AbortOnDropHandle;
use url::Url;

use crate::{address::IrohTarget, Error, IrohNode, IrohStream};

/// HTTP client backed by one clone-shared Iroh endpoint and connection pool.
#[derive(Debug, Clone)]
pub struct IrohClient {
    node: IrohNode,
}

impl IrohClient {
    /// Creates a client using an explicitly managed Iroh node.
    pub fn new(node: IrohNode) -> Self {
        Self { node }
    }

    /// Returns the underlying node.
    pub fn node(&self) -> &IrohNode {
        &self.node
    }

    /// Sends an arbitrary byte request without route-specific mapping.
    pub async fn request_raw(
        &self,
        method: Method,
        url: Url,
        headers: &[(HeaderName, HeaderValue)],
        body: Bytes,
        max_response_bytes: usize,
    ) -> Result<RawResponse, Error> {
        match tokio::time::timeout(
            self.node.config().timeouts.request,
            self.request_raw_inner(method, url, headers, body, max_response_bytes),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => {
                self.node
                    .metrics_inner()
                    .timeouts
                    .fetch_add(1, Ordering::Relaxed);
                Err(Error::Timeout {
                    operation: "request",
                })
            }
        }
    }

    async fn request_raw_inner(
        &self,
        method: Method,
        url: Url,
        headers: &[(HeaderName, HeaderValue)],
        body: Bytes,
        max_response_bytes: usize,
    ) -> Result<RawResponse, Error> {
        let request_started = Instant::now();
        if headers
            .iter()
            .any(|(name, _)| name == header::HOST || name == header::CONTENT_LENGTH)
        {
            return Err(Error::InvalidRequest {
                reason: "Host and Content-Length are transport-owned",
            });
        }
        if body.len() > self.node.config().limits.max_request_body_bytes {
            return Err(Error::RequestTooLarge {
                actual: body.len(),
                max: self.node.config().limits.max_request_body_bytes,
            });
        }
        let target = IrohTarget::parse(&url)?;
        let stream = TokioIo::new(self.open_stream(target.endpoint_id).await?);
        let (mut sender, driver) = hyper::client::conn::http1::Builder::new()
            .handshake(stream)
            .await
            .map_err(|error| {
                tracing::debug!(error = %error, "Iroh HTTP/1.1 client handshake failed");
                Error::Http
            })?;
        let driver = AbortOnDropHandle::new(tokio::spawn(driver));

        let mut builder = Request::builder()
            .method(method)
            .uri(target.request_target)
            .header(header::HOST, target.authority);
        for (name, value) in headers {
            builder = builder.header(name, value);
        }
        let request = builder.body(Full::new(body)).map_err(|error| {
            tracing::debug!(error = %error, "failed to construct Iroh HTTP request");
            Error::Http
        })?;
        let response = match tokio::time::timeout(
            self.node.config().timeouts.response_headers,
            sender.send_request(request),
        )
        .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                tracing::debug!(error = %error, "Iroh HTTP request send failed");
                driver.abort();
                return Err(Error::Http);
            }
            Err(_) => {
                driver.abort();
                self.node
                    .metrics_inner()
                    .timeouts
                    .fetch_add(1, Ordering::Relaxed);
                return Err(Error::Timeout {
                    operation: "response headers",
                });
            }
        };
        let status = response.status().as_u16();
        let response_body = self
            .collect_response(response, max_response_bytes, driver, sender)
            .await?;
        let metrics = self.node.metrics_inner();
        metrics.requests.fetch_add(1, Ordering::Relaxed);
        metrics.record_request_duration(request_started.elapsed());
        metrics.record_status(status);
        Ok(RawResponse::new(status, response_body))
    }

    async fn collect_response(
        &self,
        response: Response<Incoming>,
        max_response_bytes: usize,
        driver: AbortOnDropHandle<Result<(), hyper::Error>>,
        sender: hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    ) -> Result<Vec<u8>, Error> {
        if let Some(actual) = response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|actual| *actual > max_response_bytes)
        {
            driver.abort();
            return Err(Error::ResponseTooLarge {
                actual,
                max: max_response_bytes,
            });
        }
        let mut body = response.into_body();
        let mut collected = BytesMut::new();
        loop {
            let frame =
                match tokio::time::timeout(self.node.config().timeouts.body_progress, body.frame())
                    .await
                {
                    Ok(frame) => frame,
                    Err(_) => {
                        driver.abort();
                        self.node
                            .metrics_inner()
                            .timeouts
                            .fetch_add(1, Ordering::Relaxed);
                        return Err(Error::Timeout {
                            operation: "response body progress",
                        });
                    }
                };
            let Some(frame) = frame else {
                break;
            };
            let frame = match frame {
                Ok(frame) => frame,
                Err(error) => {
                    tracing::debug!(error = %error, "Iroh HTTP response body frame error");
                    driver.abort();
                    return Err(Error::Http);
                }
            };
            if let Some(data) = frame.data_ref() {
                let actual = collected.len().saturating_add(data.len());
                if actual > max_response_bytes {
                    driver.abort();
                    return Err(Error::ResponseTooLarge {
                        actual,
                        max: max_response_bytes,
                    });
                }
                collected.extend_from_slice(data);
            }
        }
        drop(body);
        drop(sender);
        let mut driver = driver;
        match tokio::time::timeout(self.node.config().timeouts.shutdown, &mut driver).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(error))) => {
                tracing::debug!(error = %error, "Iroh HTTP connection driver exited with error");
                return Err(Error::Http);
            }
            Ok(Err(error)) => {
                tracing::debug!(error = %error, "Iroh HTTP connection driver task failed");
                return Err(Error::Http);
            }
            Err(_) => {
                self.node
                    .metrics_inner()
                    .timeouts
                    .fetch_add(1, Ordering::Relaxed);
                driver.abort();
                let _ = driver.await;
                return Err(Error::ShutdownTimeout);
            }
        }
        Ok(collected.to_vec())
    }

    async fn open_stream(&self, endpoint_id: crate::EndpointId) -> Result<IrohStream, Error> {
        let dial_endpoint = self.node.dial_endpoint(endpoint_id).await?;
        let connection = self.node.pool().connect(dial_endpoint, endpoint_id).await?;
        match tokio::time::timeout(
            self.node.config().timeouts.stream_open,
            connection.open_bi(),
        )
        .await
        {
            Ok(Ok((send, recv))) => Ok(IrohStream::new(send, recv)),
            Ok(Err(error)) => {
                tracing::debug!(
                    peer = %endpoint_id.fmt_short(),
                    error = %error,
                    "failed to open Iroh bidirectional stream"
                );
                connection.close(0_u32.into(), b"stream open failed");
                self.node.pool().evict(endpoint_id).await;
                Err(Error::Stream)
            }
            Err(_) => {
                self.node
                    .metrics_inner()
                    .timeouts
                    .fetch_add(1, Ordering::Relaxed);
                Err(Error::Timeout {
                    operation: "stream open",
                })
            }
        }
    }

    /// Sends a GET request and returns status plus bytes.
    pub async fn get_raw(&self, url: Url, auth: Option<AuthToken>) -> Result<RawResponse, Error> {
        let headers = auth_headers(auth)?;
        self.request_raw(
            Method::GET,
            url,
            &headers,
            Bytes::new(),
            self.node.config().limits.max_response_body_bytes,
        )
        .await
    }

    async fn post_encoded_raw(
        &self,
        url: Url,
        auth: Option<AuthToken>,
        content_type: &'static str,
        body: Bytes,
        max_response_bytes: usize,
    ) -> Result<RawResponse, Error> {
        let mut headers = auth_headers(auth)?;
        headers.push((header::CONTENT_TYPE, HeaderValue::from_static(content_type)));
        self.request_raw(Method::POST, url, &headers, body, max_response_bytes)
            .await
    }

    /// Sends a JSON POST and collects a bounded raw response.
    pub async fn post_json_raw<P>(
        &self,
        url: Url,
        auth: Option<AuthToken>,
        payload: &P,
        max_response_bytes: usize,
    ) -> Result<RawResponse, Error>
    where
        P: Serialize + Send + Sync,
    {
        let body = serde_json::to_vec(payload).map_err(|error| {
            tracing::debug!(error = %error, "failed to serialize JSON payload for Iroh POST");
            Error::Serialization
        })?;
        self.post_encoded_raw(
            url,
            auth,
            "application/json",
            Bytes::from(body),
            max_response_bytes,
        )
        .await
    }

    /// Sends a form POST and returns status plus bytes.
    pub async fn post_form_raw<P>(
        &self,
        url: Url,
        auth: Option<AuthToken>,
        payload: &P,
    ) -> Result<RawResponse, Error>
    where
        P: Serialize + Send + Sync,
    {
        let body = serde_urlencoded::to_string(payload).map_err(|error| {
            tracing::debug!(error = %error, "failed to serialize form payload for Iroh POST");
            Error::Serialization
        })?;
        self.post_encoded_raw(
            url,
            auth,
            "application/x-www-form-urlencoded",
            Bytes::from(body),
            self.node.config().limits.max_response_body_bytes,
        )
        .await
    }

    /// Opens a WebSocket transaction over its own Iroh stream.
    pub async fn ws_connect(
        &self,
        url: &Url,
        headers: &[(&str, &str)],
    ) -> Result<
        (
            cdk_http_client::ws::WsSender,
            cdk_http_client::ws::WsReceiver,
        ),
        cdk_http_client::ws::WsError,
    > {
        use cdk_http_client::ws::WsError;

        let target =
            IrohTarget::parse(url).map_err(|error| WsError::Terminal(error.to_string()))?;
        let stream = self
            .open_stream(target.endpoint_id)
            .await
            .map_err(|error| WsError::Transient(error.to_string()))?;
        let ws_url = format!("ws://{}{}", target.authority, target.request_target);
        let mut request = ws_url
            .into_client_request()
            .map_err(|_| WsError::Terminal("invalid WebSocket request".to_string()))?;
        for &(name, value) in headers {
            let Ok(name) = HeaderName::try_from(name) else {
                return Err(WsError::Terminal("invalid WebSocket header".to_string()));
            };
            let Ok(value) = HeaderValue::try_from(value) else {
                return Err(WsError::Terminal("invalid WebSocket header".to_string()));
            };
            request.headers_mut().insert(name, value);
        }
        let handshake = cdk_http_client::ws::connect_stream(request, stream);
        tokio::time::timeout(self.node.config().timeouts.response_headers, handshake)
            .await
            .map_err(|_| {
                self.node
                    .metrics_inner()
                    .timeouts
                    .fetch_add(1, Ordering::Relaxed);
                WsError::Transient("Iroh WebSocket handshake timed out".to_string())
            })?
    }
}

fn auth_headers(auth: Option<AuthToken>) -> Result<Vec<(HeaderName, HeaderValue)>, Error> {
    let Some(auth) = auth else {
        return Ok(Vec::new());
    };
    let name = HeaderName::try_from(auth.header_key()).map_err(|_| Error::Http)?;
    let value = HeaderValue::try_from(auth.to_string()).map_err(|_| Error::Http)?;
    Ok(vec![(name, value)])
}

pub(crate) fn decode_json<T>(response: RawResponse) -> Result<T, HttpError>
where
    T: DeserializeOwned,
{
    response.json_or_status_error()
}
