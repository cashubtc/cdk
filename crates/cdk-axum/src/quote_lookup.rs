use axum::extract::{rejection::JsonRejection, DefaultBodyLimit, Path, Request, State};
use axum::http::header::{HeaderValue, CACHE_CONTROL};
use axum::middleware::{from_fn, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Extension, Json, Router};
use cdk::mint::{MintQuoteResponse, QuoteId};
use cdk::nuts::nut21::{Method, ProtectedEndpoint, RoutePath};
use cdk::nuts::nutxx::{self, PostMintQuotesByPubkeyResponse};
use cdk::nuts::PaymentMethod;
use cdk_common::util::unix_time;
use serde::{Serialize, Serializer};
use serde_json::Value;

use crate::auth::AuthHeader;
use crate::router_handlers::into_response;
use crate::MintState;

const LOOKUP_BODY_LIMIT: usize = 16 * 1024;

#[derive(Clone, Copy)]
struct ReceivedAt(u64);

pub(crate) fn router() -> Router<MintState> {
    Router::new().route(
        "/mint/quote/{method}/pubkey",
        post(lookup)
            .layer(DefaultBodyLimit::max(LOOKUP_BODY_LIMIT))
            .layer(from_fn(lookup_headers)),
    )
}

async fn lookup_headers(mut request: Request, next: Next) -> Response {
    request.extensions_mut().insert(ReceivedAt(unix_time()));
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn lookup(
    auth: AuthHeader,
    State(state): State<MintState>,
    Path(path): Path<String>,
    Extension(received_at): Extension<ReceivedAt>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, Response> {
    let method = PaymentMethod::from(path.as_str());
    if method.as_str() != path || !method.is_valid_method_name() {
        return Err(into_response(cdk::Error::InvalidPaymentMethod));
    }
    let endpoint = ProtectedEndpoint::new(Method::Post, RoutePath::MintQuoteLookup(path));
    state.verify_auth(auth, &endpoint).await?;
    let Json(body) =
        body.map_err(|_| into_response(cdk::Error::from(nutxx::Error::InvalidRequest)))?;
    let page = state
        .mint
        .lookup_mint_quotes(&method, body, received_at.0)
        .await
        .map_err(|error| match error {
            cdk::Error::Database(_) | cdk::Error::SerdeJsonError(_) => {
                into_response(cdk::Error::Internal)
            }
            error => into_response(error),
        })?;
    Ok(Json(PostMintQuotesByPubkeyResponse {
        quotes: page.quotes.iter().map(WireQuote).collect(),
        next_cursor: page.next_cursor,
    })
    .into_response())
}

struct WireQuote<'a>(&'a MintQuoteResponse<QuoteId>);

impl Serialize for WireQuote<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            MintQuoteResponse::Bolt11(quote) => quote.serialize(serializer),
            MintQuoteResponse::Bolt12(quote) => quote.serialize(serializer),
            MintQuoteResponse::Onchain(quote) => quote.serialize(serializer),
            MintQuoteResponse::Custom { response, .. } => response.serialize(serializer),
        }
    }
}
