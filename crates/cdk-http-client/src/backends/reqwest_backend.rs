//! reqwest-based backend implementation

use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::Serialize;

use super::url_for_debug;
use crate::error::HttpError;
use crate::response::{RawResponse, Response};

#[derive(Clone)]
pub(crate) struct ProxyConfig {
    url: url::Url,
    matcher: Option<regex::Regex>,
}

impl std::fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("url", &url_for_debug(self.url.as_str()))
            .field("matcher", &self.matcher)
            .finish()
    }
}

#[derive(Clone)]
/// HTTP client wrapper backed by reqwest.
pub struct HttpClient {
    inner: Arc<reqwest::Client>,
}

impl std::fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpClient").finish()
    }
}

impl HttpClient {
    /// Create a new HTTP client with default settings.
    ///
    /// # Panics
    ///
    /// Panics if the default reqwest client cannot be built.
    pub fn new() -> Self {
        Self::builder()
            .build()
            .expect("default reqwest client should build")
    }

    /// Create a new HTTP client builder.
    pub fn builder() -> HttpClientBuilder {
        HttpClientBuilder::default()
    }

    fn from_parts(inner: reqwest::Client) -> Self {
        Self {
            inner: Arc::new(inner),
        }
    }

    fn request(&self, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        self.inner.request(method, url)
    }

    /// GET request, returning deserialized JSON.
    pub async fn fetch<R>(&self, url: &str) -> Response<R>
    where
        R: DeserializeOwned,
    {
        self.get(url).send_json().await
    }

    /// POST with JSON body, returning deserialized JSON.
    pub async fn post_json<B, R>(&self, url: &str, body: &B) -> Response<R>
    where
        B: Serialize,
        R: DeserializeOwned,
    {
        self.post(url).json(body).send_json().await
    }

    /// POST with form data, returning deserialized JSON.
    pub async fn post_form<F, R>(&self, url: &str, form: &F) -> Response<R>
    where
        F: Serialize,
        R: DeserializeOwned,
    {
        self.post(url).form(form).send_json().await
    }

    /// PATCH with JSON body, returning deserialized JSON.
    pub async fn patch_json<B, R>(&self, url: &str, body: &B) -> Response<R>
    where
        B: Serialize,
        R: DeserializeOwned,
    {
        self.patch(url).json(body).send_json().await
    }

    /// GET request returning the raw response body.
    pub async fn get_raw(&self, url: &str) -> Response<RawResponse> {
        self.get(url).send().await
    }

    /// POST request builder for complex cases.
    pub fn post(&self, url: &str) -> ReqwestRequestBuilder {
        ReqwestRequestBuilder::new(self.request(reqwest::Method::POST, url), url)
    }

    /// GET request builder for complex cases.
    pub fn get(&self, url: &str) -> ReqwestRequestBuilder {
        ReqwestRequestBuilder::new(self.request(reqwest::Method::GET, url), url)
    }

    /// PATCH request builder for complex cases.
    pub fn patch(&self, url: &str) -> ReqwestRequestBuilder {
        ReqwestRequestBuilder::new(self.request(reqwest::Method::PATCH, url), url)
    }

    /// PUT request builder for complex cases.
    pub fn put(&self, url: &str) -> ReqwestRequestBuilder {
        ReqwestRequestBuilder::new(self.request(reqwest::Method::PUT, url), url)
    }
}

fn map_reqwest_error(err: reqwest::Error) -> HttpError {
    if err.is_timeout() {
        HttpError::Timeout
    } else if err.is_connect() || err.is_body() {
        HttpError::Connection(err.to_string())
    } else {
        HttpError::Other(err.to_string())
    }
}

/// reqwest-based RequestBuilder wrapper.
pub struct ReqwestRequestBuilder {
    inner: Option<reqwest::RequestBuilder>,
    error: Option<HttpError>,
    url: String,
}

