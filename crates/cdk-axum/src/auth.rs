use std::str::FromStr;

use axum::body::Body;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, RequestExt, Router};
use cdk::nuts::nut02::KeySetVersion;
use cdk::nuts::nut22::AuthorizedRequest;
use cdk::nuts::{
    AuthToken, BlindAuthToken, KeysResponse, KeysetResponse, MintAuthRequest, MintResponse,
};
use serde::{Deserialize, Serialize};

use crate::point_request::PointJson;
use crate::{get_keyset_pubkeys, into_response, MintState};

const CLEAR_AUTH_KEY: &str = "Clear-auth";
const BLIND_AUTH_KEY: &str = "Blind-auth";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthHeader {
    /// Clear Auth token
    Clear(String),
    /// Blind Auth token
    Blind(Box<BlindAuthToken>),
    /// No auth
    None,
}

impl From<AuthHeader> for Option<AuthToken> {
    fn from(value: AuthHeader) -> Option<AuthToken> {
        match value {
            AuthHeader::Clear(token) => Some(AuthToken::ClearAuth(token)),
            AuthHeader::Blind(token) => Some(AuthToken::BlindAuth(token)),
            AuthHeader::None => None,
        }
    }
}

impl<S> FromRequestParts<S> for AuthHeader
where
    S: Send + Sync,
{
    type Rejection = (StatusCode, String);

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        // Check for Blind-auth header. A v3 BAT signs the request as it
        // arrived (NUT-22), which `blind_auth_request_context` attaches to
        // the token it parsed.
        let token = match parts.extensions.remove::<ParsedBlindAuth>() {
            Some(ParsedBlindAuth(token)) => Some(token),
            None => parse_blind_auth(&parts.headers)?.map(Box::new),
        };
        if let Some(token) = token {
            return Ok(AuthHeader::Blind(token));
        }

        // Check for Clear-auth header
        if let Some(cat) = parts.headers.get(CLEAR_AUTH_KEY) {
            let token = cat
                .to_str()
                .map_err(|_| {
                    (
                        StatusCode::BAD_REQUEST,
                        "Invalid Clear-auth header value".to_string(),
                    )
                })?
                .to_string();
            return Ok(AuthHeader::Clear(token));
        }

        // No authentication headers found - this is now valid
        Ok(AuthHeader::None)
    }
}

/// A `Blind-auth` header parsed by the middleware, kept for [`AuthHeader`]
/// so the token is decoded once per request
#[derive(Debug, Clone)]
struct ParsedBlindAuth(Box<BlindAuthToken>);

/// Parse the `Blind-auth` header, if the request has one
fn parse_blind_auth(headers: &HeaderMap) -> Result<Option<BlindAuthToken>, (StatusCode, String)> {
    let invalid = || {
        (
            StatusCode::BAD_REQUEST,
            "Invalid Blind-auth header value".to_string(),
        )
    };
    match headers.get(BLIND_AUTH_KEY) {
        Some(bat) => {
            let token = bat.to_str().map_err(|_| invalid())?;
            BlindAuthToken::from_str(token)
                .map(Some)
                .map_err(|_| invalid())
        }
        None => Ok(None),
    }
}

/// Parse the request's `Blind-auth` header once, keeping the token in the
/// request extensions
///
/// Returns whether the token is a v3 BAT, or `None` without the header.
fn parsed_blind_auth_is_v3(req: &mut Request) -> Result<Option<bool>, (StatusCode, String)> {
    if req.extensions().get::<ParsedBlindAuth>().is_none() {
        match parse_blind_auth(req.headers())? {
            Some(token) => {
                req.extensions_mut()
                    .insert(ParsedBlindAuth(Box::new(token)));
            }
            None => return Ok(None),
        }
    }
    Ok(req
        .extensions()
        .get::<ParsedBlindAuth>()
        .map(|ParsedBlindAuth(token)| {
            token.auth_proof.keyset_id.get_version() == KeySetVersion::Version02
        }))
}

/// Whether the request declares a content-coding other than `identity`
///
/// Every coding of every Content-Encoding header must be `identity`, which
/// like any content-coding is case-insensitive.
fn has_content_coding(headers: &HeaderMap) -> bool {
    headers
        .get_all(axum::http::header::CONTENT_ENCODING)
        .iter()
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .any(|coding| !coding.trim_ascii().eq_ignore_ascii_case(b"identity"))
}

fn content_coding_refused() -> Response {
    (
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "v3 Blind-auth requests must not use a content-coding".to_string(),
    )
        .into_response()
}

