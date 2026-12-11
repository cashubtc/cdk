//! Typed canonical codec for Bark custody request transcripts.
//!
//! The wire format preserves `inner_auth` as a leading prefix (so active custody
//! sessions match `request_transcript.starts_with(&action.authorization_context)`),
//! followed by a compact, domain-tagged binary trailer and a trailing big-endian
//! `u32` byte length of that trailer.

use bark::custody::{CustodySessionId, VtxoSigningOperation};
use bitcoin::secp256k1::PublicKey;
use cdk_common::federation::FederationError;
use cdk_federation_bark::FederationBarkCustodyProtocol;

const TRANSCRIPT_TRAILER_MAGIC: &[u8; 8] = b"CDKBKT01";

const KIND_SCHNORR: u8 = 1;
const KIND_SCHNORR_EXIT: u8 = 2;
const KIND_MUSIG2: u8 = 3;
const KIND_MUSIG2_FORFEIT: u8 = 4;

/// Exact drain-transaction parameters needed to deterministically reconstruct
/// a Bark unilateral-exit drain sighash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EmergencyExitDrainParams {
    pub(crate) lock_time_height: u32,
    pub(crate) output_value_sat: u64,
}

/// Protocol-specific payload carried inside [`CustodyRequestTranscript`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CustodyTranscriptPayload {
    /// Ordinary BIP340 Schnorr signing request.
    Schnorr,
    /// Unilateral-exit Schnorr signing request with reconstructed drain parameters.
    SchnorrExit(EmergencyExitDrainParams),
    /// Standard virtual-MuSig2 commitment request.
    Musig2 {
        public_keys: Vec<PublicKey>,
        xonly_tweak: Option<[u8; 32]>,
    },
    /// Round-forfeit virtual-MuSig2 request bound to a verified replacement leaf.
    Musig2Forfeit {
        public_keys: Vec<PublicKey>,
        xonly_tweak: Option<[u8; 32]>,
        leaf_vtxo_bytes: Vec<u8>,
        funding_tx_bytes: Vec<u8>,
    },
}

/// Complete typed trailer appended to Bark's inner authorization bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CustodyRequestTranscript {
    pub(crate) session_id: CustodySessionId,
    pub(crate) locator_index: u32,
    pub(crate) message: [u8; 32],
    pub(crate) operation: VtxoSigningOperation,
    pub(crate) payload: CustodyTranscriptPayload,
}