impl std::fmt::Debug for ReqwestRequestBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReqwestRequestBuilder")
            .field("url", &url_for_debug(&self.url))
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl ReqwestRequestBuilder {
    pub(crate) fn new(inner: reqwest::RequestBuilder, url: &str) -> Self {
        Self {
            inner: Some(inner),
            error: None,
            url: url.to_string(),
        }
    }

    fn map_inner<F>(mut self, map: F) -> Self
    where
        F: FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    {
        if self.error.is_some() {
            return self;
        }

        if let Some(inner) = self.inner.take() {
            self.inner = Some(map(inner));
        } else {
            self.error = Some(HttpError::Other("request builder consumed".to_string()));
        }

        self
    }
    /// Add a header to the request.
    pub fn header(self, key: impl AsRef<str>, value: impl AsRef<str>) -> Self {
        let key = key.as_ref().to_string();
        let value = value.as_ref().to_string();
        self.map_inner(|inner| inner.header(key, value))
    }

    /// Set the request body as JSON.
    ///
    /// The body is exactly `serde_json::to_vec(body)`: a v3 blind auth token
    /// signs those bytes (NUT-22), so they are not re-encoded on the way out.
    pub fn json<T>(mut self, body: &T) -> Self
    where
        T: Serialize + ?Sized,
    {
        if self.error.is_some() {
            return self;
        }

        match serde_json::to_vec(body) {
            Ok(bytes) => {
                let Some(inner) = self.inner.take() else {
                    self.error = Some(HttpError::Other("request builder consumed".to_string()));
                    return self;
                };

                let (client, request) = inner.build_split();
                match request {
                    Ok(mut request) => {
                        request
                            .headers_mut()
                            .entry(reqwest::header::CONTENT_TYPE)
                            .or_insert_with(|| {
                                reqwest::header::HeaderValue::from_static("application/json")
                            });
                        *request.body_mut() = Some(bytes.into());
                        self.inner = Some(reqwest::RequestBuilder::from_parts(client, request));
                    }
                    Err(e) => {
                        self.error = Some(map_reqwest_error(e));
                    }
                }
                self
            }
            Err(e) => {
                self.error = Some(HttpError::Serialization(e.to_string()));
                self
            }
        }
    }

    /// Set the request body as form data.
    pub fn form<T>(self, body: &T) -> Self
    where
        T: Serialize + ?Sized,
    {
        match serde_urlencoded::to_string(body) {
            Ok(form) => self.map_inner(|inner| {
                inner
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(form)
            }),
            Err(e) => Self {
                inner: self.inner,
                error: Some(HttpError::Serialization(e.to_string())),
                url: self.url,
            },
        }
    }

    /// Send the request and return a raw response.
    pub async fn send(self) -> Response<RawResponse> {
        if let Some(err) = self.error {
            return Err(err);
        }

        let Some(inner) = self.inner else {
            return Err(HttpError::Other("request builder consumed".to_string()));
        };

        let mut response = inner.send().await.map_err(map_reqwest_error)?;
        let status = response.status().as_u16();
        let limit = crate::MAX_RESPONSE_BYTES;
        if response
            .content_length()
            .is_some_and(|bytes| bytes > limit as u64)
        {
            return Err(HttpError::ResponseTooLarge { limit });
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|err| {
            if err.is_timeout() {
                HttpError::Timeout
            } else {
                // Any non-timeout error while streaming response chunks after
                // headers were received (including reqwest's decode-wrapped
                // chunk/EOF errors) is a transport interruption eligible for
                // NUT-19 replay.
                HttpError::Connection(err.to_string())
            }
        })? {
            if chunk.len() > limit - body.len() {
                return Err(HttpError::ResponseTooLarge { limit });
            }
            body.extend_from_slice(&chunk);
        }
        Ok(RawResponse::new(status, body))
    }

    /// Send the request and deserialize the response as JSON.
    pub async fn send_json<R>(self) -> Response<R>
    where
        R: DeserializeOwned,
    {
        self.send().await?.json_or_status_error()
    }
}

#[derive(Debug, Default)]
/// HTTP client builder for configuring proxy and TLS settings.
pub struct HttpClientBuilder {
    proxy: Option<ProxyConfig>,
    accept_invalid_certs: bool,
    no_redirects: bool,
}

impl HttpClientBuilder {
    /// Accept invalid TLS certificates.
    pub fn danger_accept_invalid_certs(mut self, accept: bool) -> Self {
        self.accept_invalid_certs = accept;
        self
    }

    /// Disable automatic HTTP redirect following.
    pub fn no_redirects(mut self) -> Self {
        self.no_redirects = true;
        self
    }

    /// Set a proxy URL.
    ///
    /// The `reqwest` backend supports HTTP and SOCKS proxy schemes, including
    /// `socks5h`.
    pub fn proxy(mut self, url: url::Url) -> Self {
        self.proxy = Some(ProxyConfig { url, matcher: None });
        self
    }

    /// Set a proxy URL with a host pattern matcher.
    ///
    /// The `reqwest` backend supports HTTP and SOCKS proxy schemes, including
    /// `socks5h`.
    pub fn proxy_with_matcher(mut self, url: url::Url, pattern: &str) -> Response<Self> {
        let matcher = regex::Regex::new(pattern)
            .map_err(|e| HttpError::Proxy(format!("Invalid proxy pattern: {}", e)))?;
        self.proxy = Some(ProxyConfig {
            url,
            matcher: Some(matcher),
        });
        Ok(self)
    }

