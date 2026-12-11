//! Binary evidence codecs and semantic transition builders for the Bark runtime.

use bark::ark::ProtocolEncoding;
use cdk_common::federation::FederationOperationId;
use cdk_federation_bark::{
    federation_bark_artifact, federation_bark_digest, FederationBarkActionId,
    FederationBarkArtifact, FederationBarkArtifactKind, FederationBarkDigest,
    FederationBarkExternalId,
};
use sha2::{Digest, Sha256};

use crate::Error;

pub(super) mod maintenance;
pub(super) mod receive;
pub(super) mod send;

pub(super) fn bark_artifact(
    kind: FederationBarkArtifactKind,
    bytes: Vec<u8>,
) -> Result<FederationBarkArtifact, Error> {
    federation_bark_artifact(kind, bytes)
        .map_err(|_| Error::invalid_artifact("failed to hash Bark artifact"))
}

pub(super) fn bark_digest(bytes: &[u8]) -> Result<FederationBarkDigest, Error> {
    federation_bark_digest(bytes)
        .map_err(|_| Error::invalid_artifact("failed to compute Bark digest"))
}

pub(super) fn receive_external_id(
    domain: &[u8],
    action_id: FederationBarkActionId,
    predecessor: FederationOperationId,
    attempt: u32,
) -> Result<FederationBarkExternalId, Error> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(domain);
    bytes.extend_from_slice(&action_id.to_bytes());
    bytes.extend_from_slice(&predecessor.to_bytes());
    bytes.extend_from_slice(&attempt.to_be_bytes());
    FederationBarkExternalId::from_bytes(Sha256::digest(bytes).into())
        .map_err(|_| Error::invalid_artifact("failed to derive receive external ID"))
}

pub(super) fn append_bounded_bytes(target: &mut Vec<u8>, bytes: &[u8]) -> Result<(), Error> {
    let length = u64::try_from(bytes.len()).map_err(|_| Error::ReceiveObservationFailed)?;
    target.extend_from_slice(&length.to_be_bytes());
    target.extend_from_slice(bytes);
    Ok(())
}

pub(super) fn append_vtxos(
    bytes: &mut Vec<u8>,
    vtxos: &[bark::ark::vtxo::Vtxo<bark::ark::vtxo::Full>],
    overflow_error: Error,
) -> Result<(), Error> {
    bytes.extend_from_slice(
        &u32::try_from(vtxos.len())
            .map_err(|_| overflow_error)?
            .to_be_bytes(),
    );
    for vtxo in vtxos {
        append_bounded_bytes(bytes, &vtxo.serialize())?;
    }
    Ok(())
}

pub(super) fn take_bytes<'a>(bytes: &mut &'a [u8], length: usize) -> Option<&'a [u8]> {
    let (value, remaining) = bytes.split_at_checked(length)?;
    *bytes = remaining;
    Some(value)
}

pub(super) fn take_array<const N: usize>(bytes: &mut &[u8], err: Error) -> Result<[u8; N], Error> {
    take_bytes(bytes, N)
        .and_then(|value| value.try_into().ok())
        .ok_or(err)
}

pub(super) fn take_bounded<'a>(bytes: &mut &'a [u8], err: Error) -> Result<&'a [u8], Error> {
    let length = u64::from_be_bytes(take_array::<8>(bytes, err)?);
    let length = usize::try_from(length).map_err(|_| err)?;
    take_bytes(bytes, length).ok_or(err)
}

pub(super) fn take_vtxos(
    bytes: &mut &[u8],
    err: Error,
) -> Result<Vec<bark::ark::vtxo::Vtxo<bark::ark::vtxo::Full>>, Error> {
    let count = u32::from_be_bytes(take_array::<4>(bytes, err)?);
    if count > 1_024 {
        return Err(err);
    }
    (0..count)
        .map(|_| {
            let encoded = take_bounded(bytes, err)?;
            let vtxo = bark::ark::vtxo::Vtxo::deserialize(encoded).map_err(|_| err)?;
            if vtxo.serialize() != encoded {
                return Err(err);
            }
            Ok(vtxo)
        })
        .collect()
}
