use std::str::FromStr;

use axum::body::Body;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, RequestExt, Router};
use cdk::nuts::nut21::ProtectedEndpoint;
use cdk::nuts::nut22::AuthorizedRequest;
use cdk::nuts::{
    AuthRequired, AuthToken, BlindAuthToken, CurrencyUnit, Id, KeySetVersion, KeysResponse,
    KeysetResponse, MintAuthRequest, MintResponse,
};
use cdk_common::work_pool::Admission;
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::point_request::{decode, PointBatch};
use crate::{get_keyset_pubkeys, into_response, MintState};

const CLEAR_AUTH_KEY: &str = "Clear-auth";
const BLIND_AUTH_KEY: &str = "Blind-auth";
/// Maximum accepted length in bytes for a `Blind-auth` header value.
///
/// A valid `authA` token carries a single `AuthProof` JSON object (id, secret,
/// compressed point, optional DLEQ for legacy keysets, and optional key-path
/// witness for v3 keysets), which fits well within 4 KiB even at maximum
/// proof-secret size.
const MAX_BLIND_AUTH_HEADER_LEN: usize = 4096;

/// A bounded `Blind-auth` header whose envelope and keyset ID have been
/// checked, with curve-point decompression deferred until an endpoint requires
/// blind auth. When `keyset_id` is `None`, the header was malformed and is
/// rejected only if the target endpoint actually requires blind auth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingBlindAuth {
    raw: String,
    keyset_id: Option<Id>,
    pub(crate) request: Option<AuthorizedRequest>,
    coded_request: bool,
}