impl CustodyRequestTranscript {
    /// Encode `inner_auth` plus this trailer into a single canonical transcript.
    pub(crate) fn encode(&self, inner_auth: &[u8]) -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(inner_auth.len() + 160);
        out.extend_from_slice(inner_auth);
        let trailer_start = out.len();
        out.extend_from_slice(TRANSCRIPT_TRAILER_MAGIC);
        let kind = match &self.payload {
            CustodyTranscriptPayload::Schnorr => KIND_SCHNORR,
            CustodyTranscriptPayload::SchnorrExit(_) => KIND_SCHNORR_EXIT,
            CustodyTranscriptPayload::Musig2 { .. } => KIND_MUSIG2,
            CustodyTranscriptPayload::Musig2Forfeit { .. } => KIND_MUSIG2_FORFEIT,
        };
        out.push(kind);
        out.extend_from_slice(&self.session_id.to_bytes());
        out.extend_from_slice(&self.locator_index.to_be_bytes());
        out.extend_from_slice(&self.message);
        out.push(operation_tag(self.operation));
        match &self.payload {
            CustodyTranscriptPayload::Schnorr => {}
            CustodyTranscriptPayload::SchnorrExit(params) => {
                out.extend_from_slice(&params.lock_time_height.to_be_bytes());
                out.extend_from_slice(&params.output_value_sat.to_be_bytes());
            }
            CustodyTranscriptPayload::Musig2 {
                public_keys,
                xonly_tweak,
            } => {
                write_musig2_fields(&mut out, public_keys, *xonly_tweak)?;
            }
            CustodyTranscriptPayload::Musig2Forfeit {
                public_keys,
                xonly_tweak,
                leaf_vtxo_bytes,
                funding_tx_bytes,
            } => {
                write_musig2_fields(&mut out, public_keys, *xonly_tweak)?;
                write_len_prefixed(&mut out, leaf_vtxo_bytes)?;
                write_len_prefixed(&mut out, funding_tx_bytes)?;
            }
        }
        let trailer_len = u32::try_from(out.len() - trailer_start)?;
        out.extend_from_slice(&trailer_len.to_be_bytes());
        Ok(out)
    }

    /// Decode a canonical transcript and verify that its payload matches `protocol`.
    pub(crate) fn decode(
        protocol: FederationBarkCustodyProtocol,
        transcript: &[u8],
    ) -> Result<(&[u8], Self), FederationError> {
        if protocol == FederationBarkCustodyProtocol::ThresholdDh {
            return Err(invalid(
                "Bark action plans do not authorize threshold-DH custody",
            ));
        }
        if transcript.len() < 4 {
            return Err(invalid("Bark custody request transcript is truncated"));
        }
        let body_end = transcript.len() - 4;
        let trailer_len = u32::from_be_bytes([
            transcript[body_end],
            transcript[body_end + 1],
            transcript[body_end + 2],
            transcript[body_end + 3],
        ]) as usize;
        if trailer_len == 0 || trailer_len > body_end {
            return Err(invalid(
                "Bark custody request transcript trailer is invalid",
            ));
        }
        let split = body_end - trailer_len;
        let (inner, mut cursor) = (&transcript[..split], &transcript[split..body_end]);
        if read_fixed::<8>(&mut cursor)? != *TRANSCRIPT_TRAILER_MAGIC {
            return Err(invalid("Bark custody request transcript magic is invalid"));
        }
        let kind = read_u8(&mut cursor)?;
        let session_bytes = read_fixed::<32>(&mut cursor)?;
        let locator_index = u32::from_be_bytes(read_fixed::<4>(&mut cursor)?);
        let message = read_fixed::<32>(&mut cursor)?;
        let operation = parse_operation_tag(read_u8(&mut cursor)?)?;
        let payload = match (protocol, kind) {
            (FederationBarkCustodyProtocol::Frost, KIND_SCHNORR) => {
                CustodyTranscriptPayload::Schnorr
            }
            (FederationBarkCustodyProtocol::Frost, KIND_SCHNORR_EXIT) => {
                let lock_time_height = u32::from_be_bytes(read_fixed::<4>(&mut cursor)?);
                let output_value_sat = u64::from_be_bytes(read_fixed::<8>(&mut cursor)?);
                CustodyTranscriptPayload::SchnorrExit(EmergencyExitDrainParams {
                    lock_time_height,
                    output_value_sat,
                })
            }
            (FederationBarkCustodyProtocol::Musig2, KIND_MUSIG2) => {
                let (public_keys, xonly_tweak) = read_musig2_fields(&mut cursor)?;
                CustodyTranscriptPayload::Musig2 {
                    public_keys,
                    xonly_tweak,
                }
            }
            (FederationBarkCustodyProtocol::Musig2, KIND_MUSIG2_FORFEIT) => {
                let (public_keys, xonly_tweak) = read_musig2_fields(&mut cursor)?;
                let leaf_vtxo_bytes = read_len_prefixed(&mut cursor)?.to_vec();
                let funding_tx_bytes = read_len_prefixed(&mut cursor)?.to_vec();
                CustodyTranscriptPayload::Musig2Forfeit {
                    public_keys,
                    xonly_tweak,
                    leaf_vtxo_bytes,
                    funding_tx_bytes,
                }
            }
            _ => {
                return Err(invalid(
                    "Bark custody transcript kind does not match protocol",
                ));
            }
        };
        if !cursor.is_empty() {
            return Err(invalid(
                "Bark custody request transcript has trailing bytes",
            ));
        }
        let session_id = CustodySessionId::from_bytes(session_bytes)
            .map_err(|_| invalid("Bark custody session identifier is invalid"))?;
        Ok((
            inner,
            Self {
                session_id,
                locator_index,
                message,
                operation,
                payload,
            },
        ))
    }

    pub(crate) fn public_keys(&self) -> &[PublicKey] {
        match &self.payload {
            CustodyTranscriptPayload::Musig2 { public_keys, .. }
            | CustodyTranscriptPayload::Musig2Forfeit { public_keys, .. } => public_keys,
            CustodyTranscriptPayload::Schnorr | CustodyTranscriptPayload::SchnorrExit(_) => &[],
        }
    }

    pub(crate) const fn xonly_tweak(&self) -> Option<[u8; 32]> {
        match &self.payload {
            CustodyTranscriptPayload::Musig2 { xonly_tweak, .. }
            | CustodyTranscriptPayload::Musig2Forfeit { xonly_tweak, .. } => *xonly_tweak,
            CustodyTranscriptPayload::Schnorr | CustodyTranscriptPayload::SchnorrExit(_) => None,
        }
    }

    pub(crate) const fn exit_drain_params(&self) -> Option<EmergencyExitDrainParams> {
        match self.payload {
            CustodyTranscriptPayload::SchnorrExit(params) => Some(params),
            _ => None,
        }
    }

    pub(crate) fn forfeit_leaf(&self) -> Option<(&[u8], &[u8])> {
        match &self.payload {
            CustodyTranscriptPayload::Musig2Forfeit {
                leaf_vtxo_bytes,
                funding_tx_bytes,
                ..
            } => Some((leaf_vtxo_bytes.as_slice(), funding_tx_bytes.as_slice())),
            _ => None,
        }
    }
}

