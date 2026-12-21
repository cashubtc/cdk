use std::str::FromStr;

use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use cdk::nuts::nut21::ProtectedEndpoint;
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
/// compressed point, and optional DLEQ for legacy keysets), which fits well
/// within 4 KiB even at maximum proof-secret size.
const MAX_BLIND_AUTH_HEADER_LEN: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthHeader {
    /// Clear Auth token
    Clear(String),
    /// Raw Blind Auth header value, decoded only when an endpoint requires
    /// blind auth.
    Blind(String),
    /// No auth
    None,
}

fn invalid_blind_auth_response() -> Response {
    (
        StatusCode::BAD_REQUEST,
        "Invalid Blind-auth header value".to_string(),
    )
        .into_response()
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
struct BlindAuthKeysetRef {
    id: Id,
}

async fn decode_blind_auth(state: &MintState, raw: String) -> Result<BlindAuthToken, Response> {
    if raw.len() > MAX_BLIND_AUTH_HEADER_LEN {
        return Err(invalid_blind_auth_response());
    }

    let encoded = raw
        .strip_prefix("authA")
        .ok_or_else(invalid_blind_auth_response)?;
    let json_bytes = decode_base64url(encoded).ok_or_else(invalid_blind_auth_response)?;
    let keyset_ref: BlindAuthKeysetRef =
        serde_json::from_slice(&json_bytes).map_err(|_| invalid_blind_auth_response())?;

    let keyset = state
        .mint
        .get_keyset_info(&keyset_ref.id)
        .ok_or_else(|| into_response(cdk::Error::UnknownKeySet))?;
    if keyset.unit != CurrencyUnit::Auth {
        return Err(into_response(cdk::Error::BlindAuthFailed));
    }
    if keyset.is_expired() {
        return Err(into_response(cdk::Error::ExpiredKeyset));
    }

    let parse = move || BlindAuthToken::from_str(&raw).map_err(|_| invalid_blind_auth_response());
    if keyset_ref.id.get_version() != KeySetVersion::Version02 {
        return parse();
    }

    state
        .point_decoders
        .run(Admission::Bounded, parse)
        .await
        .map_err(into_response)?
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
        (AuthRequired::Blind, AuthHeader::Blind(raw)) => {
            let token = decode_blind_auth(state, raw).await?;
            state
                .mint
                .verify_blind_auth(&token)
                .await
                .map_err(into_response)?;
            state
                .mint
                .check_blind_auth_proof_spendable(token.auth_proof)
                .await
                .map_err(into_response)?;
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
        if let Some(bat) = parts.headers.get(BLIND_AUTH_KEY) {
            if bat.len() > MAX_BLIND_AUTH_HEADER_LEN {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Invalid Blind-auth header value".to_string(),
                ));
            }
            let token = bat
                .to_str()
                .map_err(|_| {
                    (
                        StatusCode::BAD_REQUEST,
                        "Invalid Blind-auth header value".to_string(),
                    )
                })?
                .to_owned();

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
}