/// Refuse a v3 blind-auth request sent with a content-coding (NUT-22)
///
/// A v3 BAT signs the body bytes as sent, so the mint must see the request
/// before anything decodes it. The mint router refuses coded requests
/// itself, but a layer that decodes request bodies (such as
/// `tower_http::decompression::RequestDecompressionLayer`) removes the
/// `Content-Encoding` header before the router sees it. A server using such
/// a layer must apply this middleware outside it.
pub async fn refuse_coded_blind_auth_request(mut req: Request, next: Next) -> Response {
    match parsed_blind_auth_is_v3(&mut req) {
        Ok(Some(true)) if has_content_coding(req.headers()) => content_coding_refused(),
        Ok(_) => next.run(req).await,
        Err(rejection) => rejection.into_response(),
    }
}

/// Record the request a v3 blind-auth token arrives with (NUT-22)
///
/// A v3 BAT signs the method, the target (the path relative to the mint URL
/// plus the query, as sent) and `SHA256` of the body bytes as sent. This
/// middleware runs on the mint router, where paths are relative to the mint
/// URL, buffers the body (within the router's body limit), hashes it and
/// hands the request on with the same bytes. Requests without a v3 BAT pass
/// through unbuffered.
pub async fn blind_auth_request_context(mut req: Request, next: Next) -> Response {
    match parsed_blind_auth_is_v3(&mut req) {
        Ok(Some(true)) => {}
        Ok(_) => return next.run(req).await,
        Err(rejection) => return rejection.into_response(),
    }

    // NUT-22 hashes the body with any content-coding removed. Accepting only
    // identity coding makes the raw bytes that body, and keeps a decoding or
    // re-encoding proxy from changing what is hashed.
    if has_content_coding(req.headers()) {
        return content_coding_refused();
    }

    // Buffer within the limit the router's handlers read bodies under.
    let (mut parts, body) = req.with_limited_body().into_parts();
    let bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                "Request body too large for blind auth".to_string(),
            )
                .into_response()
        }
    };
    let target = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or_else(|| parts.uri.path());
    let context = AuthorizedRequest::new(parts.method.as_str(), target, &bytes);
    if let Some(ParsedBlindAuth(token)) = parts.extensions.get_mut::<ParsedBlindAuth>() {
        token.request = Some(context);
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}

/// Get all active keyset IDs of the mint
///
/// This endpoint returns a list of keysets that the mint currently supports and will accept tokens from.
pub async fn get_auth_keysets(
    State(state): State<MintState>,
) -> Result<Json<KeysetResponse>, Response> {
    Ok(Json(state.mint.auth_keysets()))
}

/// Get the public keys of the newest blind auth mint keyset
///
/// This endpoint returns a dictionary of all supported token values of the mint and their associated public key.
pub async fn get_blind_auth_keys(
    State(state): State<MintState>,
) -> Result<Json<KeysResponse>, Response> {
    let pubkeys = state.mint.auth_pubkeys().map_err(|err| {
        tracing::error!("Could not get keys: {}", err);
        into_response(err)
    })?;

    Ok(Json(pubkeys))
}

/// Mint tokens by paying a BOLT11 Lightning invoice.
///
/// Requests the minting of tokens belonging to a paid payment request.
///
/// Call this endpoint after `POST /v1/mint/quote`.
pub async fn post_mint_auth(
    auth: AuthHeader,
    State(state): State<MintState>,
    PointJson(payload): PointJson<MintAuthRequest>,
) -> Result<Json<MintResponse>, Response> {
    let auth_token = match auth {
        AuthHeader::Clear(cat) => {
            if cat.is_empty() {
                tracing::debug!("Received blind auth mint request without cat");
                return Err(into_response(cdk::Error::ClearAuthRequired));
            }

            AuthToken::ClearAuth(cat)
        }
        _ => {
            tracing::debug!("Received blind auth mint request without cat");
            return Err(into_response(cdk::Error::ClearAuthRequired));
        }
    };

    let res = state
        .mint
        .mint_blind_auth(auth_token, payload)
        .await
        .map_err(|err| {
            tracing::error!("Could not process blind auth mint: {}", err);
            into_response(err)
        })?;

    Ok(Json(res))
}