#[cfg(test)]
impl PendingBlindAuth {
    pub(crate) fn from_token(token: &BlindAuthToken) -> Self {
        Self {
            raw: token.to_string(),
            keyset_id: Some(token.auth_proof.keyset_id),
            request: None,
            coded_request: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthHeader {
    /// Clear Auth token
    Clear(String),
    /// Deferred Blind Auth header value and optional v3 request context
    Blind(PendingBlindAuth),
    /// No auth
    None,
}

fn invalid_blind_auth_rejection() -> (StatusCode, String) {
    (
        StatusCode::BAD_REQUEST,
        "Invalid Blind-auth header value".to_string(),
    )
}

fn decode_base64url_char(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

/// Decode URL-safe base64 with optional standard padding, matching
/// `BlindAuthToken::from_str`'s `DecodePaddingMode::Indifferent`.
fn decode_base64url(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    let trimmed = bytes
        .strip_suffix(b"==")
        .or_else(|| bytes.strip_suffix(b"="))
        .unwrap_or(bytes);
    let pad_len = bytes.len() - trimmed.len();
    if pad_len > 0 && bytes.len() % 4 != 0 {
        return None;
    }
    if trimmed.len() % 4 == 1 {
        return None;
    }

    let mut out = Vec::with_capacity((trimmed.len() / 4) * 3 + 2);
    let mut chunks = trimmed.chunks_exact(4);
    for chunk in &mut chunks {
        let a = decode_base64url_char(chunk[0])?;
        let b = decode_base64url_char(chunk[1])?;
        let c = decode_base64url_char(chunk[2])?;
        let d = decode_base64url_char(chunk[3])?;
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
        out.push((c << 6) | d);
    }

    match chunks.remainder() {
        [] => {}
        [c0, c1] => {
            let a = decode_base64url_char(*c0)?;
            let b = decode_base64url_char(*c1)?;
            if (b & 0x0f) != 0 {
                return None;
            }
            out.push((a << 2) | (b >> 4));
        }
        [c0, c1, c2] => {
            let a = decode_base64url_char(*c0)?;
            let b = decode_base64url_char(*c1)?;
            let c = decode_base64url_char(*c2)?;
            if (c & 0x03) != 0 {
                return None;
            }
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        }
        _ => return None,
    }

    Some(out)
}

#[derive(Deserialize)]
struct BlindAuthEnvelope {
    id: Id,
    #[serde(rename = "secret")]
    _secret: serde::de::IgnoredAny,
    #[serde(rename = "C")]
    _c: serde::de::IgnoredAny,
}

async fn decode_blind_auth(
    state: &MintState,
    pending: PendingBlindAuth,
) -> Result<BlindAuthToken, Response> {
    let PendingBlindAuth {
        raw,
        keyset_id,
        request,
        coded_request,
    } = pending;

    if coded_request {
        return Err(content_coding_refused());
    }

    let Some(keyset_id) = keyset_id else {
        return Err(into_response(cdk::Error::BlindAuthFailed));
    };

    let keyset = state
        .mint
        .get_keyset_info(&keyset_id)
        .ok_or_else(|| into_response(cdk::Error::UnknownKeySet))?;
    if keyset.unit != CurrencyUnit::Auth {
        return Err(into_response(cdk::Error::BlindAuthFailed));
    }
    if keyset.is_expired() {
        return Err(into_response(cdk::Error::ExpiredKeyset));
    }

    // Map malformed token/witness JSON to structured Cashu error 31002
    // (`BlindAuthFailed`) per NUT-00 / NUT-22.
    let parse = move || {
        BlindAuthToken::from_str(&raw).map_err(|_| into_response(cdk::Error::BlindAuthFailed))
    };
    let mut token = if keyset_id.get_version() != KeySetVersion::Version02 {
        parse()?
    } else {
        state
            .point_decoders
            .run(Admission::Bounded, parse)
            .await
            .map_err(into_response)??
    };
    token.request = request;
    Ok(token)
}

/// Verify authentication for `endpoint`, decoding `Blind-auth` only when the
/// endpoint requires blind auth and bounding v3 point decoding on the router's
/// work pool.
pub(crate) async fn verify_auth(
    state: &MintState,
    auth: AuthHeader,
    endpoint: &ProtectedEndpoint,
) -> Result<(), Response> {
    let Some(auth_required) = state
        .mint
        .is_protected(endpoint)
        .await
        .map_err(into_response)?
    else {
        return Ok(());
    };

    match (auth_required, auth) {
        (AuthRequired::Clear, AuthHeader::Clear(cat)) => {
            state
                .mint
                .verify_clear_auth(cat)
                .await
                .map_err(into_response)?;
        }
        (AuthRequired::Clear, _) => {
            return Err(into_response(cdk::Error::ClearAuthRequired));
        }
        (AuthRequired::Blind, AuthHeader::Blind(pending)) => {
            let token = decode_blind_auth(state, pending).await?;
            let is_v3 = token.auth_proof.keyset_id.get_version() == KeySetVersion::Version02;
            state
                .mint
                .verify_blind_auth(&token)
                .await
                .map_err(into_response)?;
            state
                .mint
                .check_blind_auth_proof_spendable(token.auth_proof)
                .await
                .map_err(|err| {
                    if is_v3 && matches!(err, cdk::Error::TokenAlreadySpent) {
                        into_response(cdk::Error::BlindAuthFailed)
                    } else {
                        into_response(err)
                    }
                })?;
        }
        (AuthRequired::Blind, _) => {
            return Err(into_response(cdk::Error::BlindAuthRequired));
        }
    }

    Ok(())
}

impl<S> FromRequestParts<S> for AuthHeader
where
    S: Send + Sync,
{
    type Rejection = (StatusCode, String);

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        // Check for Blind-auth header without decoding its point payload yet.
        // A v3 BAT signs the request as it arrived (NUT-22), which
        // `blind_auth_request_context` attaches to the pending header entry.
        let pending = match parts.extensions.remove::<PendingBlindAuth>() {
            Some(pending) => Some(pending),
            None => match parts.headers.get(BLIND_AUTH_KEY) {
                None => None,
                Some(bat) if bat.len() > MAX_BLIND_AUTH_HEADER_LEN => {
                    return Err(invalid_blind_auth_rejection());
                }
                Some(_) => match parse_pending_blind_auth(&parts.headers) {
                    Ok(pending) => pending,
                    // Defer bounded malformed Blind-auth rejection until
                    // `verify_auth` confirms the route requires blind auth, so
                    // public endpoints extracting `AuthHeader` (such as
                    // `/v1/checkstate` with auth disabled) ignore stray headers.
                    Err(_) => Some(PendingBlindAuth {
                        raw: String::new(),
                        keyset_id: None,
                        request: None,
                        coded_request: false,
                    }),
                },
            },
        };
        if let Some(pending) = pending {
            return Ok(AuthHeader::Blind(pending));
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

/// Inspect the `Blind-auth` header envelope without decoding curve points.
fn parse_pending_blind_auth(
    headers: &HeaderMap,
) -> Result<Option<PendingBlindAuth>, (StatusCode, String)> {
    let Some(bat) = headers.get(BLIND_AUTH_KEY) else {
        return Ok(None);
    };
    if bat.len() > MAX_BLIND_AUTH_HEADER_LEN {
        return Err(invalid_blind_auth_rejection());
    }
    let raw = bat
        .to_str()
        .map_err(|_| invalid_blind_auth_rejection())?
        .to_owned();
    let encoded = raw
        .strip_prefix("authA")
        .ok_or_else(invalid_blind_auth_rejection)?;
    let json_bytes = decode_base64url(encoded).ok_or_else(invalid_blind_auth_rejection)?;
    let envelope: BlindAuthEnvelope =
        serde_json::from_slice(&json_bytes).map_err(|_| invalid_blind_auth_rejection())?;
    Ok(Some(PendingBlindAuth {
        raw,
        keyset_id: Some(envelope.id),
        request: None,
        coded_request: false,
    }))
}

/// Inspect the request's `Blind-auth` header envelope once, keeping it in the
/// request extensions without decompressing its curve point.
///
/// Returns whether the token targets a v3 keyset, or `None` without the header.
fn parsed_blind_auth_is_v3(req: &mut Request) -> Result<Option<bool>, (StatusCode, String)> {
    if req.extensions().get::<PendingBlindAuth>().is_none() {
        match parse_pending_blind_auth(req.headers())? {
            Some(pending) => {
                req.extensions_mut().insert(pending);
            }
            None => return Ok(None),
        }
    }
    Ok(req.extensions().get::<PendingBlindAuth>().map(|pending| {
        pending
            .keyset_id
            .is_some_and(|id| id.get_version() == KeySetVersion::Version02)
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
        "Unsupported content-coding for v3 Blind-auth request".to_string(),
    )
        .into_response()
}

/// Record the request a v3 blind-auth token arrives with (NUT-22)
///
/// A v3 BAT signs the method, the target (the path relative to the mint URL
/// plus the query, as sent) and `SHA256` of the decoded body bytes (after
/// content coding is removed). This middleware runs on the mint router, after
/// any transport decompression layer, buffers the decoded body within the
/// router's body limit, hashes it, and hands the request on with the same
/// bytes. Requests without a v3 BAT pass through unbuffered.
pub async fn blind_auth_request_context(mut req: Request, next: Next) -> Response {
    match parsed_blind_auth_is_v3(&mut req) {
        Ok(Some(true)) => {}
        // Malformed `Blind-auth` headers pass through so public routes ignore
        // them while protected routes still reject them via `AuthHeader`.
        Ok(_) | Err(_) => return next.run(req).await,
    }

    // NUT-22 hashes the body with any content-coding removed. If a coding
    // other than `identity` is still present here, no decompression layer
    // decoded it, so refuse the request rather than hashing coded bytes.
    if has_content_coding(req.headers()) {
        return content_coding_refused();
    }

    // Buffer the decoded body within the limit the router's handlers read under.
    let (mut parts, body) = req.with_limited_body().into_parts();
    let bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(err) => {
            if err.to_string().contains("length limit exceeded") {
                return (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Request body too large for blind auth".to_string(),
                )
                    .into_response();
            }
            return (
                StatusCode::BAD_REQUEST,
                "Could not decode request body for blind auth".to_string(),
            )
                .into_response();
        }
    };
    let target = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or_else(|| parts.uri.path());
    let context = AuthorizedRequest::new(parts.method.as_str(), target, &bytes);
    if let Some(pending) = parts.extensions.get_mut::<PendingBlindAuth>() {
        pending.request = Some(context);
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
    Json(raw): Json<Box<RawValue>>,
) -> Result<Json<MintResponse>, Response> {
    let cat = match auth {
        AuthHeader::Clear(cat) if !cat.is_empty() => cat,
        _ => {
            tracing::debug!("Received blind auth mint request without cat");
            return Err(into_response(cdk::Error::ClearAuthRequired));
        }
    };

    state
        .mint
        .verify_clear_auth(cat.clone())
        .await
        .map_err(|err| {
            tracing::error!("Could not verify clear auth for blind auth mint: {}", err);
            into_response(err)
        })?;

    let payload: MintAuthRequest = decode(
        &state,
        raw,
        PointBatch::Outputs,
        IntoResponse::into_response,
    )
    .await?;

    let res = state
        .mint
        .mint_blind_auth(AuthToken::ClearAuth(cat), payload)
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

    #[test]
    fn decode_base64url_handles_padded_unpadded_and_invalid_inputs() {
        assert_eq!(decode_base64url(""), Some(Vec::new()));
        assert_eq!(decode_base64url("YQ=="), Some(b"a".to_vec()));
        assert_eq!(decode_base64url("YQ"), Some(b"a".to_vec()));
        assert_eq!(decode_base64url("YWE="), Some(b"aa".to_vec()));
        assert_eq!(decode_base64url("YWE"), Some(b"aa".to_vec()));
        assert_eq!(decode_base64url("YWFh"), Some(b"aaa".to_vec()));
        assert_eq!(decode_base64url("-_8="), Some(vec![0xfb, 0xff]));
        assert_eq!(decode_base64url("-_8"), Some(vec![0xfb, 0xff]));

        // Malformed lengths, padding, alphabet, and non-canonical trailing bits
        assert_eq!(decode_base64url("Y"), None);
        assert_eq!(decode_base64url("YQ="), None);
        assert_eq!(decode_base64url("YWE=="), None);
        assert_eq!(decode_base64url("===="), None);
        assert_eq!(decode_base64url("YR=="), None);
        assert_eq!(decode_base64url("YWF="), None);
        assert_eq!(decode_base64url("+/8="), None);
    }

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

    /// A malformed Blind-auth header is never buffered by
    /// `blind_auth_request_context` (nor given a request context); oversized
    /// bodies hit the route's normal `DefaultBodyLimit`, while bounded requests
    /// reach `verify_auth` which ignores stray headers on public routes and
    /// rejects them on blind-auth-protected routes.
    #[tokio::test]
    async fn malformed_blind_auth_header_is_not_buffered_by_context_middleware() {
        let (status, _) = send(
            context_router(),
            HttpRequest::post("/v1/swap")
                .header(BLIND_AUTH_KEY, "authAnot-a-token")
                .body(Body::from(vec![0u8; 1024]))
                .expect("request"),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

        let (status, body) = send(
            context_router(),
            HttpRequest::post("/v1/swap")
                .header(BLIND_AUTH_KEY, "authAnot-a-token")
                .body(Body::from("{}"))
                .expect("request"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "no context");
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

    /// A malformed `Blind-auth` header must be ignored on public endpoints
    /// (including routes that extract `AuthHeader` when auth is disabled) and
    /// return structured Cashu error `31002` (`BlindAuthFailed`) on blind-auth
    /// protected routes, matching missing-witness and bad-signature rejections
    /// (R2-3, R2-5).
    #[tokio::test]
    async fn malformed_blind_auth_header_ignored_on_public_route_rejected_on_protected() {
        use std::sync::Arc;

        use cdk::mint::MintBuilder;
        use cdk::nuts::{DhkePoint, Method, RoutePath};
        use cdk_common::error::{ErrorCode, ErrorResponse};

        fn encode_base64url(bytes: &[u8]) -> String {
            const TABLE: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
            for chunk in bytes.chunks(3) {
                let b0 = chunk[0] as u32;
                let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
                let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
                let triple = (b0 << 16) | (b1 << 8) | b2;
                out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
                out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
                if chunk.len() > 1 {
                    out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
                }
                if chunk.len() > 2 {
                    out.push(TABLE[(triple & 0x3f) as usize] as char);
                }
            }
            out
        }

        let make_mint = |protect_checkstate: bool| async move {
            let db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
            let auth_db = Arc::new(
                cdk_sqlite::mint::MintSqliteAuthDatabase::new(":memory:")
                    .await
                    .unwrap(),
            );
            let mut builder =
                MintBuilder::new(db.clone()).with_keyset_version(Some(KeySetVersion::Version02));
            builder
                .configure_unit(CurrencyUnit::Sat, Default::default())
                .unwrap();
            let blind_endpoints = if protect_checkstate {
                vec![ProtectedEndpoint::new(Method::Post, RoutePath::Checkstate)]
            } else {
                vec![]
            };
            builder
                .with_auth(
                    auth_db,
                    "https://auth.example.com".to_string(),
                    "client".to_string(),
                    vec![],
                )
                .with_blind_auth(10, blind_endpoints)
                .build_with_seed(db, &[11; 32])
                .await
                .unwrap()
        };

        // 1. Auth disabled on `/v1/checkstate`: malformed Blind-auth header is ignored.
        let open_mint = make_mint(false).await;
        let open_router = crate::create_mint_router(open_mint, vec![]).await.unwrap();
        let (status, _) = send(
            open_router,
            HttpRequest::post("/v1/checkstate")
                .header("content-type", "application/json")
                .header(BLIND_AUTH_KEY, "not-a-valid-bat")
                .body(Body::from(r#"{"Ys":[]}"#))
                .expect("request"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // 2. Blind auth enabled on `/v1/checkstate`: malformed header, missing
        //    witness, malformed witness JSON, and invalid signature ALL return
        //    structured Cashu error 31002 (`BlindAuthFailed`).
        let protected_mint = make_mint(true).await;
        let v3_auth_id = protected_mint
            .auth_keysets()
            .keysets
            .into_iter()
            .find(|ks| ks.active && ks.id.get_version() == KeySetVersion::Version02)
            .expect("v3 auth keyset")
            .id;
        let protected_router = crate::create_mint_router(protected_mint, vec![])
            .await
            .unwrap();

        let (secret, _key) = cdk::secret::Secret::generate_v3();
        let c_hex =
            DhkePoint::from(cdk::nuts::nut01::BlsG1PublicKey::hash_to_curve(b"c")).to_string();
        let make_raw_bat = |witness: Option<&str>| {
            let mut obj = serde_json::json!({
                "id": v3_auth_id.to_string(),
                "secret": secret.to_string(),
                "C": c_hex,
            });
            if let Some(w) = witness {
                obj["witness"] = serde_json::Value::String(w.to_string());
            }
            format!("authA{}", encode_base64url(obj.to_string().as_bytes()))
        };

        for (label, header_val) in [
            ("malformed-header", "not-a-valid-bat".to_string()),
            ("missing-witness", make_raw_bat(None)),
            ("malformed-witness-json", make_raw_bat(Some("{not-json"))),
            (
                "bad-signature-witness",
                make_raw_bat(Some(&format!(r#"{{"sig":"{}"}}"#, "00".repeat(64)))),
            ),
        ] {
            let (status, body) = send(
                protected_router.clone(),
                HttpRequest::post("/v1/checkstate")
                    .header("content-type", "application/json")
                    .header(BLIND_AUTH_KEY, header_val)
                    .body(Body::from(r#"{"Ys":[]}"#))
                    .expect("request"),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{label}");
            let err: ErrorResponse =
                serde_json::from_str(&body).unwrap_or_else(|e| panic!("{label}: {e}: {body}"));
            assert_eq!(err.code, ErrorCode::BlindAuthFailed, "{label}");
        }
    }
}