    /// Build the HTTP client.
    pub fn build(self) -> Response<HttpClient> {
        super::install_rustls_crypto_provider();
        let mut builder =
            reqwest::Client::builder().danger_accept_invalid_certs(self.accept_invalid_certs);
        if self.no_redirects {
            builder = builder.redirect(reqwest::redirect::Policy::none());
        }

        if let Some(proxy) = self.proxy {
            let proxy_url = proxy.url.to_string();
            let proxy = match proxy.matcher {
                Some(matcher) => reqwest::Proxy::custom(move |url| {
                    if matcher.is_match(url.host_str().unwrap_or("")) {
                        Some(proxy_url.clone())
                    } else {
                        None
                    }
                }),
                None => {
                    reqwest::Proxy::all(&proxy_url).map_err(|e| HttpError::Proxy(e.to_string()))?
                }
            };
            builder = builder.proxy(proxy);
        }

        let client = builder
            .build()
            .map_err(|e| HttpError::Build(e.to_string()))?;
        Ok(HttpClient::from_parts(client))
    }
}

#[cfg(test)]
mod tests {
    use super::HttpClient;

    #[test]
    fn request_builder_debug_redacts_url_credentials() {
        let secret = "reqwest-url-token-secret";
        let url = format!("https://user:{secret}@mint.example.com/api?token={secret}");
        let request = HttpClient::new().post(&url);

        let debug = format!("{request:?}");

        assert!(debug.contains("https://mint.example.com/api"));
        assert!(!debug.contains(secret));
    }

    #[test]
    fn json_body_is_the_serialized_payload() {
        #[derive(serde::Serialize)]
        struct Payload {
            zebra: u8,
            #[serde(rename = "B_")]
            blinded: &'static str,
            amount: u8,
        }
        let payload = Payload {
            zebra: 1,
            blinded: "02ab",
            amount: 2,
        };

        let request = HttpClient::new()
            .post("https://mint.example.com/v1/swap")
            .json(&payload)
            .inner
            .expect("request builder")
            .build()
            .expect("valid request");

        // Field order is the payload's, not a re-sorted one.
        assert_eq!(
            request.body().and_then(|body| body.as_bytes()),
            Some(
                serde_json::to_vec(&payload)
                    .expect("serializable")
                    .as_slice()
            )
        );
        assert_eq!(
            request.body().and_then(|body| body.as_bytes()),
            Some(br#"{"zebra":1,"B_":"02ab","amount":2}"#.as_slice())
        );
        assert_eq!(
            request
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
    }

    #[test]
    fn client_builder_debug_redacts_proxy_credentials() {
        let secret = "reqwest-proxy-password-secret";
        let proxy = url::Url::parse(&format!("http://user:{secret}@proxy.example.com:8080"))
            .expect("valid proxy URL");
        let builder = HttpClient::builder().proxy(proxy);

        let debug = format!("{builder:?}");

        assert!(debug.contains("http://proxy.example.com:8080"));
        assert!(!debug.contains(secret));
    }

    #[test]
    fn json_sets_content_type_when_absent() {
        let payload = serde_json::json!({ "key": "value" });
        let builder = HttpClient::new()
            .post("https://mint.example.com/api")
            .json(&payload);

        assert!(builder.error.is_none());
        let request = builder
            .inner
            .expect("request builder present")
            .build()
            .expect("valid request");

        let content_types: Vec<&str> = request
            .headers()
            .get_all(reqwest::header::CONTENT_TYPE)
            .iter()
            .map(|v| v.to_str().expect("valid header value"))
            .collect();
        assert_eq!(content_types, vec!["application/json"]);
    }

    #[test]
    fn json_does_not_duplicate_existing_content_type() {
        let payload = serde_json::json!({ "key": "value" });

        let same_header = HttpClient::new()
            .post("https://mint.example.com/api")
            .header("Content-Type", "application/json")
            .json(&payload)
            .inner
            .expect("request builder present")
            .build()
            .expect("valid request");

        let same_content_types: Vec<&str> = same_header
            .headers()
            .get_all(reqwest::header::CONTENT_TYPE)
            .iter()
            .map(|v| v.to_str().expect("valid header value"))
            .collect();
        assert_eq!(same_content_types, vec!["application/json"]);

        let custom_header = HttpClient::new()
            .post("https://mint.example.com/api")
            .header("content-type", "application/merge-patch+json")
            .json(&payload)
            .inner
            .expect("request builder present")
            .build()
            .expect("valid request");

        let custom_content_types: Vec<&str> = custom_header
            .headers()
            .get_all(reqwest::header::CONTENT_TYPE)
            .iter()
            .map(|v| v.to_str().expect("valid header value"))
            .collect();
        assert_eq!(custom_content_types, vec!["application/merge-patch+json"]);
    }
}