fn write_musig2_fields(
    out: &mut Vec<u8>,
    public_keys: &[PublicKey],
    xonly_tweak: Option<[u8; 32]>,
) -> anyhow::Result<()> {
    let key_count = u8::try_from(public_keys.len())?;
    out.push(key_count);
    for key in public_keys {
        out.extend_from_slice(&key.serialize());
    }
    match xonly_tweak {
        Some(tweak) => {
            out.push(1);
            out.extend_from_slice(&tweak);
        }
        None => out.push(0),
    }
    Ok(())
}

fn read_musig2_fields(
    cursor: &mut &[u8],
) -> Result<(Vec<PublicKey>, Option<[u8; 32]>), FederationError> {
    let count = usize::from(read_u8(cursor)?);
    if count != 2 {
        return Err(invalid("Bark MuSig2 transcript key count is invalid"));
    }
    let mut keys = Vec::with_capacity(count);
    for _ in 0..count {
        let bytes = read_fixed::<33>(cursor)?;
        keys.push(
            PublicKey::from_slice(&bytes)
                .map_err(|_| invalid("Bark MuSig2 transcript public key is invalid"))?,
        );
    }
    let xonly_tweak = match read_u8(cursor)? {
        0 => None,
        1 => Some(read_fixed::<32>(cursor)?),
        _ => return Err(invalid("Bark MuSig2 transcript tweak flag is invalid")),
    };
    Ok((keys, xonly_tweak))
}

fn write_len_prefixed(out: &mut Vec<u8>, bytes: &[u8]) -> anyhow::Result<()> {
    let len = u32::try_from(bytes.len())?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn read_len_prefixed<'a>(cursor: &mut &'a [u8]) -> Result<&'a [u8], FederationError> {
    let len = u32::from_be_bytes(read_fixed::<4>(cursor)?) as usize;
    let (value, rest) = cursor
        .split_at_checked(len)
        .ok_or_else(|| invalid("Bark transcript field length exceeds buffer"))?;
    *cursor = rest;
    Ok(value)
}

pub(super) fn read_fixed<const N: usize>(cursor: &mut &[u8]) -> Result<[u8; N], FederationError> {
    let (head, rest) = cursor
        .split_at_checked(N)
        .ok_or_else(|| invalid("Bark transcript is truncated"))?;
    *cursor = rest;
    head.try_into()
        .map_err(|_| invalid("Bark transcript fixed slice conversion failed"))
}

fn read_u8(cursor: &mut &[u8]) -> Result<u8, FederationError> {
    Ok(read_fixed::<1>(cursor)?[0])
}

pub(crate) const fn operation_tag(operation: VtxoSigningOperation) -> u8 {
    match operation {
        VtxoSigningOperation::Arkoor => 1,
        VtxoSigningOperation::Forfeit => 2,
        VtxoSigningOperation::Offboard => 3,
        VtxoSigningOperation::Board => 4,
        VtxoSigningOperation::Round => 5,
        VtxoSigningOperation::LightningSend => 6,
        VtxoSigningOperation::LightningReceive => 7,
        VtxoSigningOperation::Attestation => 8,
        VtxoSigningOperation::UnilateralExit => 9,
        VtxoSigningOperation::MailboxBlinding => 10,
    }
}

pub(crate) fn parse_operation_tag(tag: u8) -> Result<VtxoSigningOperation, FederationError> {
    match tag {
        1 => Ok(VtxoSigningOperation::Arkoor),
        2 => Ok(VtxoSigningOperation::Forfeit),
        3 => Ok(VtxoSigningOperation::Offboard),
        4 => Ok(VtxoSigningOperation::Board),
        5 => Ok(VtxoSigningOperation::Round),
        6 => Ok(VtxoSigningOperation::LightningSend),
        7 => Ok(VtxoSigningOperation::LightningReceive),
        8 => Ok(VtxoSigningOperation::Attestation),
        9 => Ok(VtxoSigningOperation::UnilateralExit),
        10 => Ok(VtxoSigningOperation::MailboxBlinding),
        _ => Err(invalid("Bark transcript signing operation tag is invalid")),
    }
}

fn invalid(reason: &'static str) -> FederationError {
    FederationError::FrostSigningInvalid { reason }
}