pub fn create_auth_router(state: MintState) -> Router<MintState> {
    Router::new()
        .nest(
            "/auth/blind",
            Router::new()
                .route("/keys", get(get_blind_auth_keys))
                .route("/keysets", get(get_auth_keysets))
                .route("/keys/{keyset_id}", get(get_keyset_pubkeys))
                .route("/mint", post(post_mint_auth)),
        )
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use axum::http::Request as HttpRequest;
    use axum::routing::post;
    use tower::ServiceExt;

    use super::*;

    fn v3_token() -> BlindAuthToken {
        let key = cdk::nuts::SecretKey::generate();
        BlindAuthToken::new(cdk::nuts::AuthProof {
            keyset_id: cdk::nuts::Id::from_bytes(&[[2u8].as_slice(), &[1; 32]].concat())
                .expect("v3 id"),
            secret: cdk::secret::Secret::from_point(&key.public_key()),
            c: cdk::nuts::nut01::BlsG1PublicKey::hash_to_curve(b"c").into(),
            dleq: None,
            witness: None,
        })
    }

    /// The request a BAT arrives with is recorded as sent: method, path and
    /// query untouched, body hashed byte for byte
    #[tokio::test]
    async fn blind_auth_context_records_the_request_as_sent() {
        let router = Router::new()
            .route(
                "/v1/swap",
                post(|auth: AuthHeader, body: String| async move {
                    let AuthHeader::Blind(token) = auth else {
                        return "no token".to_string();
                    };
                    let request = token.request.expect("request context");
                    format!(
                        "{}|{}|{}|{}",
                        request.method,
                        request.target,
                        cdk::util::hex::encode(request.body_hash),
                        body
                    )
                }),
            )
            .layer(axum::middleware::from_fn(blind_auth_request_context));

        let body = r#"{ "inputs" : [], "outputs":[] }"#;
        let response = router
            .clone()
            .oneshot(
                HttpRequest::post("/v1/swap?b=2&a=1&q=a%20b")
                    .header(BLIND_AUTH_KEY, v3_token().to_string())
                    .body(Body::from(body))
                    .expect("request"),
            )
            .await
            .expect("response");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let expected = AuthorizedRequest::new("POST", "/v1/swap?b=2&a=1&q=a%20b", body.as_bytes());
        assert_eq!(
            String::from_utf8(bytes.to_vec()).expect("utf8"),
            format!(
                "POST|/v1/swap?b=2&a=1&q=a%20b|{}|{}",
                cdk::util::hex::encode(expected.body_hash),
                body
            )
        );

        // Without a Blind-auth header the request passes untouched.
        let response = router
            .oneshot(
                HttpRequest::post("/v1/swap")
                    .body(Body::from(body))
                    .expect("request"),
            )
            .await
            .expect("response");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        assert_eq!(bytes.as_ref(), b"no token");
    }

    /// The websocket handshake is recorded as `GET /v1/ws` with an empty
    /// body, the request the wallet signs for it
    #[tokio::test]
    async fn blind_auth_context_records_the_ws_handshake() {
        let router = Router::new()
            .route(
                "/v1/ws",
                get(|auth: AuthHeader| async move {
                    let AuthHeader::Blind(token) = auth else {
                        return "no token".to_string();
                    };
                    let request = token.request.expect("request context");
                    match request == AuthorizedRequest::new("GET", "/v1/ws", b"") {
                        true => "ok".to_string(),
                        false => "mismatch".to_string(),
                    }
                }),
            )
            .layer(axum::middleware::from_fn(blind_auth_request_context));

        let response = router
            .oneshot(
                HttpRequest::get("/v1/ws")
                    .header(BLIND_AUTH_KEY, v3_token().to_string())
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        assert_eq!(bytes.as_ref(), b"ok");
    }

    /// The status of a blind-auth request sent with these Content-Encoding
    /// headers
    async fn status_with_content_encodings(codings: &[&str]) -> StatusCode {
        let router = Router::new()
            .route("/v1/swap", post(|| async { "ok" }))
            .layer(axum::middleware::from_fn(blind_auth_request_context));
        let mut request =
            HttpRequest::post("/v1/swap").header(BLIND_AUTH_KEY, v3_token().to_string());
        for coding in codings {
            request = request.header("Content-Encoding", *coding);
        }
        router
            .oneshot(request.body(Body::from(vec![0x1f, 0x8b])).expect("request"))
            .await
            .expect("response")
            .status()
    }

    #[tokio::test]
    async fn blind_auth_request_with_content_coding_is_refused() {
        for codings in [
            &["gzip"][..],
            // A coding hidden behind an identity one, in a later header or
            // later in a list.
            &["identity", "gzip"],
            &["identity, gzip"],
            &[""],
        ] {
            assert_eq!(
                status_with_content_encodings(codings).await,
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "{codings:?}"
            );
        }
    }

    fn legacy_token() -> BlindAuthToken {
        BlindAuthToken::new(cdk::nuts::AuthProof {
            keyset_id: cdk::nuts::Id::from_bytes(&[0u8; 8]).expect("v1 id"),
            secret: cdk::secret::Secret::generate(),
            c: cdk::nuts::SecretKey::generate().public_key().into(),
            dleq: None,
            witness: None,
        })
    }

    /// A router that reports the request context its handler was given,
    /// under a body limit of 16 bytes
    fn context_router() -> Router {
        Router::new()
            .route(
                "/v1/swap",
                post(|auth: AuthHeader, _body: String| async move {
                    match auth {
                        AuthHeader::Blind(token) if token.request.is_some() => "context",
                        AuthHeader::Blind(_) => "no context",
                        _ => "no token",
                    }
                }),
            )
            .layer(axum::middleware::from_fn(blind_auth_request_context))
            .layer(axum::extract::DefaultBodyLimit::max(16))
    }

    async fn send(router: Router, request: HttpRequest<Body>) -> (StatusCode, String) {
        let response = router.oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, String::from_utf8(bytes.to_vec()).expect("utf8"))
    }

    /// A malformed Blind-auth header is refused before the body is read
    #[tokio::test]
    async fn malformed_blind_auth_header_is_refused_before_buffering() {
        let (status, _) = send(
            context_router(),
            HttpRequest::post("/v1/swap")
                .header(BLIND_AUTH_KEY, "authAnot-a-token")
                .body(Body::from(vec![0u8; 1024]))
                .expect("request"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// A pre-v3 BAT signs nothing about the request: it passes through
    /// without a request context, whatever its content-coding
    #[tokio::test]
    async fn pre_v3_blind_auth_request_passes_through() {
        let (status, body) = send(
            context_router(),
            HttpRequest::post("/v1/swap")
                .header(BLIND_AUTH_KEY, legacy_token().to_string())
                .header("Content-Encoding", "gzip")
                .body(Body::from("{}"))
                .expect("request"),
        )
        .await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "no context"));
    }

    /// The body of a v3 blind-auth request is buffered within the router's
    /// body limit
    #[tokio::test]
    async fn v3_blind_auth_body_is_buffered_within_the_body_limit() {
        for (len, expected) in [(16, StatusCode::OK), (17, StatusCode::PAYLOAD_TOO_LARGE)] {
            let (status, _) = send(
                context_router(),
                HttpRequest::post("/v1/swap")
                    .header(BLIND_AUTH_KEY, v3_token().to_string())
                    .body(Body::from(vec![b' '; len]))
                    .expect("request"),
            )
            .await;
            assert_eq!(status, expected, "{len}");
        }
    }

    /// The guard for servers that decode request bodies refuses coded v3
    /// blind-auth requests and nothing else
    #[tokio::test]
    async fn coded_request_guard_refuses_only_v3_blind_auth() {
        let router = Router::new()
            .route("/v1/swap", post(|| async { "ok" }))
            .layer(axum::middleware::from_fn(refuse_coded_blind_auth_request));
        for (token, coding, expected) in [
            (
                Some(v3_token()),
                Some("gzip"),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ),
            (Some(v3_token()), Some("identity"), StatusCode::OK),
            (Some(v3_token()), None, StatusCode::OK),
            (Some(legacy_token()), Some("gzip"), StatusCode::OK),
            (None, Some("gzip"), StatusCode::OK),
        ] {
            let mut request = HttpRequest::post("/v1/swap");
            if let Some(token) = &token {
                request = request.header(BLIND_AUTH_KEY, token.to_string());
            }
            if let Some(coding) = coding {
                request = request.header("Content-Encoding", coding);
            }
            let (status, _) = send(
                router.clone(),
                request.body(Body::from("{}")).expect("request"),
            )
            .await;
            assert_eq!(status, expected, "{coding:?}");
        }
    }

    #[tokio::test]
    async fn blind_auth_request_with_identity_coding_is_accepted() {
        for codings in [
            &[][..],
            &["identity"],
            &["Identity"],
            &["identity", "IDENTITY"],
            &["identity , identity"],
        ] {
            assert_eq!(
                status_with_content_encodings(codings).await,
                StatusCode::OK,
                "{codings:?}"
            );
        }
    }
}
