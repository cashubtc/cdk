use std::convert::Infallible;
use std::time::Duration;

use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use cdk_common::error::{ErrorCode, ErrorResponse};
use cdk_common::mint_url::MintUrl;
use cdk_common::nutxx::{BatchRequest, SequenceRange};

use crate::{into_response, MintState};

async fn issuer(state: &MintState, headers: &HeaderMap) -> Result<MintUrl, Response> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(unauthorized)?;
    state
        .mint
        .authenticate_firehose(token)
        .await
        .map_err(into_response)?
        .ok_or_else(unauthorized)
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
    )
        .into_response()
}

fn bad_sequence() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(ErrorResponse::new(
            ErrorCode::Unknown(33005),
            "Firehose sequence out of range".to_owned(),
        )),
    )
        .into_response()
}

pub(crate) async fn batch(
    State(state): State<MintState>,
    headers: HeaderMap,
    Json(request): Json<BatchRequest>,
) -> Result<impl IntoResponse, Response> {
    let issuer = issuer(&state, &headers).await?;
    let page = state
        .mint
        .firehose_batch(&issuer, request)
        .await
        .map_err(into_response)?
        .ok_or_else(bad_sequence)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(page)))
}

pub(crate) async fn sse(
    State(state): State<MintState>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, Response> {
    let issuer = issuer(&state, &headers).await?;
    let from = match headers.get("last-event-id") {
        None => 0,
        Some(value) => value
            .to_str()
            .ok()
            .and_then(|id| id.parse::<i64>().ok())
            .filter(|id| *id >= 0)
            .and_then(|id| id.checked_add(1))
            .ok_or_else(bad_sequence)?,
    };
    let guard = state.mint.track_connection().map_err(into_response)?;
    let stream = futures::stream::unfold(
        (
            state.mint,
            issuer,
            guard,
            Some(from),
            Vec::new().into_iter(),
        ),
        |(mint, issuer, guard, from, mut queued)| async move {
            let mut from = from?;
            loop {
                if let Some(event) = queued.next() {
                    return Some((
                        Ok::<_, Infallible>(event),
                        (mint, issuer, guard, Some(from), queued),
                    ));
                }
                let request = BatchRequest {
                    ranges: vec![SequenceRange { from, to: None }],
                    indexes: Vec::new(),
                };
                let page = tokio::select! {
                    _ = guard.closed() => return None,
                    page = mint.firehose_batch(&issuer, request) => page,
                };
                let page = match page {
                    Ok(Some(page)) => page,
                    Ok(None) => return None,
                    Err(error) => {
                        tracing::warn!(%error, "Firehose read failed");
                        return None;
                    }
                };
                if from - 1 > page.latest {
                    // An ahead-of-head cursor requires a new catch-up.
                    let reset = Event::default()
                        .event("reset")
                        .data(format!(r#"{{"earliest":0,"latest":{}}}"#, page.latest));
                    return Some((
                        Ok(reset),
                        (mint, issuer, guard, None, Vec::new().into_iter()),
                    ));
                }
                if let Some(last) = page.events.last() {
                    from = last.seq.checked_add(1)?;
                    queued = page
                        .events
                        .into_iter()
                        .map(|event| {
                            Event::default()
                                .event("proof_state")
                                .id(event.seq.to_string())
                                .json_data(event)
                        })
                        .collect::<Result<Vec<_>, _>>()
                        .ok()?
                        .into_iter();
                } else {
                    tokio::select! {
                        _ = guard.closed() => return None,
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    }
                }
            }
        },
    );
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Sse::new(stream).keep_alive(KeepAlive::default()),
    ))
}
