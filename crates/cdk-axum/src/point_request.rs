//! Admit mint request arrays before decoding their protocol points.

use std::collections::HashSet;

use axum::extract::rejection::JsonRejection;
use axum::extract::Json;
use axum::response::Response;
use cdk::nuts::Id;
use cdk_common::work_pool::Admission;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::{into_response, MintState};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PointBatch {
    Spend,
    Outputs,
    /// Restore queries identify historical signatures by blinded point,
    /// including when the signatory no longer has the corresponding keyset.
    Restore,
}

#[derive(Deserialize)]
struct KeysetRef {
    id: Id,
    #[serde(
        default,
        rename = "B_pq",
        alias = "C_pq",
        deserialize_with = "field_present"
    )]
    pq: bool,
}

fn field_present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    serde::de::IgnoredAny::deserialize(d)?;
    Ok(true)
}

#[derive(Deserialize)]
struct OutputRefs {
    outputs: Option<Vec<KeysetRef>>,
}

#[derive(Deserialize)]
struct InputOutputRefs {
    #[serde(default, deserialize_with = "field_present")]
    pq_proofs: bool,
    inputs: Vec<KeysetRef>,
    outputs: Option<Vec<KeysetRef>>,
}

/// Decode using the same bytes inspected at admission, preserving Serde's
/// duplicate-field checks and Axum's normal JSON rejection responses.
///
/// Callers must verify authentication before invoking this function so
/// unauthenticated requests cannot reach v3 point decoding or occupy the
/// decoder pool.
pub(crate) async fn decode<T>(
    state: &MintState,
    raw: Box<RawValue>,
    batch: PointBatch,
    json_error: fn(JsonRejection) -> Response,
) -> Result<T, Response>
where
    T: DeserializeOwned + Send + 'static,
{
    let bytes = raw.get().as_bytes();
    let (inputs, outputs, batches) = if batch == PointBatch::Spend {
        let Json(refs) = Json::<InputOutputRefs>::from_bytes(bytes).map_err(json_error)?;
        (refs.inputs, refs.outputs, refs.pq_proofs)
    } else {
        let Json(refs) = Json::<OutputRefs>::from_bytes(bytes).map_err(json_error)?;
        (Vec::new(), refs.outputs, false)
    };
    let outputs = outputs.unwrap_or_default();
    if inputs.len() > state.mint.max_inputs() {
        return Err(into_response(cdk::Error::MaxInputsExceeded {
            actual: inputs.len(),
            max: state.mint.max_inputs(),
        }));
    }
    if outputs.len() > state.mint.max_outputs() {
        return Err(into_response(cdk::Error::MaxOutputsExceeded {
            actual: outputs.len(),
            max: state.mint.max_outputs(),
        }));
    }

    let hybrid = batches
        || inputs
            .iter()
            .chain(&outputs)
            .any(|r| r.pq || r.id.get_version() == cdk::nuts::KeySetVersion::Version03);
    let bls_keysets: HashSet<_> = inputs
        .into_iter()
        .chain(outputs)
        .map(|item| item.id)
        .filter(|id| id.get_version().uses_nutroot())
        .collect();
    let decode_body = move || {
        Json::<T>::from_bytes(raw.get().as_bytes())
            .map(|json| json.0)
            .map_err(|error| {
                if hybrid {
                    into_response(cdk::error::ErrorResponse {
                        code: cdk::error::ErrorCode::MalformedHybridProof,
                        detail: error.body_text(),
                    })
                } else {
                    json_error(error)
                }
            })
    };
    if bls_keysets.is_empty() {
        return decode_body();
    }
    for id in bls_keysets {
        if batch != PointBatch::Restore && state.mint.get_keyset_info(&id).is_none() {
            return Err(into_response(cdk::Error::UnknownKeySet));
        }
    }

    state
        .point_decoders
        .run(Admission::Bounded, decode_body)
        .await
        .map_err(into_response)?
}
