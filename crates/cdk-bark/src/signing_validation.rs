//! Independent signer-side validation of Bark threshold custody requests.
//!
//! Every honest signer reconstructs the exact Bark signing transcript and
//! message commitment from the consensus-accepted [`FederationBarkActionPlan`]
//! before committing nonces or releasing FROST / virtual-MuSig2 shares.

use std::io::Cursor;

use bark::ark::arkoor::package::ArkoorPackageBuilder;
use bark::ark::arkoor::ArkoorDestination;
use bark::ark::attestations::{
    ArkoorCosignAttestation, Challenge, DelegatedRoundParticipationAttestation,
    RoundAttemptAttestation,
};
use bark::ark::forfeit::HashLockedForfeitBundle;
use bark::ark::musig;
use bark::ark::tree::signed::{ExternalLeafVtxoCosignContext, UnlockHash};
use bark::ark::vtxo::policy::VtxoPolicy;
use bark::ark::vtxo::{
    Full, TapScriptClause, TransitionKind, Vtxo, VtxoClause, VtxoValidationError,
};
use bark::ark::{ProtocolEncoding, SignedVtxoRequest, VtxoRequest};
use bark::custody::{CustodySessionContext, CustodySessionId, VtxoSigningOperation};
use bitcoin::consensus::Decodable;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::{schnorr, PublicKey};
use bitcoin::sighash::{Prevouts, SighashCache, TapSighashType};
use bitcoin::taproot::{LeafVersion, TapLeafHash};
use bitcoin::{
    absolute, transaction, Amount as BitcoinAmount, FeeRate, ScriptBuf, Sequence, Transaction,
    TxIn, TxOut, Witness,
};
use cdk_common::federation::FederationError;
use cdk_federation_bark::{
    FederationBarkActionKind, FederationBarkActionPlan, FederationBarkArtifactKind,
    FederationBarkCustodyProtocol, FederationBarkDigest, FederationBarkExitRequest,
    FederationBarkFrostAuthorization, FederationBarkVtxoId, FederationBarkVtxoInput,
};
use cdk_frost_bark::{BarkKeyLocator, FrostBark};

const SCHNORR_REQUEST_TAG: &[u8] = b"cdk/bark/schnorr-request/v1";
pub(crate) const SCHNORR_EXIT_REQUEST_TAG: &[u8] = b"cdk/bark/schnorr-exit-request/v1";
const MUSIG2_REQUEST_TAG: &[u8] = b"cdk/bark/musig2-request/v1";
pub(crate) const MUSIG2_FORFEIT_REQUEST_TAG: &[u8] = b"cdk/bark/musig2-forfeit-request/v1";
const LIGHTNING_SEND_DOMAIN: &[u8] = b"bark/lightning-send-authorization/v1";
const LIGHTNING_REVOCATION_DOMAIN: &[u8] = b"bark/lightning-revocation-authorization/v1";
const ROUND_ATTEMPT_DOMAIN: &[u8] = b"bark/round-attempt-authorization/v1";
const DELEGATED_ROUND_DOMAIN: &[u8] = b"bark/delegated-round-authorization/v1";
pub(crate) const ROUND_LEAF_DOMAIN: &[u8] = b"bark/round-leaf-authorization/v1";
const ROUND_FORFEIT_DOMAIN: &[u8] = b"bark/round-forfeit-authorization/v1";
const UNILATERAL_EXIT_DOMAIN: &[u8] = b"bark/unilateral-exit-authorization/v1";
/// P2TR dust threshold in satoshis matching `bark::ark::bitcoin_ext::P2TR_DUST`.
const EMERGENCY_EXIT_P2TR_DUST_SAT: u64 = 330;

/// Fixed byte length of `schnorr_request_transcript`'s structured trailer:
/// `len(27) + tag(27) + len(32) + session(32) + len(4) + locator(4) + len(32) + msg(32) + op(1)`.
const SCHNORR_TRAILER_LEN: usize = 4 + 27 + 4 + 32 + 4 + 4 + 4 + 32 + 1;
/// Fixed byte length of `schnorr_exit_request_transcript`'s structured trailer:
/// `len(32) + tag(32) + len(32) + session(32) + len(4) + locator(4) + len(32) + msg(32) + op(1) + len(4) + lock_time_height(4) + len(8) + output_value_sat(8)`.
const SCHNORR_EXIT_TRAILER_LEN: usize = 4 + 32 + 4 + 32 + 4 + 4 + 4 + 32 + 1 + 4 + 4 + 4 + 8;
/// Fixed byte length of a 2-key `musig_request_transcript` trailer without tweak:
/// `len(26) + tag(26) + len(32) + session(32) + len(4) + locator(4) + len(32) + msg(32) + op(1) + 2*(len(33)+33) + tweak_flag(1)`.
const MUSIG2_TRAILER_NO_TWEAK_LEN: usize = 4 + 26 + 4 + 32 + 4 + 4 + 4 + 32 + 1 + 2 * (4 + 33) + 1;
/// Fixed byte length of a 2-key `musig_request_transcript` trailer with tweak.
const MUSIG2_TRAILER_WITH_TWEAK_LEN: usize = MUSIG2_TRAILER_NO_TWEAK_LEN + 4 + 32;

/// Validated cryptographic parameters extracted from a Bark custody transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedBarkSigningTranscript {
    /// Expected user and server outer keys for virtual MuSig2, in the order
    /// `cdk_frost::canonical_virtual_musig_outer_pubkeys` defines.
    pub musig_outer_keys: Option<[[u8; 33]; 2]>,
    /// Expected x-only taproot tweak for virtual MuSig2.
    pub musig_xonly_tweak: Option<[u8; 32]>,
    /// Re-derived 32-byte signing message.
    pub message: [u8; 32],
}

struct ParsedTrailer {
    session_id: CustodySessionId,
    locator_index: u32,
    message: [u8; 32],
    operation: VtxoSigningOperation,
    public_keys: Vec<PublicKey>,
    xonly_tweak: Option<[u8; 32]>,
    exit_drain_params: Option<EmergencyExitDrainParams>,
    forfeit_leaf: Option<(Vec<u8>, Vec<u8>)>,
}

/// Exact drain-transaction parameters needed to deterministically reconstruct
/// a Bark unilateral-exit drain sighash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EmergencyExitDrainParams {
    pub(crate) lock_time_height: u32,
    pub(crate) output_value_sat: u64,
}

/// Independently parse `typed.request_transcript`, bind it to `plan`, and
/// cryptographically re-derive `typed.message` (and MuSig2 outer keys/tweak).
///
/// `attempt` is the accepted authorization's signing attempt and
/// `resumed_round_attempt` the earlier refresh attempt it records, if any.
/// Bark derives every custody session identifier from one attempt: the
/// recorded round's attempt when it finishes that round, otherwise its own.
pub fn validate_bark_signing_transcript(
    plan: &FederationBarkActionPlan,
    plan_commitment: FederationBarkDigest,
    attempt: u32,
    resumed_round_attempt: Option<u32>,
    adapter: &FrostBark,
    server_pubkey: PublicKey,
    typed: &FederationBarkFrostAuthorization,
) -> Result<ValidatedBarkSigningTranscript, FederationError> {
    let max_ordinals = u32::try_from(
        plan.inputs
            .len()
            .saturating_add(plan.outputs.len())
            .saturating_mul(8)
            .saturating_add(16),
    )
    .unwrap_or(u32::MAX);
    if typed.reference.object_ordinal >= max_ordinals {
        return Err(invalid(
            "Bark custody object ordinal exceeds the accepted plan bound",
        ));
    }

    let derived_key = adapter
        .derive(BarkKeyLocator::vtxo(typed.reference.locator.index))
        .map_err(|_| invalid("Bark VTXO key derivation failed"))?
        .public_key();

    let (inner_auth, trailer) =
        parse_request_transcript(typed.reference.protocol, &typed.request_transcript)?;

    if trailer.locator_index != typed.reference.locator.index || trailer.message != typed.message {
        return Err(invalid(
            "Bark custody transcript trailer differs from authorization fields",
        ));
    }

    let musig_outer_keys = match typed.reference.protocol {
        FederationBarkCustodyProtocol::Frost => None,
        FederationBarkCustodyProtocol::Musig2 => {
            if trailer.public_keys.len() != 2
                || trailer.public_keys[0] != derived_key
                || trailer.public_keys[1] != server_pubkey
            {
                return Err(invalid(
                    "Bark MuSig2 transcript public keys differ from derived VTXO and server keys",
                ));
            }
            Some(cdk_frost::canonical_virtual_musig_outer_pubkeys([
                derived_key.serialize(),
                server_pubkey.serialize(),
            ]))
        }
        FederationBarkCustodyProtocol::ThresholdDh => {
            return Err(invalid(
                "Bark action plans do not authorize threshold-DH custody",
            ));
        }
    };

    let session_attempt = match resumed_round_attempt {
        None => attempt,
        Some(round_attempt)
            if plan.kind == FederationBarkActionKind::Refresh
                && round_attempt >= plan.attempt
                && round_attempt < attempt =>
        {
            round_attempt
        }
        Some(_) => {
            return Err(invalid(
                "Bark resumed round attempt is not an earlier attempt of this refresh",
            ));
        }
    };
    let session_ctx = CustodySessionContext::new(plan.action_id.to_bytes(), session_attempt)
        .map_err(|_| invalid("Bark custody session context is invalid"))?;

    if trailer.exit_drain_params.is_some() && plan.kind != FederationBarkActionKind::EmergencyExit {
        return Err(invalid(
            "Bark non-exit action may not carry emergency exit drain parameters",
        ));
    }
    if trailer.forfeit_leaf.is_some()
        && (plan.kind != FederationBarkActionKind::Refresh
            || trailer.operation != VtxoSigningOperation::Forfeit)
    {
        return Err(invalid(
            "Bark non-forfeit action may not carry round-forfeit leaf evidence",
        ));
    }

    match plan.kind {
        FederationBarkActionKind::IncomingClaim => validate_incoming_claim(
            plan,
            plan_commitment,
            adapter,
            server_pubkey,
            derived_key,
            typed,
            inner_auth,
            &trailer,
            session_ctx,
        )?,
        FederationBarkActionKind::FailedSendRevocation => validate_failed_send_revocation(
            plan,
            plan_commitment,
            adapter,
            server_pubkey,
            derived_key,
            typed,
            inner_auth,
            &trailer,
            session_ctx,
        )?,
        FederationBarkActionKind::LightningSend => validate_lightning_send(
            plan,
            plan_commitment,
            adapter,
            server_pubkey,
            derived_key,
            typed,
            inner_auth,
            &trailer,
            session_ctx,
        )?,
        FederationBarkActionKind::Refresh => validate_refresh(
            plan,
            plan_commitment,
            adapter,
            server_pubkey,
            derived_key,
            typed,
            inner_auth,
            &trailer,
            session_ctx,
        )?,
        FederationBarkActionKind::EmergencyExit => validate_emergency_exit(
            plan,
            plan_commitment,
            adapter,
            server_pubkey,
            derived_key,
            typed,
            inner_auth,
            &trailer,
            session_ctx,
        )?,
    }

    Ok(ValidatedBarkSigningTranscript {
        musig_outer_keys,
        musig_xonly_tweak: trailer.xonly_tweak,
        message: typed.message,
    })
}

fn parse_request_transcript(
    protocol: FederationBarkCustodyProtocol,
    transcript: &[u8],
) -> Result<(&[u8], ParsedTrailer), FederationError> {
    match protocol {
        FederationBarkCustodyProtocol::Frost => {
            let (split, is_exit) = if transcript.len() >= SCHNORR_EXIT_TRAILER_LEN
                && starts_with_len_prefixed(
                    &transcript[transcript.len() - SCHNORR_EXIT_TRAILER_LEN..],
                    SCHNORR_EXIT_REQUEST_TAG,
                ) {
                (transcript.len() - SCHNORR_EXIT_TRAILER_LEN, true)
            } else if transcript.len() >= SCHNORR_TRAILER_LEN
                && starts_with_len_prefixed(
                    &transcript[transcript.len() - SCHNORR_TRAILER_LEN..],
                    SCHNORR_REQUEST_TAG,
                )
            {
                (transcript.len() - SCHNORR_TRAILER_LEN, false)
            } else {
                return Err(invalid(
                    "Bark Schnorr request transcript trailer is invalid",
                ));
            };
            let (inner, tail) = transcript.split_at(split);
            let mut cursor = tail;
            let tag = read_len_prefixed(&mut cursor)?;
            let expected_tag = if is_exit {
                SCHNORR_EXIT_REQUEST_TAG
            } else {
                SCHNORR_REQUEST_TAG
            };
            if tag != expected_tag {
                return Err(invalid("Bark Schnorr request transcript tag is invalid"));
            }
            let session_bytes = read_len_prefixed_array::<32>(&mut cursor)?;
            let locator_bytes = read_len_prefixed_array::<4>(&mut cursor)?;
            let message = read_len_prefixed_array::<32>(&mut cursor)?;
            let op_byte = read_u8(&mut cursor)?;
            let exit_drain_params = if is_exit {
                let lock_time_height =
                    u32::from_be_bytes(read_len_prefixed_array::<4>(&mut cursor)?);
                let output_value_sat =
                    u64::from_be_bytes(read_len_prefixed_array::<8>(&mut cursor)?);
                Some(EmergencyExitDrainParams {
                    lock_time_height,
                    output_value_sat,
                })
            } else {
                None
            };
            if !cursor.is_empty() {
                return Err(invalid(
                    "Bark Schnorr request transcript has trailing bytes",
                ));
            }
            let session_id = CustodySessionId::from_bytes(session_bytes)
                .map_err(|_| invalid("Bark custody session identifier is invalid"))?;
            Ok((
                inner,
                ParsedTrailer {
                    session_id,
                    locator_index: u32::from_be_bytes(locator_bytes),
                    message,
                    operation: parse_operation_tag(op_byte)?,
                    public_keys: Vec::new(),
                    xonly_tweak: None,
                    exit_drain_params,
                    forfeit_leaf: None,
                },
            ))
        }
        FederationBarkCustodyProtocol::Musig2 => {
            if let Some((inner, tail)) = split_forfeit_musig2_trailer(transcript) {
                let mut cursor = tail;
                let tag = read_len_prefixed(&mut cursor)?;
                if tag != MUSIG2_FORFEIT_REQUEST_TAG {
                    return Err(invalid("Bark MuSig2 forfeit transcript tag is invalid"));
                }
                let session_bytes = read_len_prefixed_array::<32>(&mut cursor)?;
                let locator_bytes = read_len_prefixed_array::<4>(&mut cursor)?;
                let message = read_len_prefixed_array::<32>(&mut cursor)?;
                let op_byte = read_u8(&mut cursor)?;
                let pk0_bytes = read_len_prefixed_array::<33>(&mut cursor)?;
                let pk1_bytes = read_len_prefixed_array::<33>(&mut cursor)?;
                let pk0 = PublicKey::from_slice(&pk0_bytes)
                    .map_err(|_| invalid("Bark MuSig2 transcript public key is invalid"))?;
                let pk1 = PublicKey::from_slice(&pk1_bytes)
                    .map_err(|_| invalid("Bark MuSig2 transcript public key is invalid"))?;
                let xonly_tweak = match read_u8(&mut cursor)? {
                    0 => None,
                    1 => Some(read_len_prefixed_array::<32>(&mut cursor)?),
                    _ => return Err(invalid("Bark MuSig2 transcript tweak flag is invalid")),
                };
                let leaf_vtxo_bytes = read_len_prefixed(&mut cursor)?.to_vec();
                let funding_tx_bytes = read_len_prefixed(&mut cursor)?.to_vec();
                if !cursor.is_empty() {
                    return Err(invalid(
                        "Bark MuSig2 forfeit request transcript has trailing bytes",
                    ));
                }
                let session_id = CustodySessionId::from_bytes(session_bytes)
                    .map_err(|_| invalid("Bark custody session identifier is invalid"))?;
                return Ok((
                    inner,
                    ParsedTrailer {
                        session_id,
                        locator_index: u32::from_be_bytes(locator_bytes),
                        message,
                        operation: parse_operation_tag(op_byte)?,
                        public_keys: vec![pk0, pk1],
                        xonly_tweak,
                        exit_drain_params: None,
                        forfeit_leaf: Some((leaf_vtxo_bytes, funding_tx_bytes)),
                    },
                ));
            }
            let split = if transcript.len() >= MUSIG2_TRAILER_WITH_TWEAK_LEN
                && starts_with_len_prefixed(
                    &transcript[transcript.len() - MUSIG2_TRAILER_WITH_TWEAK_LEN..],
                    MUSIG2_REQUEST_TAG,
                ) {
                transcript.len() - MUSIG2_TRAILER_WITH_TWEAK_LEN
            } else if transcript.len() >= MUSIG2_TRAILER_NO_TWEAK_LEN
                && starts_with_len_prefixed(
                    &transcript[transcript.len() - MUSIG2_TRAILER_NO_TWEAK_LEN..],
                    MUSIG2_REQUEST_TAG,
                )
            {
                transcript.len() - MUSIG2_TRAILER_NO_TWEAK_LEN
            } else {
                return Err(invalid("Bark MuSig2 request transcript trailer is invalid"));
            };
            let (inner, tail) = transcript.split_at(split);
            let mut cursor = tail;
            let tag = read_len_prefixed(&mut cursor)?;
            if tag != MUSIG2_REQUEST_TAG {
                return Err(invalid("Bark MuSig2 request transcript tag is invalid"));
            }
            let session_bytes = read_len_prefixed_array::<32>(&mut cursor)?;
            let locator_bytes = read_len_prefixed_array::<4>(&mut cursor)?;
            let message = read_len_prefixed_array::<32>(&mut cursor)?;
            let op_byte = read_u8(&mut cursor)?;
            let pk0_bytes = read_len_prefixed_array::<33>(&mut cursor)?;
            let pk1_bytes = read_len_prefixed_array::<33>(&mut cursor)?;
            let pk0 = PublicKey::from_slice(&pk0_bytes)
                .map_err(|_| invalid("Bark MuSig2 transcript public key is invalid"))?;
            let pk1 = PublicKey::from_slice(&pk1_bytes)
                .map_err(|_| invalid("Bark MuSig2 transcript public key is invalid"))?;
            let xonly_tweak = match read_u8(&mut cursor)? {
                0 => None,
                1 => Some(read_len_prefixed_array::<32>(&mut cursor)?),
                _ => return Err(invalid("Bark MuSig2 transcript tweak flag is invalid")),
            };
            if !cursor.is_empty() {
                return Err(invalid("Bark MuSig2 request transcript has trailing bytes"));
            }
            let session_id = CustodySessionId::from_bytes(session_bytes)
                .map_err(|_| invalid("Bark custody session identifier is invalid"))?;
            Ok((
                inner,
                ParsedTrailer {
                    session_id,
                    locator_index: u32::from_be_bytes(locator_bytes),
                    message,
                    operation: parse_operation_tag(op_byte)?,
                    public_keys: vec![pk0, pk1],
                    xonly_tweak,
                    exit_drain_params: None,
                    forfeit_leaf: None,
                },
            ))
        }
        FederationBarkCustodyProtocol::ThresholdDh => Err(invalid(
            "Bark action plans do not authorize threshold-DH custody",
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_incoming_claim(
    plan: &FederationBarkActionPlan,
    plan_commitment: FederationBarkDigest,
    adapter: &FrostBark,
    server_pubkey: PublicKey,
    derived_key: PublicKey,
    typed: &FederationBarkFrostAuthorization,
    inner_auth: &[u8],
    trailer: &ParsedTrailer,
    session_ctx: CustodySessionContext,
) -> Result<(), FederationError> {
    if trailer.operation != VtxoSigningOperation::LightningReceive {
        return Err(invalid(
            "Bark incoming claim uses an unauthorized signing operation",
        ));
    }
    let payment_hash = plan
        .payment_hash
        .ok_or_else(|| invalid("accepted Bark claim payment hash is missing"))?;
    if plan.outputs.len() != 1 {
        return Err(invalid("accepted Bark claim output count is invalid"));
    }
    let prefix = plan_commitment.to_bytes();
    let rest = inner_auth
        .strip_prefix(&prefix)
        .ok_or_else(|| invalid("Bark claim transcript omits accepted plan commitment"))?;
    let mut cursor = Cursor::new(rest);
    let input_vtxo = Vtxo::<Full>::decode(&mut cursor)
        .map_err(|_| invalid("Bark claim transcript input VTXO is invalid"))?;
    validate_plan_input_vtxo(plan, typed, &input_vtxo, derived_key, server_pubkey)?;

    let htlc_hash = match input_vtxo.policy() {
        VtxoPolicy::ServerHtlcRecv(policy) => Some(policy.payment_hash.to_byte_array()),
        VtxoPolicy::ServerHtlcRecv_v0(policy) => Some(policy.payment_hash.to_byte_array()),
        _ => None,
    };
    if htlc_hash != Some(payment_hash.to_bytes()) {
        return Err(invalid(
            "Bark claim input VTXO does not match accepted HTLC payment hash",
        ));
    }

    let claim_key = adapter
        .derive(BarkKeyLocator::vtxo(plan.outputs[0].locator.index))
        .map_err(|_| invalid("Bark claim output key derivation failed"))?
        .public_key();
    let builder = ArkoorPackageBuilder::new_claim_all_with_checkpoints(
        [input_vtxo.clone()],
        VtxoPolicy::new_pubkey(claim_key),
    )
    .map_err(|_| invalid("Bark claim Arkoor reconstruction failed"))?;

    validate_reconstructed_arkoor_part(
        &prefix,
        &input_vtxo,
        &builder,
        plan.inputs.len(),
        None,
        typed,
        inner_auth,
        trailer,
        session_ctx,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn validate_failed_send_revocation(
    plan: &FederationBarkActionPlan,
    plan_commitment: FederationBarkDigest,
    adapter: &FrostBark,
    server_pubkey: PublicKey,
    derived_key: PublicKey,
    typed: &FederationBarkFrostAuthorization,
    inner_auth: &[u8],
    trailer: &ParsedTrailer,
    session_ctx: CustodySessionContext,
) -> Result<(), FederationError> {
    if trailer.operation != VtxoSigningOperation::LightningSend {
        return Err(invalid(
            "Bark failed-send revocation uses an unauthorized signing operation",
        ));
    }
    let payment_hash = plan
        .payment_hash
        .ok_or_else(|| invalid("accepted Bark revocation payment hash is missing"))?;
    if plan.outputs.len() != 1 {
        return Err(invalid("accepted Bark revocation output count is invalid"));
    }
    let mut prefix = plan_commitment.to_bytes().to_vec();
    prefix.extend_from_slice(LIGHTNING_REVOCATION_DOMAIN);
    prefix.extend_from_slice(&payment_hash.to_bytes());
    for input in &plan.inputs {
        prefix.extend_from_slice(&input.vtxo_id.to_bytes());
    }
    let rest = inner_auth
        .strip_prefix(prefix.as_slice())
        .ok_or_else(|| invalid("Bark revocation transcript differs from accepted prefix"))?;
    let mut cursor = Cursor::new(rest);
    let input_vtxo = Vtxo::<Full>::decode(&mut cursor)
        .map_err(|_| invalid("Bark revocation transcript input VTXO is invalid"))?;
    validate_plan_input_vtxo(plan, typed, &input_vtxo, derived_key, server_pubkey)?;

    let htlc_hash = match input_vtxo.policy() {
        VtxoPolicy::ServerHtlcSend(policy) => Some(policy.payment_hash.to_byte_array()),
        VtxoPolicy::ServerHtlcSend_v0(policy) => Some(policy.payment_hash.to_byte_array()),
        _ => None,
    };
    if htlc_hash != Some(payment_hash.to_bytes()) {
        return Err(invalid(
            "Bark revocation input VTXO does not match accepted HTLC payment hash",
        ));
    }

    let revocation_key = adapter
        .derive(BarkKeyLocator::vtxo(plan.outputs[0].locator.index))
        .map_err(|_| invalid("Bark revocation output key derivation failed"))?
        .public_key();
    let builder = ArkoorPackageBuilder::new_claim_all_with_checkpoints(
        [input_vtxo.clone()],
        VtxoPolicy::new_pubkey(revocation_key),
    )
    .map_err(|_| invalid("Bark revocation Arkoor reconstruction failed"))?;

    validate_reconstructed_arkoor_part(
        &prefix,
        &input_vtxo,
        &builder,
        plan.inputs.len(),
        None,
        typed,
        inner_auth,
        trailer,
        session_ctx,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn validate_lightning_send(
    plan: &FederationBarkActionPlan,
    plan_commitment: FederationBarkDigest,
    adapter: &FrostBark,
    server_pubkey: PublicKey,
    derived_key: PublicKey,
    typed: &FederationBarkFrostAuthorization,
    inner_auth: &[u8],
    trailer: &ParsedTrailer,
    session_ctx: CustodySessionContext,
) -> Result<(), FederationError> {
    if trailer.operation != VtxoSigningOperation::LightningSend {
        return Err(invalid(
            "Bark Lightning send uses an unauthorized signing operation",
        ));
    }
    let payment_hash = plan
        .payment_hash
        .ok_or_else(|| invalid("accepted Bark send payment hash is missing"))?;
    if plan.revocation_locator.is_none() {
        return Err(invalid("accepted Bark send revocation locator is missing"));
    }
    if plan.outputs.len() != 1 {
        return Err(invalid("accepted Bark send output count is invalid"));
    }
    let expected_htlc_expiry = u32::try_from(plan.expires_at)
        .map_err(|_| invalid("accepted Bark send HTLC expiry exceeds u32"))?;
    // Bark uses `plan.outputs[0].locator` as `htlc_key` for both the ServerHtlcSend
    // policy and any Pubkey change output (`bark::actions::lightning::pay`).
    let htlc_key = adapter
        .derive(BarkKeyLocator::vtxo(plan.outputs[0].locator.index))
        .map_err(|_| invalid("Bark send HTLC key derivation failed"))?
        .public_key();

    let mut prefix = plan_commitment.to_bytes().to_vec();
    prefix.extend_from_slice(LIGHTNING_SEND_DOMAIN);
    prefix.extend_from_slice(&payment_hash.to_bytes());
    prefix.extend_from_slice(&u64::from(plan.external_amount).to_be_bytes());
    prefix.extend_from_slice(&u64::from(plan.fee_amount).to_be_bytes());
    for input in &plan.inputs {
        prefix.extend_from_slice(&input.vtxo_id.to_bytes());
    }
    let rest = inner_auth
        .strip_prefix(prefix.as_slice())
        .ok_or_else(|| invalid("Bark Lightning send transcript differs from accepted prefix"))?;
    let mut cursor = Cursor::new(rest);
    let input_vtxo = Vtxo::<Full>::decode(&mut cursor)
        .map_err(|_| invalid("Bark Lightning send transcript input VTXO is invalid"))?;
    validate_plan_input_vtxo(plan, typed, &input_vtxo, derived_key, server_pubkey)?;

    // Deterministically compute the exact `(htlc_sat, change_sat)` split allocated to
    // this input across `plan.inputs` in canonical order, matching
    // `ArkoorPackageBuilder::allocate_outputs_to_inputs`.
    let total_htlc_sat = u64::from(plan.external_amount)
        .checked_add(u64::from(plan.fee_amount))
        .ok_or_else(|| invalid("Bark send HTLC amount overflow"))?;
    let target_vtxo_id = FederationBarkVtxoId::from_bytes(input_vtxo.id().to_bytes())
        .map_err(|_| invalid("Bark send input VTXO id is invalid"))?;
    let mut htlc_remaining = total_htlc_sat;
    let mut target_split: Option<(usize, u64, u64)> = None;
    for (part_index, input) in plan.inputs.iter().enumerate() {
        let input_sat = u64::from(input.amount);
        let part_htlc = input_sat.min(htlc_remaining);
        htlc_remaining -= part_htlc;
        let part_change = input_sat - part_htlc;
        if input.vtxo_id == target_vtxo_id {
            target_split = Some((part_index, part_htlc, part_change));
        }
    }
    if htlc_remaining != 0 {
        return Err(invalid(
            "Bark Lightning send inputs do not cover accepted HTLC total",
        ));
    }
    let Some((target_part_index, expected_htlc_sat, expected_change_sat)) = target_split else {
        return Err(invalid(
            "Bark Lightning send input VTXO not found in accepted plan",
        ));
    };

    let expected_dest_count =
        usize::from(expected_htlc_sat > 0) + usize::from(expected_change_sat > 0);
    let mut destinations = Vec::with_capacity(expected_dest_count);
    let mut actual_htlc_sat: u64 = 0;
    let mut actual_change_sat: u64 = 0;
    for slot in 0..expected_dest_count {
        let unsigned = Vtxo::<Full>::decode(&mut cursor)
            .map_err(|_| invalid("Bark Lightning send output VTXO is missing or invalid"))?;
        let amount_sat = unsigned.amount().to_sat();
        let expect_htlc_slot = expected_htlc_sat > 0 && slot == 0;
        if expect_htlc_slot {
            match unsigned.policy() {
                VtxoPolicy::ServerHtlcSend(policy)
                    if policy.user_pubkey == htlc_key
                        && policy.payment_hash.to_byte_array() == payment_hash.to_bytes()
                        && policy.htlc_expiry == expected_htlc_expiry =>
                {
                    actual_htlc_sat = amount_sat;
                }
                VtxoPolicy::ServerHtlcSend_v0(policy)
                    if policy.user_pubkey == htlc_key
                        && policy.payment_hash.to_byte_array() == payment_hash.to_bytes()
                        && policy.htlc_expiry == expected_htlc_expiry =>
                {
                    actual_htlc_sat = amount_sat;
                }
                _ => {
                    return Err(invalid(
                        "Bark Lightning send HTLC output differs from accepted key, hash, or expiry",
                    ));
                }
            }
        } else {
            match unsigned.policy() {
                VtxoPolicy::Pubkey(policy) if policy.user_pubkey == htlc_key => {
                    actual_change_sat = amount_sat;
                }
                _ => {
                    return Err(invalid(
                        "Bark Lightning send change output pays an unauthorized policy or key",
                    ));
                }
            }
        }
        destinations.push(ArkoorDestination {
            total_amount: unsigned.amount(),
            policy: unsigned.policy().clone(),
        });
    }
    if actual_htlc_sat != expected_htlc_sat || actual_change_sat != expected_change_sat {
        return Err(invalid(
            "Bark Lightning send outputs differ from deterministic per-input split",
        ));
    }

    let builder = ArkoorPackageBuilder::new_with_checkpoints([input_vtxo.clone()], destinations)
        .map_err(|_| invalid("Bark Lightning send Arkoor reconstruction failed"))?;

    // `bark::FederationWallet::apply_lightning_send` persists `send.custody_session`
    // at `plan.attempt` and `execute_lightning_send_htlcs` requires `send_matches_plan`
    // against that persisted session. The FROST signing session, nonces, signer set,
    // and authorization reference still strictly bind the active `attempt`.
    let plan_session_ctx = CustodySessionContext::new(plan.action_id.to_bytes(), plan.attempt)
        .map_err(|_| invalid("Bark custody session context is invalid"))?;
    validate_reconstructed_arkoor_part(
        &prefix,
        &input_vtxo,
        &builder,
        plan.inputs.len(),
        Some(target_part_index),
        typed,
        inner_auth,
        trailer,
        session_ctx,
        Some(plan_session_ctx),
    )
}

#[allow(clippy::too_many_arguments)]
fn validate_reconstructed_arkoor_part(
    prefix: &[u8],
    input_vtxo: &Vtxo<Full>,
    builder: &ArkoorPackageBuilder<bark::ark::arkoor::state::Initial>,
    part_count: usize,
    expected_part_index: Option<usize>,
    typed: &FederationBarkFrostAuthorization,
    inner_auth: &[u8],
    trailer: &ParsedTrailer,
    session_ctx: CustodySessionContext,
    fallback_session_ctx: Option<CustodySessionContext>,
) -> Result<(), FederationError> {
    let part = builder
        .builders
        .first()
        .ok_or_else(|| invalid("reconstructed Arkoor builder has no part"))?;
    let intents = builder
        .signing_intents()
        .into_iter()
        .next()
        .ok_or_else(|| invalid("reconstructed Arkoor builder has no signing intents"))?;

    let mut expected_inner = prefix.to_vec();
    expected_inner.extend_from_slice(&input_vtxo.serialize());
    for unsigned in part.build_unsigned_vtxos() {
        expected_inner.extend_from_slice(&unsigned.serialize());
    }
    for intent in &intents {
        expected_inner.extend_from_slice(&intent.sighash);
        expected_inner.extend_from_slice(&intent.xonly_tweak);
    }
    if inner_auth != expected_inner.as_slice() {
        return Err(invalid(
            "Bark Arkoor transcript differs from deterministic reconstruction",
        ));
    }

    let part_matches = |kind: u8, item_index: u32| -> bool {
        let matches_ctx = |ctx: CustodySessionContext| match expected_part_index {
            Some(part_index) => u32::try_from(part_index).is_ok_and(|idx| {
                ctx.derive_session_id(kind, idx, item_index, inner_auth) == trailer.session_id
            }),
            None => (0..part_count).any(|part_index| {
                u32::try_from(part_index).is_ok_and(|idx| {
                    ctx.derive_session_id(kind, idx, item_index, inner_auth) == trailer.session_id
                })
            }),
        };
        matches_ctx(session_ctx) || fallback_session_ctx.is_some_and(matches_ctx)
    };

    match typed.reference.protocol {
        FederationBarkCustodyProtocol::Frost => {
            let outputs = part.all_outputs().collect::<Vec<_>>();
            let expected_message = ArkoorCosignAttestation::sighash(input_vtxo.id(), &outputs);
            if typed.message != expected_message {
                return Err(invalid(
                    "Bark Arkoor attestation message differs from reconstructed sighash",
                ));
            }
            if !part_matches(1, 0) {
                return Err(invalid(
                    "Bark Arkoor attestation session identifier differs from accepted attempt",
                ));
            }
        }
        FederationBarkCustodyProtocol::Musig2 => {
            let matching_intent_index = intents.iter().position(|intent| {
                intent.sighash == typed.message && Some(intent.xonly_tweak) == trailer.xonly_tweak
            });
            let Some(item_index) = matching_intent_index else {
                return Err(invalid(
                    "Bark Arkoor MuSig2 message or tweak differs from reconstructed intent",
                ));
            };
            let item_index = u32::try_from(item_index)
                .map_err(|_| invalid("Bark Arkoor intent index overflow"))?;
            if !part_matches(2, item_index) {
                return Err(invalid(
                    "Bark Arkoor MuSig2 session identifier differs from accepted attempt",
                ));
            }
        }
        FederationBarkCustodyProtocol::ThresholdDh => {
            return Err(invalid(
                "Bark Arkoor does not authorize threshold-DH custody",
            ));
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_refresh(
    plan: &FederationBarkActionPlan,
    plan_commitment: FederationBarkDigest,
    adapter: &FrostBark,
    server_pubkey: PublicKey,
    derived_key: PublicKey,
    typed: &FederationBarkFrostAuthorization,
    inner_auth: &[u8],
    trailer: &ParsedTrailer,
    session_ctx: CustodySessionContext,
) -> Result<(), FederationError> {
    if plan.outputs.len() != 1 {
        return Err(invalid("accepted Bark refresh output count is invalid"));
    }
    let output_spec = &plan.outputs[0];
    let output_key = adapter
        .derive(BarkKeyLocator::vtxo(output_spec.locator.index))
        .map_err(|_| invalid("Bark refresh output key derivation failed"))?
        .public_key();
    let expected_output_policy = VtxoPolicy::new_pubkey(output_key);
    let expected_output_amount = u64::from(output_spec.amount);

    let rest = inner_auth
        .strip_prefix(&plan_commitment.to_bytes())
        .ok_or_else(|| invalid("Bark refresh transcript omits accepted plan commitment"))?;

    if let Some(body) = rest.strip_prefix(ROUND_ATTEMPT_DOMAIN) {
        if typed.reference.protocol != FederationBarkCustodyProtocol::Frost
            || trailer.operation != VtxoSigningOperation::Round
        {
            return Err(invalid("Bark round attempt uses an unauthorized protocol"));
        }
        let mut slice = body;
        let challenge_bytes = read_fixed::<32>(&mut slice)?;
        let challenge = Challenge::new(challenge_bytes);
        let mut cursor = Cursor::new(slice);
        let mut parsed_inputs = Vec::with_capacity(plan.inputs.len());
        for expected_input in &plan.inputs {
            let vtxo = Vtxo::<Full>::decode(&mut cursor)
                .map_err(|_| invalid("Bark round attempt input VTXO is invalid"))?;
            let input_key = adapter
                .derive(BarkKeyLocator::vtxo(expected_input.locator.index))
                .map_err(|_| invalid("Bark refresh input key derivation failed"))?
                .public_key();
            if FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes())
                .map_err(|_| invalid("Bark refresh input VTXO id invalid"))?
                != expected_input.vtxo_id
                || vtxo.amount().to_sat() != u64::from(expected_input.amount)
                || vtxo.user_pubkey() != input_key
                || vtxo.server_pubkey() != server_pubkey
            {
                return Err(invalid(
                    "Bark round attempt input VTXO differs from accepted plan",
                ));
            }
            parsed_inputs.push(vtxo);
        }
        let pos = usize::try_from(cursor.position())
            .map_err(|_| invalid("Bark round attempt cursor overflow"))?;
        let mut req_slice = &slice[pos..];
        let amount = u64::from_be_bytes(read_fixed::<8>(&mut req_slice)?);
        let policy_bytes = expected_output_policy.serialize();
        let rest_after_policy =
            req_slice
                .strip_prefix(policy_bytes.as_slice())
                .ok_or_else(|| {
                    invalid("Bark round attempt output policy differs from accepted plan")
                })?;
        req_slice = rest_after_policy;
        let cosign_pk_bytes = read_fixed::<33>(&mut req_slice)?;
        let cosign_pubkey = PublicKey::from_slice(&cosign_pk_bytes)
            .map_err(|_| invalid("Bark round attempt cosign pubkey is invalid"))?;
        if amount != expected_output_amount || req_slice.is_empty() || req_slice.len() % 66 != 0 {
            return Err(invalid(
                "Bark round attempt output request differs from accepted plan",
            ));
        }
        let mut nonces = Vec::with_capacity(req_slice.len() / 66);
        while !req_slice.is_empty() {
            let nonce_bytes = read_fixed::<66>(&mut req_slice)?;
            let nonce = musig::PublicNonce::from_byte_array(&nonce_bytes)
                .map_err(|_| invalid("Bark round attempt public nonce is invalid"))?;
            nonces.push(nonce);
        }
        let signed_reqs = [SignedVtxoRequest {
            vtxo: VtxoRequest {
                amount: bitcoin::Amount::from_sat(amount),
                policy: expected_output_policy,
            },
            cosign_pubkey,
            nonces,
        }];
        let matched = plan.inputs.iter().zip(&parsed_inputs).enumerate().any(
            |(input_index, (expected_input, vtxo))| {
                expected_input.locator == typed.reference.locator
                    && RoundAttemptAttestation::sighash(challenge, vtxo.id(), &signed_reqs)
                        == typed.message
                    && u32::try_from(input_index).is_ok_and(|idx| {
                        session_ctx.derive_session_id(20, idx, 0, inner_auth) == trailer.session_id
                    })
            },
        );
        if !matched {
            return Err(invalid(
                "Bark round attempt message or session differs from reconstructed attestation",
            ));
        }
        return Ok(());
    }

    if let Some(body) = rest.strip_prefix(DELEGATED_ROUND_DOMAIN) {
        if typed.reference.protocol != FederationBarkCustodyProtocol::Frost
            || trailer.operation != VtxoSigningOperation::Round
        {
            return Err(invalid(
                "Bark delegated round uses an unauthorized protocol",
            ));
        }
        let mut cursor = Cursor::new(body);
        let mut parsed_inputs = Vec::with_capacity(plan.inputs.len());
        for expected_input in &plan.inputs {
            let vtxo = Vtxo::<Full>::decode(&mut cursor)
                .map_err(|_| invalid("Bark delegated round input VTXO is invalid"))?;
            let input_key = adapter
                .derive(BarkKeyLocator::vtxo(expected_input.locator.index))
                .map_err(|_| invalid("Bark delegated round input key derivation failed"))?
                .public_key();
            if FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes())
                .map_err(|_| invalid("Bark delegated round input VTXO id invalid"))?
                != expected_input.vtxo_id
                || vtxo.amount().to_sat() != u64::from(expected_input.amount)
                || vtxo.user_pubkey() != input_key
                || vtxo.server_pubkey() != server_pubkey
            {
                return Err(invalid(
                    "Bark delegated round input VTXO differs from accepted plan",
                ));
            }
            parsed_inputs.push(vtxo);
        }
        let pos = usize::try_from(cursor.position())
            .map_err(|_| invalid("Bark delegated round cursor overflow"))?;
        let mut req_slice = &body[pos..];
        let amount = u64::from_be_bytes(read_fixed::<8>(&mut req_slice)?);
        let policy_bytes = expected_output_policy.serialize();
        if amount != expected_output_amount || req_slice != policy_bytes.as_slice() {
            return Err(invalid(
                "Bark delegated round output differs from accepted plan",
            ));
        }
        let outputs = [VtxoRequest {
            amount: bitcoin::Amount::from_sat(amount),
            policy: expected_output_policy,
        }];
        let matched = plan.inputs.iter().zip(&parsed_inputs).enumerate().any(
            |(input_index, (expected_input, vtxo))| {
                expected_input.locator == typed.reference.locator
                    && DelegatedRoundParticipationAttestation::sighash(vtxo.id(), &outputs)
                        == typed.message
                    && u32::try_from(input_index).is_ok_and(|idx| {
                        session_ctx.derive_session_id(23, idx, 0, inner_auth) == trailer.session_id
                    })
            },
        );
        if !matched {
            return Err(invalid(
                "Bark delegated round message or session differs from reconstructed attestation",
            ));
        }
        return Ok(());
    }

    if let Some(body) = rest.strip_prefix(ROUND_LEAF_DOMAIN) {
        if typed.reference.protocol != FederationBarkCustodyProtocol::Musig2
            || trailer.operation != VtxoSigningOperation::Round
            || trailer.xonly_tweak.is_some()
            || typed.reference.locator != output_spec.locator
        {
            return Err(invalid(
                "Bark round leaf cosign uses an unauthorized protocol or locator",
            ));
        }
        let mut cursor = Cursor::new(body);
        let vtxo = Vtxo::<Full>::decode(&mut cursor)
            .map_err(|_| invalid("Bark round leaf VTXO is invalid"))?;
        let funding_tx = Transaction::consensus_decode(&mut cursor)
            .map_err(|_| invalid("Bark round leaf funding transaction is invalid"))?;
        if usize::try_from(cursor.position()).ok() != Some(body.len()) {
            return Err(invalid("Bark round leaf transcript has trailing bytes"));
        }
        if vtxo.user_pubkey() != derived_key {
            return Err(invalid(
                "Bark round leaf VTXO differs from accepted refresh output",
            ));
        }
        validate_refresh_output_leaf(
            plan,
            output_key,
            server_pubkey,
            expected_output_amount,
            &expected_output_policy,
            None,
            &vtxo,
            &funding_tx,
        )?;
        let expected_message =
            ExternalLeafVtxoCosignContext::signing_message_for(&vtxo, &funding_tx);
        if typed.message != expected_message {
            return Err(invalid(
                "Bark round leaf message differs from reconstructed sighash",
            ));
        }
        if session_ctx.derive_session_id(21, 0, 0, inner_auth) != trailer.session_id {
            return Err(invalid(
                "Bark round leaf session identifier differs from accepted attempt",
            ));
        }
        return Ok(());
    }

    if let Some(body) = rest.strip_prefix(ROUND_FORFEIT_DOMAIN) {
        if typed.reference.protocol != FederationBarkCustodyProtocol::Musig2
            || trailer.operation != VtxoSigningOperation::Forfeit
        {
            return Err(invalid(
                "Bark round forfeit uses an unauthorized protocol or operation",
            ));
        }
        let mut cursor = Cursor::new(body);
        let input_vtxo = Vtxo::<Full>::decode(&mut cursor)
            .map_err(|_| invalid("Bark round forfeit input VTXO is invalid"))?;
        let pos = usize::try_from(cursor.position())
            .map_err(|_| invalid("Bark round forfeit cursor overflow"))?;
        let unlock_bytes: [u8; 32] = body[pos..]
            .try_into()
            .map_err(|_| invalid("Bark round forfeit unlock hash length is invalid"))?;
        let unlock_hash = UnlockHash::from_byte_array(unlock_bytes);
        validate_plan_input_vtxo(plan, typed, &input_vtxo, derived_key, server_pubkey)?;

        // Bind `unlock_hash` to a verified replacement round output leaf VTXO
        // and funding transaction paying the accepted refresh output.
        let Some((leaf_vtxo_bytes, funding_tx_bytes)) = trailer.forfeit_leaf.as_ref() else {
            return Err(invalid(
                "Bark round forfeit transcript omits verified round output leaf evidence",
            ));
        };
        let output_vtxo = Vtxo::<Full>::deserialize(leaf_vtxo_bytes)
            .map_err(|_| invalid("Bark round forfeit output leaf VTXO is invalid"))?;
        if output_vtxo.serialize() != *leaf_vtxo_bytes {
            return Err(invalid(
                "Bark round forfeit output leaf VTXO encoding is not canonical",
            ));
        }
        let mut funding_cursor = Cursor::new(funding_tx_bytes.as_slice());
        let funding_tx = Transaction::consensus_decode(&mut funding_cursor)
            .map_err(|_| invalid("Bark round forfeit funding transaction is invalid"))?;
        if usize::try_from(funding_cursor.position()).ok() != Some(funding_tx_bytes.len()) {
            return Err(invalid(
                "Bark round forfeit funding transaction has trailing bytes",
            ));
        }
        validate_refresh_output_leaf(
            plan,
            output_key,
            server_pubkey,
            expected_output_amount,
            &expected_output_policy,
            Some(unlock_hash),
            &output_vtxo,
            &funding_tx,
        )?;

        // `hark_forfeit_sighash` is independent of the server nonce; construct a valid
        // dummy `PublicNonce` from the server pubkey to invoke `signing_intent`.
        let pk_bytes = server_pubkey.serialize();
        let mut dummy_nonce_bytes = [0u8; 66];
        dummy_nonce_bytes[..33].copy_from_slice(&pk_bytes);
        dummy_nonce_bytes[33..].copy_from_slice(&pk_bytes);
        let dummy_nonce = musig::PublicNonce::from_byte_array(&dummy_nonce_bytes)
            .map_err(|_| invalid("Bark forfeit nonce placeholder failed"))?;
        let intent = HashLockedForfeitBundle::signing_intent(&input_vtxo, unlock_hash, dummy_nonce);
        if typed.message != intent.sighash || trailer.xonly_tweak != Some(intent.xonly_tweak) {
            return Err(invalid(
                "Bark round forfeit message or tweak differs from reconstructed sighash",
            ));
        }
        let session_matches = plan.inputs.iter().enumerate().any(|(input_index, input)| {
            input.locator == typed.reference.locator
                && u32::try_from(input_index).is_ok_and(|idx| {
                    session_ctx.derive_session_id(22, idx, 0, inner_auth) == trailer.session_id
                })
        });
        if !session_matches {
            return Err(invalid(
                "Bark round forfeit session identifier differs from accepted attempt",
            ));
        }
        return Ok(());
    }

    Err(invalid("Bark refresh transcript domain is unrecognized"))
}

#[allow(clippy::too_many_arguments)]
fn validate_refresh_output_leaf(
    plan: &FederationBarkActionPlan,
    output_key: PublicKey,
    server_pubkey: PublicKey,
    expected_output_amount: u64,
    expected_output_policy: &VtxoPolicy,
    expected_unlock_hash: Option<UnlockHash>,
    vtxo: &Vtxo<Full>,
    funding_tx: &Transaction,
) -> Result<(), FederationError> {
    if vtxo.user_pubkey() != output_key
        || vtxo.server_pubkey() != server_pubkey
        || vtxo.amount().to_sat() != expected_output_amount
        || vtxo.policy() != expected_output_policy
    {
        return Err(invalid(
            "Bark round output leaf VTXO differs from accepted refresh output",
        ));
    }
    if let Ok(refresh_request) = plan.refresh_request() {
        if vtxo.expiry_height() < refresh_request.minimum_expiry {
            return Err(invalid(
                "Bark round output leaf expiry precedes accepted refresh minimum",
            ));
        }
    }
    let leaf_unlock_hash = vtxo
        .unlock_hash()
        .ok_or_else(|| invalid("Bark round output leaf lacks hash-locked transition"))?;
    if let Some(expected) = expected_unlock_hash {
        if leaf_unlock_hash != expected {
            return Err(invalid(
                "Bark round forfeit unlock hash differs from verified output leaf",
            ));
        }
    }
    match vtxo.validate(funding_tx) {
        Err(VtxoValidationError::GenesisTransition {
            genesis_idx,
            genesis_len,
            transition_kind,
            ..
        }) if genesis_idx + 1 == genesis_len
            && (transition_kind == TransitionKind::HashLockedCosigned.as_str()
                || transition_kind == TransitionKind::HashLockedCosigned_v0.as_str()) => {}
        _ => {
            return Err(invalid(
                "Bark round output leaf failed VTXO tree hash-lock validation",
            ));
        }
    }
    Ok(())
}

/// Extract canonical `(output_vtxo_bytes, funding_tx_bytes)` from a
/// `ROUND_LEAF_DOMAIN` Bark authorization payload so the coordinator can bind
/// it into subsequent `ROUND_FORFEIT_DOMAIN` signing requests.
pub(crate) fn extract_round_leaf_evidence(
    plan_commitment: FederationBarkDigest,
    inner_auth: &[u8],
) -> Option<(Vec<u8>, Vec<u8>)> {
    let rest = inner_auth.strip_prefix(&plan_commitment.to_bytes())?;
    let body = rest.strip_prefix(ROUND_LEAF_DOMAIN)?;
    let mut cursor = Cursor::new(body);
    let vtxo = Vtxo::<Full>::decode(&mut cursor).ok()?;
    let vtxo_end = usize::try_from(cursor.position()).ok()?;
    let funding_tx = Transaction::consensus_decode(&mut cursor).ok()?;
    let tx_end = usize::try_from(cursor.position()).ok()?;
    if tx_end != body.len() {
        return None;
    }
    let vtxo_bytes = body[..vtxo_end].to_vec();
    if vtxo.serialize() != vtxo_bytes {
        return None;
    }
    let funding_tx_bytes = bitcoin::consensus::serialize(&funding_tx);
    if funding_tx_bytes != body[vtxo_end..tx_end] {
        return None;
    }
    Some((vtxo_bytes, funding_tx_bytes))
}

fn split_forfeit_musig2_trailer(transcript: &[u8]) -> Option<(&[u8], &[u8])> {
    if transcript.len() < 4 {
        return None;
    }
    let body_end = transcript.len() - 4;
    let trailer_len = u32::from_be_bytes([
        transcript[body_end],
        transcript[body_end + 1],
        transcript[body_end + 2],
        transcript[body_end + 3],
    ]) as usize;
    if trailer_len == 0 || trailer_len > body_end {
        return None;
    }
    let split = body_end - trailer_len;
    let tail = &transcript[split..body_end];
    if starts_with_len_prefixed(tail, MUSIG2_FORFEIT_REQUEST_TAG) {
        Some((&transcript[..split], tail))
    } else {
        None
    }
}

struct ResolvedExitInput {
    input: FederationBarkVtxoInput,
    vtxo: Vtxo<Full>,
    clause: VtxoClause,
}

struct EmergencyExitDrainModel {
    request: FederationBarkExitRequest,
    entries: Vec<ResolvedExitInput>,
    total_input_sat: u64,
    destination_script: ScriptBuf,
}

impl EmergencyExitDrainModel {
    fn from_plan(
        plan: &FederationBarkActionPlan,
        adapter: &FrostBark,
        server_pubkey: PublicKey,
    ) -> Result<Self, FederationError> {
        let request = plan
            .emergency_exit_request()
            .map_err(|_| invalid("Bark emergency exit request artifact is invalid"))?;
        let mut vtxos_by_id = Vec::with_capacity(plan.inputs.len());
        for artifact in &plan.artifacts {
            if artifact.kind != FederationBarkArtifactKind::Vtxo {
                continue;
            }
            let vtxo = Vtxo::<Full>::deserialize(&artifact.bytes)
                .map_err(|_| invalid("Bark emergency exit input VTXO artifact is invalid"))?;
            if vtxo.serialize() != artifact.bytes {
                return Err(invalid(
                    "Bark emergency exit input VTXO artifact is not canonical",
                ));
            }
            let vtxo_id = FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes())
                .map_err(|_| invalid("Bark emergency exit input VTXO id is invalid"))?;
            vtxos_by_id.push((vtxo_id, vtxo));
        }
        if vtxos_by_id.len() != plan.inputs.len() {
            return Err(invalid(
                "Bark emergency exit input VTXO artifacts differ from accepted plan",
            ));
        }

        let mut entries = Vec::with_capacity(plan.inputs.len());
        let mut total_input_sat = 0_u64;
        for input in &plan.inputs {
            let Some(pos) = vtxos_by_id.iter().position(|(id, _)| *id == input.vtxo_id) else {
                return Err(invalid(
                    "Bark emergency exit plan input VTXO artifact is missing",
                ));
            };
            let (_, vtxo) = vtxos_by_id.swap_remove(pos);
            let input_key = adapter
                .derive(BarkKeyLocator::vtxo(input.locator.index))
                .map_err(|_| invalid("Bark emergency exit input key derivation failed"))?
                .public_key();
            if vtxo.amount().to_sat() != u64::from(input.amount)
                || vtxo.user_pubkey() != input_key
                || vtxo.server_pubkey() != server_pubkey
            {
                return Err(invalid(
                    "Bark emergency exit input VTXO differs from accepted plan",
                ));
            }
            let clause = vtxo
                .policy()
                .clauses(
                    vtxo.exit_delta(),
                    vtxo.expiry_height(),
                    vtxo.server_pubkey(),
                )
                .into_iter()
                .find(|clause| {
                    clause.pubkey() == input_key
                        && !matches!(clause, VtxoClause::HashSign(_) | VtxoClause::HashSign_v0(_))
                })
                .ok_or_else(|| {
                    invalid("Bark emergency exit input VTXO has no signable user exit clause")
                })?;
            total_input_sat = total_input_sat
                .checked_add(vtxo.amount().to_sat())
                .ok_or_else(|| invalid("Bark emergency exit input total overflow"))?;
            entries.push(ResolvedExitInput {
                input: *input,
                vtxo,
                clause,
            });
        }

        // Match `bark::federation::FederationBarkWallet::build_exit_drain`: inputs are
        // sorted strictly by `VtxoId` before passing to `Exit::drain_exits`.
        entries.sort_by_key(|entry| entry.vtxo.id());

        Ok(Self {
            destination_script: ScriptBuf::from_bytes(request.destination_script.clone()),
            request,
            entries,
            total_input_sat,
        })
    }

    fn expected_pass2_output_sat(
        &self,
        lock_time: absolute::LockTime,
    ) -> Result<u64, FederationError> {
        let mut pass1_inputs = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            pass1_inputs.push(TxIn {
                previous_output: entry.vtxo.point(),
                script_sig: ScriptBuf::new(),
                sequence: entry.clause.sequence().unwrap_or(Sequence::ZERO),
                witness: dummy_exit_witness(&entry.clause, &entry.vtxo)?,
            });
        }
        let pass1_signed = Transaction {
            version: transaction::Version::TWO,
            lock_time,
            input: pass1_inputs,
            output: vec![TxOut {
                script_pubkey: self.destination_script.clone(),
                value: BitcoinAmount::from_sat(self.total_input_sat),
            }],
        };
        let fee_rate = FeeRate::from_sat_per_kwu(self.request.fee_rate_sat_per_kwu);
        let fee_sat = (fee_rate * pass1_signed.weight()).to_sat();
        if fee_sat > u64::from(self.request.fee_bound) {
            return Err(invalid(
                "Bark emergency exit drain fee exceeds accepted fee bound",
            ));
        }
        let recovered = self
            .total_input_sat
            .checked_sub(fee_sat)
            .ok_or_else(|| invalid("Bark emergency exit drain fee exceeds inputs"))?;
        if recovered < u64::from(self.request.minimum_recovered)
            || recovered < EMERGENCY_EXIT_P2TR_DUST_SAT
        {
            return Err(invalid(
                "Bark emergency exit drain recovered value is below accepted minimum",
            ));
        }
        Ok(recovered)
    }

    fn compute_input_sighash(
        &self,
        target_index: usize,
        lock_time: absolute::LockTime,
        output_value_sat: u64,
    ) -> Result<[u8; 32], FederationError> {
        let tx_ins = self
            .entries
            .iter()
            .map(|entry| TxIn {
                previous_output: entry.vtxo.point(),
                script_sig: ScriptBuf::new(),
                sequence: entry.clause.sequence().unwrap_or(Sequence::ZERO),
                witness: Witness::new(),
            })
            .collect::<Vec<_>>();
        let prevouts = self
            .entries
            .iter()
            .map(|entry| entry.vtxo.txout())
            .collect::<Vec<_>>();
        let unsigned_tx = Transaction {
            version: transaction::Version::TWO,
            lock_time,
            input: tx_ins,
            output: vec![TxOut {
                script_pubkey: self.destination_script.clone(),
                value: BitcoinAmount::from_sat(output_value_sat),
            }],
        };
        let target = self
            .entries
            .get(target_index)
            .ok_or_else(|| invalid("Bark emergency exit input index is out of range"))?;
        let leaf_hash =
            TapLeafHash::from_script(&target.clause.tapscript(), LeafVersion::TapScript);
        let sighash = SighashCache::new(&unsigned_tx)
            .taproot_script_spend_signature_hash(
                target_index,
                &Prevouts::All(&prevouts),
                leaf_hash,
                TapSighashType::Default,
            )
            .map_err(|_| invalid("Bark emergency exit sighash computation failed"))?;
        Ok(sighash.to_byte_array())
    }
}

fn dummy_exit_witness(clause: &VtxoClause, vtxo: &Vtxo<Full>) -> Result<Witness, FederationError> {
    let cb = clause.control_block(vtxo);
    let dummy_sig = schnorr::Signature::from_slice(&[1u8; 64])
        .map_err(|_| invalid("Bark emergency exit placeholder signature failed"))?;
    match clause {
        VtxoClause::DelayedSign(c) => Ok(c.witness(&dummy_sig, &cb)),
        VtxoClause::DelayedTimelockSign(c) => Ok(c.witness(&dummy_sig, &cb)),
        VtxoClause::TimelockSign(c) => Ok(c.witness(&dummy_sig, &cb)),
        VtxoClause::HashDelaySign(c) => Ok(c.witness(&(dummy_sig, [0u8; 32]), &cb)),
        VtxoClause::HashDelaySign_v0(c) => Ok(c.witness(&(dummy_sig, [0u8; 32]), &cb)),
        VtxoClause::HashSign(_) | VtxoClause::HashSign_v0(_) => {
            Err(invalid("Bark emergency exit clause is not user-signable"))
        }
    }
}

/// Resolve the exact `(lock_time_height, output_value_sat)` of a Bark
/// `UnilateralExit` signing request so the coordinator can bind it into the
/// CDK Schnorr trailer for independent signer verification.
pub(crate) fn resolve_emergency_exit_drain_params(
    plan: &FederationBarkActionPlan,
    plan_commitment: FederationBarkDigest,
    adapter: &FrostBark,
    server_pubkey: PublicKey,
    tip_hint: Option<u32>,
    inner_auth: &[u8],
    message: [u8; 32],
) -> Result<EmergencyExitDrainParams, FederationError> {
    let model = EmergencyExitDrainModel::from_plan(plan, adapter, server_pubkey)?;
    let mut prefix = plan_commitment.to_bytes().to_vec();
    prefix.extend_from_slice(UNILATERAL_EXIT_DOMAIN);
    let mut slice = inner_auth
        .strip_prefix(prefix.as_slice())
        .ok_or_else(|| invalid("Bark emergency exit transcript differs from accepted prefix"))?;
    let vtxo_id_bytes = read_fixed::<36>(&mut slice)?;
    let vtxo_id = FederationBarkVtxoId::from_bytes(vtxo_id_bytes)
        .map_err(|_| invalid("Bark emergency exit VTXO id is invalid"))?;
    let target_index = model
        .entries
        .iter()
        .position(|entry| entry.input.vtxo_id == vtxo_id)
        .ok_or_else(|| invalid("Bark emergency exit VTXO id differs from accepted plan"))?;

    let base_tip = tip_hint
        .unwrap_or(model.request.trigger_height)
        .max(model.request.trigger_height);
    let mut candidate_heights = Vec::with_capacity(38);
    for delta in 0..=32_u32 {
        if let Some(height) = base_tip.checked_add(delta) {
            candidate_heights.push(height);
        }
    }
    for delta in 1..=4_u32 {
        if let Some(height) = base_tip.checked_sub(delta) {
            if height >= model.request.trigger_height {
                candidate_heights.push(height);
            }
        }
    }

    for height in candidate_heights {
        let Ok(lock_time) = absolute::LockTime::from_height(height) else {
            continue;
        };
        if model.compute_input_sighash(target_index, lock_time, model.total_input_sat)? == message {
            return Ok(EmergencyExitDrainParams {
                lock_time_height: height,
                output_value_sat: model.total_input_sat,
            });
        }
        if let Ok(pass2_value) = model.expected_pass2_output_sat(lock_time) {
            if model.compute_input_sighash(target_index, lock_time, pass2_value)? == message {
                return Ok(EmergencyExitDrainParams {
                    lock_time_height: height,
                    output_value_sat: pass2_value,
                });
            }
        }
    }

    Err(invalid(
        "Bark emergency exit sighash does not match any valid drain transaction for accepted plan",
    ))
}

#[allow(clippy::too_many_arguments)]
fn validate_emergency_exit(
    plan: &FederationBarkActionPlan,
    plan_commitment: FederationBarkDigest,
    adapter: &FrostBark,
    server_pubkey: PublicKey,
    derived_key: PublicKey,
    typed: &FederationBarkFrostAuthorization,
    inner_auth: &[u8],
    trailer: &ParsedTrailer,
    session_ctx: CustodySessionContext,
) -> Result<(), FederationError> {
    if typed.reference.protocol != FederationBarkCustodyProtocol::Frost
        || trailer.operation != VtxoSigningOperation::UnilateralExit
    {
        return Err(invalid(
            "Bark emergency exit only authorizes unilateral-exit FROST signing",
        ));
    }
    let drain_params = trailer.exit_drain_params.ok_or_else(|| {
        invalid("Bark emergency exit transcript omits drain transaction parameters")
    })?;
    let model = EmergencyExitDrainModel::from_plan(plan, adapter, server_pubkey)?;
    if drain_params.lock_time_height < model.request.trigger_height {
        return Err(invalid(
            "Bark emergency exit drain lock time precedes accepted trigger height",
        ));
    }
    let lock_time = absolute::LockTime::from_height(drain_params.lock_time_height)
        .map_err(|_| invalid("Bark emergency exit drain lock time is invalid"))?;

    let output_value_allowed = if drain_params.output_value_sat == model.total_input_sat {
        true
    } else {
        let expected_pass2 = model.expected_pass2_output_sat(lock_time)?;
        drain_params.output_value_sat == expected_pass2
    };
    if !output_value_allowed {
        return Err(invalid(
            "Bark emergency exit drain output value violates accepted plan",
        ));
    }

    let mut prefix = plan_commitment.to_bytes().to_vec();
    prefix.extend_from_slice(UNILATERAL_EXIT_DOMAIN);
    let mut slice = inner_auth
        .strip_prefix(prefix.as_slice())
        .ok_or_else(|| invalid("Bark emergency exit transcript differs from accepted prefix"))?;
    let vtxo_id_bytes = read_fixed::<36>(&mut slice)?;
    let amount_sat = u64::from_be_bytes(read_fixed::<8>(&mut slice)?);
    let pubkey_bytes = read_fixed::<33>(&mut slice)?;
    let pubkey = PublicKey::from_slice(&pubkey_bytes)
        .map_err(|_| invalid("Bark emergency exit pubkey is invalid"))?;
    if slice.len() < 32 {
        return Err(invalid("Bark emergency exit transcript is truncated"));
    }
    let sighash_offset = slice.len() - 32;
    let script_and_cb = &slice[..sighash_offset];
    let sighash: [u8; 32] = slice[sighash_offset..]
        .try_into()
        .map_err(|_| invalid("Bark emergency exit sighash is invalid"))?;

    let vtxo_id = FederationBarkVtxoId::from_bytes(vtxo_id_bytes)
        .map_err(|_| invalid("Bark emergency exit VTXO id is invalid"))?;
    let Some((target_index, target_entry)) = model
        .entries
        .iter()
        .enumerate()
        .find(|(_, entry)| entry.input.vtxo_id == vtxo_id)
    else {
        return Err(invalid(
            "Bark emergency exit VTXO id differs from accepted plan",
        ));
    };

    let mut expected_script_and_cb = target_entry.clause.tapscript().into_bytes();
    expected_script_and_cb.extend_from_slice(
        &target_entry
            .clause
            .control_block(&target_entry.vtxo)
            .serialize(),
    );
    let expected_sighash =
        model.compute_input_sighash(target_index, lock_time, drain_params.output_value_sat)?;

    if target_entry.input.locator != typed.reference.locator
        || u64::from(target_entry.input.amount) != amount_sat
        || pubkey != derived_key
        || target_entry.clause.pubkey() != derived_key
        || script_and_cb != expected_script_and_cb.as_slice()
        || sighash != expected_sighash
        || typed.message != expected_sighash
    {
        return Err(invalid(
            "Bark emergency exit transcript differs from reconstructed drain sighash",
        ));
    }
    if session_ctx.derive_session_id(30, 0, 0, inner_auth) != trailer.session_id {
        return Err(invalid(
            "Bark emergency exit session identifier differs from accepted attempt",
        ));
    }
    Ok(())
}

fn validate_plan_input_vtxo(
    plan: &FederationBarkActionPlan,
    typed: &FederationBarkFrostAuthorization,
    input_vtxo: &Vtxo<Full>,
    derived_key: PublicKey,
    server_pubkey: PublicKey,
) -> Result<(), FederationError> {
    let vtxo_id = FederationBarkVtxoId::from_bytes(input_vtxo.id().to_bytes())
        .map_err(|_| invalid("Bark input VTXO id is invalid"))?;
    let matches_plan = plan.inputs.iter().any(|input| {
        input.vtxo_id == vtxo_id
            && input.locator == typed.reference.locator
            && u64::from(input.amount) == input_vtxo.amount().to_sat()
    });
    if !matches_plan
        || input_vtxo.user_pubkey() != derived_key
        || input_vtxo.server_pubkey() != server_pubkey
    {
        return Err(invalid(
            "Bark input VTXO differs from accepted plan input or federation keys",
        ));
    }
    Ok(())
}

fn starts_with_len_prefixed(slice: &[u8], expected: &[u8]) -> bool {
    let Some(len_bytes) = slice.get(..4) else {
        return false;
    };
    let len = u32::from_be_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]) as usize;
    len == expected.len() && slice.get(4..4 + len) == Some(expected)
}

fn read_len_prefixed<'a>(cursor: &mut &'a [u8]) -> Result<&'a [u8], FederationError> {
    let len_bytes = read_fixed::<4>(cursor)?;
    let len = u32::from_be_bytes(len_bytes) as usize;
    if cursor.len() < len {
        return Err(invalid("Bark transcript field length exceeds buffer"));
    }
    let (value, rest) = cursor.split_at(len);
    *cursor = rest;
    Ok(value)
}

fn read_len_prefixed_array<const N: usize>(cursor: &mut &[u8]) -> Result<[u8; N], FederationError> {
    let bytes = read_len_prefixed(cursor)?;
    bytes
        .try_into()
        .map_err(|_| invalid("Bark transcript field has unexpected byte length"))
}

fn read_fixed<const N: usize>(cursor: &mut &[u8]) -> Result<[u8; N], FederationError> {
    if cursor.len() < N {
        return Err(invalid("Bark transcript is truncated"));
    }
    let (head, rest) = cursor.split_at(N);
    *cursor = rest;
    head.try_into()
        .map_err(|_| invalid("Bark transcript fixed slice conversion failed"))
}

fn read_u8(cursor: &mut &[u8]) -> Result<u8, FederationError> {
    Ok(read_fixed::<1>(cursor)?[0])
}

fn parse_operation_tag(tag: u8) -> Result<VtxoSigningOperation, FederationError> {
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::str::FromStr;

    use bark::ark::vtxo::{Bare, Full, Vtxo};
    use bark::ark::ProtocolEncoding;
    use bark::custody::CustodySessionContext;
    use bitcoin::hashes::Hash;
    use bitcoin::secp256k1::{PublicKey, Secp256k1, SecretKey};
    use bitcoin::{
        absolute, transaction, Amount as BtcAmount, Network, OutPoint, ScriptBuf, Transaction, Txid,
    };
    use cashu::MintUrl;
    use cdk_common::federation::{
        FederationAllocatedAddressRef, FederationConfig, FederationDkgCeremonyId,
        FederationFrostApplicationConfig, FederationFrostApplicationId, FederationFrostDkgContext,
        FederationFrostRootPublicConfig, FederationFrostRootRecord, FederationFrostWalletConfig,
        FederationOnchainConfirmationPolicy, FederationOperationId, MemberConfigPublic, MemberId,
        ThresholdParams,
    };
    use cdk_common::{Amount, SecretKey as CdkSecretKey};
    use cdk_federation_bark::{
        federation_bark_frost_applications, FederationBarkActionId, FederationBarkActionKind,
        FederationBarkActionPlan, FederationBarkArtifact, FederationBarkArtifactKind,
        FederationBarkCustodyProtocol, FederationBarkDigest, FederationBarkExternalId,
        FederationBarkFrostApplicationConfig, FederationBarkFrostAuthorization,
        FederationBarkOperation, FederationBarkPolicyConfig, FederationBarkReceiveAntiDosPolicy,
        FederationBarkRecoveryApplicationConfig, FederationBarkRecoverySetupConfig,
        FederationBarkSemanticPhase, FederationBarkVtxoId, FederationBarkVtxoInput,
        FederationBarkVtxoLocator, FEDERATION_BARK_AUTHORIZATION_VERSION,
        FEDERATION_BARK_OPERATION_VERSION,
    };
    use cdk_frost::rand_core::SeedableRng;
    use cdk_frost::{advance_dkg, finish_dkg, start_dkg, SecretEncryptionKey};
    use cdk_frost_bark::{BarkKeyLocator, FrostBark};
    use rand_chacha::ChaCha20Rng;

    use super::*;

    fn test_adapter_and_config(server_pubkey: PublicKey) -> (FederationConfig, FrostBark) {
        let members = (1..=3)
            .map(|id| {
                let member_id = MemberId::new(id).expect("member");
                let secret = CdkSecretKey::from_slice(&[id as u8; 32]).expect("identity");
                (
                    member_id,
                    MemberConfigPublic {
                        member_id,
                        public_mint_url: MintUrl::from_str(&format!(
                            "https://mint{id}.example.com"
                        ))
                        .expect("mint url"),
                        federation_api_url: MintUrl::from_str(&format!(
                            "https://fed{id}.example.com"
                        ))
                        .expect("fed url"),
                        identity_public_key: secret.public_key(),
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        let mut config = FederationConfig::new(
            cdk_common::federation::FederationSetupAuthorizationHash::from_bytes([1; 32]),
            ThresholdParams::new(3, 2, 2).expect("threshold"),
            members,
            Vec::new(),
        )
        .expect("config");

        let context = FederationFrostDkgContext::new(
            &config,
            FederationDkgCeremonyId::from_bytes([41; 32]),
            1,
        )
        .expect("dkg context");
        let frost_context = context.to_frost_context().expect("frost context");
        let mut rng = ChaCha20Rng::from_seed([42; 32]);
        let mut r1_sec = BTreeMap::new();
        let mut r1_pkg = BTreeMap::new();
        for id in 1..=3 {
            let fm = cdk_frost::MemberId::new(id).expect("fm");
            let (s, p) = start_dkg(frost_context.clone(), fm, &mut rng).expect("r1");
            r1_sec.insert(id, s);
            r1_pkg.insert(id, p);
        }
        let mut r2_sec = BTreeMap::new();
        let mut r2_pkg = BTreeMap::new();
        for id in 1..=3 {
            let received = r1_pkg
                .iter()
                .filter(|(peer, _)| **peer != id)
                .map(|(_, pkg)| pkg.clone());
            let (s, out) = advance_dkg(r1_sec.remove(&id).expect("r1s"), received).expect("r2");
            r2_sec.insert(id, s);
            r2_pkg.insert(id, out);
        }
        let fm1 = cdk_frost::MemberId::new(1).expect("fm1");
        let root = finish_dkg(
            r2_sec.remove(&1).expect("r2s"),
            r1_pkg
                .iter()
                .filter(|(peer, _)| **peer != 1)
                .map(|(_, pkg)| pkg.clone()),
            r2_pkg
                .iter()
                .filter(|(peer, _)| **peer != 1)
                .map(|(_, out)| out.get(&fm1).expect("r2c").clone()),
        )
        .expect("finish dkg");
        let enc = SecretEncryptionKey::new([91; 32]).expect("enc");
        let sealed = root.seal(&enc, &mut rng).expect("sealed");
        let record = FederationFrostRootRecord {
            context,
            member_id: MemberId::new(1).expect("m1"),
            public_package: root.public().encode(),
            encrypted_root_share: sealed.to_bytes(),
        };
        let root_pub =
            FederationFrostRootPublicConfig::from_dkg_record(&config, &record).expect("root pub");
        let onchain = FederationFrostApplicationConfig::new_cdk_onchain(
            &config,
            &root_pub,
            1,
            Network::Regtest,
            FederationOnchainConfirmationPolicy::new(2).expect("confirmations"),
            1,
        )
        .expect("onchain");
        let policy = FederationBarkPolicyConfig::new(
            0,
            0,
            10,
            5_000,
            18,
            18,
            144,
            18,
            30,
            FederationBarkReceiveAntiDosPolicy::NoProof,
        )
        .expect("policy");
        let bark_app = FederationBarkFrostApplicationConfig::new(
            &config,
            &root_pub,
            1,
            Network::Regtest,
            server_pubkey,
            policy,
        )
        .expect("bark app");
        let recovery_app = FederationBarkRecoveryApplicationConfig::new(
            &config,
            &root_pub,
            FederationBarkRecoverySetupConfig {
                application_key_epoch: 1,
                network: Network::Regtest,
                minimum_confirmations: 2,
                fee_policy_version: 1,
            },
        )
        .expect("rec app");
        let apps =
            federation_bark_frost_applications(&config, &root_pub, bark_app.clone(), recovery_app)
                .expect("apps");
        config.frost_wallet = Some(
            FederationFrostWalletConfig::new(&config, root_pub.clone(), Some(onchain), apps)
                .expect("fw"),
        );
        let adapter = FrostBark::new(
            bark_app
                .derived_public_package(&config, &root_pub)
                .expect("derived"),
        )
        .expect("adapter");
        (config, adapter)
    }

    fn test_vtxo(
        user_pubkey: PublicKey,
        server_pubkey: PublicKey,
        amount_sat: u64,
        seed: u8,
    ) -> Vtxo<Full> {
        let point = OutPoint::new(Txid::from_slice(&[seed; 32]).expect("txid"), 0);
        let bare = Vtxo::<Bare>::new(
            point,
            VtxoPolicy::new_pubkey(user_pubkey),
            BtcAmount::from_sat(amount_sat),
            1_000,
            server_pubkey,
            12,
            point,
        );
        Vtxo::<Full>::deserialize(&bare.serialize()).expect("vtxo")
    }

    fn build_exit_plan(
        vtxos: &[Vtxo<Full>],
        locators: &[FederationBarkVtxoLocator],
        destination_script: ScriptBuf,
    ) -> (FederationBarkActionPlan, FederationBarkDigest) {
        let m1 = MemberId::new(1).expect("m1");
        let m2 = MemberId::new(2).expect("m2");
        let action_id = FederationBarkActionId::from_bytes([0x55; 32]).expect("action");
        let pred_id = FederationOperationId::from_bytes([0x66; 32]);
        let mut inputs = vtxos
            .iter()
            .zip(locators)
            .map(|(vtxo, locator)| FederationBarkVtxoInput {
                vtxo_id: FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes()).expect("id"),
                locator: *locator,
                amount: Amount::from(vtxo.amount().to_sat()),
            })
            .collect::<Vec<_>>();
        inputs.sort();
        let total_input: u64 = vtxos.iter().map(|v| v.amount().to_sat()).sum();
        let fee_bound = 2_000u64;
        let minimum_recovered = total_input - fee_bound;
        let external_id =
            FederationBarkExternalId::derive_emergency_exit(action_id, pred_id, 1).expect("ext");
        let mut plan = FederationBarkActionPlan {
            version: FEDERATION_BARK_OPERATION_VERSION,
            action_id,
            quote: None,
            kind: FederationBarkActionKind::EmergencyExit,
            actor: m1,
            predecessor_operation_id: pred_id,
            payment_hash: None,
            inputs,
            outputs: Vec::new(),
            revocation_locator: None,
            external_amount: Amount::from(minimum_recovered),
            fee_amount: Amount::from(fee_bound),
            fee_bound: Amount::from(fee_bound),
            certified_receive_htlcs: None,
            artifacts: Vec::new(),
            external_id,
            signer_set: vec![m1, m2],
            attempt: 1,
            expires_at: 1_000,
        };
        let vtxo_artifacts = vtxos
            .iter()
            .map(|v| {
                let bytes = v.serialize();
                FederationBarkArtifact {
                    kind: FederationBarkArtifactKind::Vtxo,
                    hash: FederationBarkDigest::from_bytes(
                        bitcoin::hashes::sha256::Hash::hash(&bytes).to_byte_array(),
                    )
                    .expect("hash"),
                    bytes,
                }
            })
            .collect::<Vec<_>>();
        let dummy_tx_bytes = bitcoin::consensus::serialize(&Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: Vec::new(),
            output: Vec::new(),
        });
        let destination = FederationAllocatedAddressRef {
            application_id: FederationFrostApplicationId::from_bytes([0xaa; 32]).expect("app id"),
            application_key_epoch: 1,
            quote: cdk_federation_bark::federation_bark_exit_allocation_quote(action_id),
            keychain: cdk_common::federation::FederationAddressKeychain::External,
            derivation_index: 0,
        };
        plan.bind_emergency_exit_artifacts(
            destination,
            destination_script.to_bytes(),
            Network::Regtest,
            250,
            800,
            2,
            vtxo_artifacts,
            [dummy_tx_bytes],
        )
        .expect("bind");
        let commitment = FederationBarkOperation::ActionPlan(plan.clone())
            .commitment()
            .expect("commit");
        (plan, commitment)
    }

    fn build_schnorr_transcript(
        inner_auth: &[u8],
        session_id: bark::custody::CustodySessionId,
        locator_index: u32,
        message: [u8; 32],
        op_tag: u8,
    ) -> Vec<u8> {
        let mut transcript = inner_auth.to_vec();
        for field in [
            SCHNORR_REQUEST_TAG,
            &session_id.to_bytes(),
            &locator_index.to_be_bytes(),
            &message,
        ] {
            transcript.extend_from_slice(&(field.len() as u32).to_be_bytes());
            transcript.extend_from_slice(field);
        }
        transcript.push(op_tag);
        transcript
    }

    fn build_frost_auth(
        config: &FederationConfig,
        adapter: &FrostBark,
        plan: &FederationBarkActionPlan,
        plan_commitment: FederationBarkDigest,
        locator: FederationBarkVtxoLocator,
        message: [u8; 32],
        request_transcript: Vec<u8>,
    ) -> FederationBarkFrostAuthorization {
        let app = cdk_federation_bark::federation_bark_application(config)
            .expect("app")
            .expect("some");
        let derived = adapter
            .derive(BarkKeyLocator::vtxo(locator.index))
            .expect("derived");
        let reference = cdk_federation_bark::FederationBarkAuthorizationReference {
            version: FEDERATION_BARK_AUTHORIZATION_VERSION,
            federation_id: config.federation_id,
            application_id: app.application_id,
            root_key_epoch: app.root_key_epoch,
            application_key_epoch: app.application_key_epoch,
            application_derivation_version: app.derivation_version,
            accepted_operation_id: FederationOperationId::from_bytes([0x77; 32]),
            accepted_operation_index: 1,
            action_id: plan.action_id,
            phase: FederationBarkSemanticPhase::ExitPlanned,
            object_ordinal: 0,
            operation_kind: cdk_federation_bark::FederationBarkOperationKind::ActionPlan,
            plan_or_result_hash: plan_commitment,
            locator,
            protocol: FederationBarkCustodyProtocol::Frost,
            transcript_hash: cdk_federation_bark::federation_bark_custody_transcript_hash(
                &request_transcript,
            )
            .expect("th"),
            signer_set: plan.signer_set.clone(),
            attempt: plan.attempt,
            network: app.network,
            ark_server_public_key: app.ark_server_public_key,
        };
        FederationBarkFrostAuthorization::new(
            reference,
            message,
            derived.signing_derivation(),
            request_transcript,
        )
        .expect("auth")
    }

    #[test]
    fn emergency_exit_rejects_arbitrary_message_signing_oracle() {
        let server_pubkey = SecretKey::from_slice(&[0x11; 32])
            .expect("sk")
            .public_key(&Secp256k1::new());
        let (config, adapter) = test_adapter_and_config(server_pubkey);
        let locator = FederationBarkVtxoLocator::vtxo_custody(0);
        let derived_key = adapter
            .derive(BarkKeyLocator::vtxo(locator.index))
            .expect("derived")
            .public_key();
        let vtxo = test_vtxo(derived_key, server_pubkey, 50_000, 0x22);
        let dest_script =
            ScriptBuf::new_p2tr_tweaked(bitcoin::key::TweakedPublicKey::dangerous_assume_tweaked(
                derived_key.x_only_public_key().0,
            ));
        let (plan, plan_commitment) =
            build_exit_plan(std::slice::from_ref(&vtxo), &[locator], dest_script);

        // Craft an arbitrary 32-byte message (e.g., sighash paying an attacker)
        // with a fake script_and_cb containing only `[xonly_derived_key, 0x00]`.
        let attacker_message = [0xde; 32];
        let mut inner_auth = plan_commitment.to_bytes().to_vec();
        inner_auth.extend_from_slice(UNILATERAL_EXIT_DOMAIN);
        inner_auth.extend_from_slice(&vtxo.id().to_bytes());
        inner_auth.extend_from_slice(&vtxo.amount().to_sat().to_be_bytes());
        inner_auth.extend_from_slice(&derived_key.serialize());
        inner_auth.extend_from_slice(&derived_key.x_only_public_key().0.serialize());
        inner_auth.push(0x00);
        inner_auth.extend_from_slice(&attacker_message);

        let session_ctx =
            CustodySessionContext::new(plan.action_id.to_bytes(), plan.attempt).expect("ctx");
        let session_id = session_ctx.derive_session_id(30, 0, 0, &inner_auth);
        let transcript =
            build_schnorr_transcript(&inner_auth, session_id, locator.index, attacker_message, 9);
        let typed = build_frost_auth(
            &config,
            &adapter,
            &plan,
            plan_commitment,
            locator,
            attacker_message,
            transcript,
        );

        let result = validate_bark_signing_transcript(
            &plan,
            plan_commitment,
            plan.attempt,
            None,
            &adapter,
            server_pubkey,
            &typed,
        );
        assert!(
            result.is_err(),
            "arbitrary message under UNILATERAL_EXIT_DOMAIN must be rejected"
        );
    }

    fn build_schnorr_exit_transcript(
        inner_auth: &[u8],
        session_id: bark::custody::CustodySessionId,
        locator_index: u32,
        message: [u8; 32],
        op_tag: u8,
        params: EmergencyExitDrainParams,
    ) -> Vec<u8> {
        let mut transcript = inner_auth.to_vec();
        for field in [
            SCHNORR_EXIT_REQUEST_TAG,
            &session_id.to_bytes(),
            &locator_index.to_be_bytes(),
            &message,
        ] {
            transcript.extend_from_slice(&(field.len() as u32).to_be_bytes());
            transcript.extend_from_slice(field);
        }
        transcript.push(op_tag);
        transcript.extend_from_slice(&4_u32.to_be_bytes());
        transcript.extend_from_slice(&params.lock_time_height.to_be_bytes());
        transcript.extend_from_slice(&8_u32.to_be_bytes());
        transcript.extend_from_slice(&params.output_value_sat.to_be_bytes());
        transcript
    }

    #[test]
    fn emergency_exit_accepts_valid_pass1_and_pass2_drain_and_rejects_tampering() {
        let server_pubkey = SecretKey::from_slice(&[0x11; 32])
            .expect("sk")
            .public_key(&Secp256k1::new());
        let (config, adapter) = test_adapter_and_config(server_pubkey);
        let loc0 = FederationBarkVtxoLocator::vtxo_custody(0);
        let loc1 = FederationBarkVtxoLocator::vtxo_custody(1);
        let key0 = adapter
            .derive(BarkKeyLocator::vtxo(loc0.index))
            .expect("k0")
            .public_key();
        let key1 = adapter
            .derive(BarkKeyLocator::vtxo(loc1.index))
            .expect("k1")
            .public_key();
        let vtxo0 = test_vtxo(key0, server_pubkey, 40_000, 0x33);
        let vtxo1 = test_vtxo(key1, server_pubkey, 60_000, 0x44);
        let dest_script = ScriptBuf::new_p2tr_tweaked(
            bitcoin::key::TweakedPublicKey::dangerous_assume_tweaked(key0.x_only_public_key().0),
        );
        let (plan, plan_commitment) = build_exit_plan(
            &[vtxo0.clone(), vtxo1.clone()],
            &[loc0, loc1],
            dest_script.clone(),
        );
        let model =
            EmergencyExitDrainModel::from_plan(&plan, &adapter, server_pubkey).expect("model");
        let tip_height = 850_u32;
        let lock_time = absolute::LockTime::from_height(tip_height).expect("lock time");
        let pass2_output = model
            .expected_pass2_output_sat(lock_time)
            .expect("pass2 output");
        assert!(pass2_output < model.total_input_sat);

        let session_ctx =
            CustodySessionContext::new(plan.action_id.to_bytes(), plan.attempt).expect("ctx");

        // 1. Both Pass 1 (weight estimation) and Pass 2 (final drain) succeed for every input.
        for output_value_sat in [model.total_input_sat, pass2_output] {
            for (idx, entry) in model.entries.iter().enumerate() {
                let sighash = model
                    .compute_input_sighash(idx, lock_time, output_value_sat)
                    .expect("sighash");
                let mut inner_auth = plan_commitment.to_bytes().to_vec();
                inner_auth.extend_from_slice(UNILATERAL_EXIT_DOMAIN);
                inner_auth.extend_from_slice(&entry.vtxo.id().to_bytes());
                inner_auth.extend_from_slice(&entry.vtxo.amount().to_sat().to_be_bytes());
                inner_auth.extend_from_slice(&entry.clause.pubkey().serialize());
                inner_auth.extend_from_slice(entry.clause.tapscript().as_bytes());
                inner_auth.extend_from_slice(&entry.clause.control_block(&entry.vtxo).serialize());
                inner_auth.extend_from_slice(&sighash);

                // Coordinator resolution finds the exact drain params.
                let resolved = resolve_emergency_exit_drain_params(
                    &plan,
                    plan_commitment,
                    &adapter,
                    server_pubkey,
                    Some(tip_height.saturating_sub(1)),
                    &inner_auth,
                    sighash,
                )
                .expect("resolve params");
                assert_eq!(
                    resolved,
                    EmergencyExitDrainParams {
                        lock_time_height: tip_height,
                        output_value_sat,
                    }
                );

                let session_id = session_ctx.derive_session_id(30, 0, 0, &inner_auth);
                let transcript = build_schnorr_exit_transcript(
                    &inner_auth,
                    session_id,
                    entry.input.locator.index,
                    sighash,
                    9,
                    resolved,
                );
                let typed = build_frost_auth(
                    &config,
                    &adapter,
                    &plan,
                    plan_commitment,
                    entry.input.locator,
                    sighash,
                    transcript,
                );
                let validated = validate_bark_signing_transcript(
                    &plan,
                    plan_commitment,
                    plan.attempt,
                    None,
                    &adapter,
                    server_pubkey,
                    &typed,
                )
                .expect("legitimate exit drain signing must succeed");
                assert_eq!(validated.message, sighash);
            }
        }

        // 2. Drain transaction paying an attacker destination script is rejected.
        let attacker_key = SecretKey::from_slice(&[0x99; 32])
            .expect("attacker sk")
            .public_key(&Secp256k1::new());
        let attacker_script =
            ScriptBuf::new_p2tr_tweaked(bitcoin::key::TweakedPublicKey::dangerous_assume_tweaked(
                attacker_key.x_only_public_key().0,
            ));
        assert_ne!(attacker_script, dest_script);
        let target_entry = &model.entries[0];
        let attacker_tx = Transaction {
            version: transaction::Version::TWO,
            lock_time,
            input: model
                .entries
                .iter()
                .map(|entry| TxIn {
                    previous_output: entry.vtxo.point(),
                    script_sig: ScriptBuf::new(),
                    sequence: entry.clause.sequence().unwrap_or(Sequence::ZERO),
                    witness: Witness::new(),
                })
                .collect(),
            output: vec![TxOut {
                script_pubkey: attacker_script,
                value: BitcoinAmount::from_sat(pass2_output),
            }],
        };
        let prevouts = model
            .entries
            .iter()
            .map(|entry| entry.vtxo.txout())
            .collect::<Vec<_>>();
        let leaf_hash =
            TapLeafHash::from_script(&target_entry.clause.tapscript(), LeafVersion::TapScript);
        let attacker_sighash = SighashCache::new(&attacker_tx)
            .taproot_script_spend_signature_hash(
                0,
                &Prevouts::All(&prevouts),
                leaf_hash,
                TapSighashType::Default,
            )
            .expect("attacker sighash")
            .to_byte_array();
        let mut attacker_inner = plan_commitment.to_bytes().to_vec();
        attacker_inner.extend_from_slice(UNILATERAL_EXIT_DOMAIN);
        attacker_inner.extend_from_slice(&target_entry.vtxo.id().to_bytes());
        attacker_inner.extend_from_slice(&target_entry.vtxo.amount().to_sat().to_be_bytes());
        attacker_inner.extend_from_slice(&target_entry.clause.pubkey().serialize());
        attacker_inner.extend_from_slice(target_entry.clause.tapscript().as_bytes());
        attacker_inner.extend_from_slice(
            &target_entry
                .clause
                .control_block(&target_entry.vtxo)
                .serialize(),
        );
        attacker_inner.extend_from_slice(&attacker_sighash);
        let attacker_session = session_ctx.derive_session_id(30, 0, 0, &attacker_inner);
        let attacker_transcript = build_schnorr_exit_transcript(
            &attacker_inner,
            attacker_session,
            target_entry.input.locator.index,
            attacker_sighash,
            9,
            EmergencyExitDrainParams {
                lock_time_height: tip_height,
                output_value_sat: pass2_output,
            },
        );
        let attacker_typed = build_frost_auth(
            &config,
            &adapter,
            &plan,
            plan_commitment,
            target_entry.input.locator,
            attacker_sighash,
            attacker_transcript,
        );
        assert!(
            validate_bark_signing_transcript(
                &plan,
                plan_commitment,
                plan.attempt,
                None,
                &adapter,
                server_pubkey,
                &attacker_typed,
            )
            .is_err(),
            "drain paying attacker script must be rejected"
        );

        // 3. Inflated fee (wrong output value) and lock_time < trigger_height are rejected.
        for bad_params in [
            EmergencyExitDrainParams {
                lock_time_height: tip_height,
                output_value_sat: pass2_output.saturating_sub(1),
            },
            EmergencyExitDrainParams {
                lock_time_height: 799,
                output_value_sat: pass2_output,
            },
        ] {
            let bad_lock =
                absolute::LockTime::from_height(bad_params.lock_time_height).expect("lt");
            let bad_sighash = model
                .compute_input_sighash(0, bad_lock, bad_params.output_value_sat)
                .expect("bad sighash");
            let mut bad_inner = plan_commitment.to_bytes().to_vec();
            bad_inner.extend_from_slice(UNILATERAL_EXIT_DOMAIN);
            bad_inner.extend_from_slice(&target_entry.vtxo.id().to_bytes());
            bad_inner.extend_from_slice(&target_entry.vtxo.amount().to_sat().to_be_bytes());
            bad_inner.extend_from_slice(&target_entry.clause.pubkey().serialize());
            bad_inner.extend_from_slice(target_entry.clause.tapscript().as_bytes());
            bad_inner.extend_from_slice(
                &target_entry
                    .clause
                    .control_block(&target_entry.vtxo)
                    .serialize(),
            );
            bad_inner.extend_from_slice(&bad_sighash);
            let bad_session = session_ctx.derive_session_id(30, 0, 0, &bad_inner);
            let bad_transcript = build_schnorr_exit_transcript(
                &bad_inner,
                bad_session,
                target_entry.input.locator.index,
                bad_sighash,
                9,
                bad_params,
            );
            let bad_typed = build_frost_auth(
                &config,
                &adapter,
                &plan,
                plan_commitment,
                target_entry.input.locator,
                bad_sighash,
                bad_transcript,
            );
            assert!(
                validate_bark_signing_transcript(
                    &plan,
                    plan_commitment,
                    plan.attempt,
                    None,
                    &adapter,
                    server_pubkey,
                    &bad_typed,
                )
                .is_err(),
                "tampered drain fee or pre-trigger lock_time must be rejected"
            );
        }

        // 4. Forged script_and_cb (`[xonly_key, 0x00]`) is rejected even with a real sighash.
        let real_sighash = model
            .compute_input_sighash(0, lock_time, pass2_output)
            .expect("real sighash");
        let mut forged_cb_inner = plan_commitment.to_bytes().to_vec();
        forged_cb_inner.extend_from_slice(UNILATERAL_EXIT_DOMAIN);
        forged_cb_inner.extend_from_slice(&target_entry.vtxo.id().to_bytes());
        forged_cb_inner.extend_from_slice(&target_entry.vtxo.amount().to_sat().to_be_bytes());
        forged_cb_inner.extend_from_slice(&target_entry.clause.pubkey().serialize());
        forged_cb_inner.extend_from_slice(
            &target_entry
                .clause
                .pubkey()
                .x_only_public_key()
                .0
                .serialize(),
        );
        forged_cb_inner.push(0x00);
        forged_cb_inner.extend_from_slice(&real_sighash);
        let forged_cb_session = session_ctx.derive_session_id(30, 0, 0, &forged_cb_inner);
        let forged_cb_transcript = build_schnorr_exit_transcript(
            &forged_cb_inner,
            forged_cb_session,
            target_entry.input.locator.index,
            real_sighash,
            9,
            EmergencyExitDrainParams {
                lock_time_height: tip_height,
                output_value_sat: pass2_output,
            },
        );
        let forged_cb_typed = build_frost_auth(
            &config,
            &adapter,
            &plan,
            plan_commitment,
            target_entry.input.locator,
            real_sighash,
            forged_cb_transcript,
        );
        assert!(
            validate_bark_signing_transcript(
                &plan,
                plan_commitment,
                plan.attempt,
                None,
                &adapter,
                server_pubkey,
                &forged_cb_typed,
            )
            .is_err(),
            "forged script_and_cb must be rejected"
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn build_musig2_transcript(
        inner_auth: &[u8],
        session_id: bark::custody::CustodySessionId,
        locator_index: u32,
        message: [u8; 32],
        op_tag: u8,
        pk0: PublicKey,
        pk1: PublicKey,
        xonly_tweak: Option<[u8; 32]>,
    ) -> Vec<u8> {
        let mut transcript = inner_auth.to_vec();
        for field in [
            MUSIG2_REQUEST_TAG,
            &session_id.to_bytes(),
            &locator_index.to_be_bytes(),
            &message,
        ] {
            transcript.extend_from_slice(&(field.len() as u32).to_be_bytes());
            transcript.extend_from_slice(field);
        }
        transcript.push(op_tag);
        for pk in [pk0, pk1] {
            let bytes = pk.serialize();
            transcript.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
            transcript.extend_from_slice(&bytes);
        }
        match xonly_tweak {
            Some(tweak) => {
                transcript.push(1);
                transcript.extend_from_slice(&(tweak.len() as u32).to_be_bytes());
                transcript.extend_from_slice(&tweak);
            }
            None => transcript.push(0),
        }
        transcript
    }

    #[allow(clippy::too_many_arguments)]
    fn build_bark_auth(
        config: &FederationConfig,
        adapter: &FrostBark,
        plan: &FederationBarkActionPlan,
        plan_commitment: FederationBarkDigest,
        phase: FederationBarkSemanticPhase,
        protocol: FederationBarkCustodyProtocol,
        locator: FederationBarkVtxoLocator,
        message: [u8; 32],
        request_transcript: Vec<u8>,
    ) -> FederationBarkFrostAuthorization {
        let app = cdk_federation_bark::federation_bark_application(config)
            .expect("app")
            .expect("some");
        let derived = adapter
            .derive(BarkKeyLocator::vtxo(locator.index))
            .expect("derived");
        let reference = cdk_federation_bark::FederationBarkAuthorizationReference {
            version: FEDERATION_BARK_AUTHORIZATION_VERSION,
            federation_id: config.federation_id,
            application_id: app.application_id,
            root_key_epoch: app.root_key_epoch,
            application_key_epoch: app.application_key_epoch,
            application_derivation_version: app.derivation_version,
            accepted_operation_id: FederationOperationId::from_bytes([0x77; 32]),
            accepted_operation_index: 1,
            action_id: plan.action_id,
            phase,
            object_ordinal: 0,
            operation_kind: if phase == FederationBarkSemanticPhase::SigningAttemptAdvanced {
                cdk_federation_bark::FederationBarkOperationKind::ActionTransition
            } else {
                cdk_federation_bark::FederationBarkOperationKind::ActionPlan
            },
            plan_or_result_hash: plan_commitment,
            locator,
            protocol,
            transcript_hash: cdk_federation_bark::federation_bark_custody_transcript_hash(
                &request_transcript,
            )
            .expect("th"),
            signer_set: plan.signer_set.clone(),
            attempt: plan.attempt,
            network: app.network,
            ark_server_public_key: app.ark_server_public_key,
        };
        FederationBarkFrostAuthorization::new(
            reference,
            message,
            derived.signing_derivation(),
            request_transcript,
        )
        .expect("auth")
    }

    fn build_lightning_send_plan(
        vtxos: &[Vtxo<Full>],
        locators: &[FederationBarkVtxoLocator],
        external_sat: u64,
        fee_sat: u64,
        htlc_expiry: u32,
        payment_hash: FederationBarkDigest,
    ) -> (FederationBarkActionPlan, FederationBarkDigest) {
        let m1 = MemberId::new(1).expect("m1");
        let m2 = MemberId::new(2).expect("m2");
        let action_id = FederationBarkActionId::from_bytes([0x61; 32]).expect("action");
        let pred_id = FederationOperationId::from_bytes([0x62; 32]);
        let mut inputs = vtxos
            .iter()
            .zip(locators)
            .map(|(vtxo, locator)| FederationBarkVtxoInput {
                vtxo_id: FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes()).expect("id"),
                locator: *locator,
                amount: Amount::from(vtxo.amount().to_sat()),
            })
            .collect::<Vec<_>>();
        inputs.sort();
        let total_input: u64 = vtxos.iter().map(|v| v.amount().to_sat()).sum();
        let change_sat = total_input - external_sat - fee_sat;
        let external_id =
            FederationBarkExternalId::derive_lightning_send(action_id, pred_id, 1).expect("ext");
        let mut plan = FederationBarkActionPlan {
            version: FEDERATION_BARK_OPERATION_VERSION,
            action_id,
            quote: Some("test-send-quote".to_string()),
            kind: FederationBarkActionKind::LightningSend,
            actor: m1,
            predecessor_operation_id: pred_id,
            payment_hash: Some(payment_hash),
            inputs,
            outputs: vec![cdk_federation_bark::FederationBarkVtxoOutput {
                locator: FederationBarkVtxoLocator::vtxo_custody(10),
                amount: Amount::from(change_sat),
                artifact_hash: FederationBarkDigest::from_bytes([0x63; 32]).expect("ah"),
            }],
            revocation_locator: Some(FederationBarkVtxoLocator::vtxo_custody(11)),
            external_amount: Amount::from(external_sat),
            fee_amount: Amount::from(fee_sat),
            fee_bound: Amount::from(fee_sat),
            certified_receive_htlcs: None,
            artifacts: Vec::new(),
            external_id,
            signer_set: vec![m1, m2],
            attempt: 1,
            expires_at: u64::from(htlc_expiry),
        };
        let invoice_sk = SecretKey::from_slice(&[0x53; 32]).expect("inv sk");
        let secp = Secp256k1::new();
        let invoice = cashu::lightning_invoice::InvoiceBuilder::new(
            cashu::lightning_invoice::Currency::Regtest,
        )
        .description("test-send".to_string())
        .payment_hash(
            bitcoin::hashes::sha256::Hash::from_slice(&payment_hash.to_bytes()).expect("ph"),
        )
        .payment_secret(cashu::lightning_invoice::PaymentSecret([44u8; 32]))
        .amount_milli_satoshis(external_sat * 1_000)
        .current_timestamp()
        .min_final_cltv_expiry_delta(144)
        .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &invoice_sk))
        .expect("invoice");
        plan.bind_lightning_send_artifacts(&invoice)
            .expect("bind send");
        let commitment = FederationBarkOperation::ActionPlan(plan.clone())
            .commitment()
            .expect("commit");
        (plan, commitment)
    }

    #[test]
    fn lightning_send_enforces_deterministic_per_input_split_and_htlc_expiry() {
        let server_pubkey = SecretKey::from_slice(&[0x11; 32])
            .expect("sk")
            .public_key(&Secp256k1::new());
        let (config, adapter) = test_adapter_and_config(server_pubkey);
        let loc0 = FederationBarkVtxoLocator::vtxo_custody(0);
        let loc1 = FederationBarkVtxoLocator::vtxo_custody(1);
        let key0 = adapter
            .derive(BarkKeyLocator::vtxo(loc0.index))
            .expect("k0")
            .public_key();
        let key1 = adapter
            .derive(BarkKeyLocator::vtxo(loc1.index))
            .expect("k1")
            .public_key();
        let vtxo0 = test_vtxo(key0, server_pubkey, 6_000, 0x01);
        let vtxo1 = test_vtxo(key1, server_pubkey, 10_000, 0x02);
        let payment_hash = FederationBarkDigest::from_bytes([0x77; 32]).expect("ph");
        // Total inputs = 16_000; HTLC total = 9_000 + 1_000 = 10_000; change = 6_000.
        let (plan, plan_commitment) = build_lightning_send_plan(
            &[vtxo0.clone(), vtxo1.clone()],
            &[loc0, loc1],
            9_000,
            1_000,
            1_500,
            payment_hash,
        );
        let htlc_key = adapter
            .derive(BarkKeyLocator::vtxo(plan.outputs[0].locator.index))
            .expect("hk")
            .public_key();
        let bark_ph = bark::ark::lightning::PaymentHash::from(payment_hash.to_bytes());
        let mut prefix = plan_commitment.to_bytes().to_vec();
        prefix.extend_from_slice(LIGHTNING_SEND_DOMAIN);
        prefix.extend_from_slice(&payment_hash.to_bytes());
        prefix.extend_from_slice(&u64::from(plan.external_amount).to_be_bytes());
        prefix.extend_from_slice(&u64::from(plan.fee_amount).to_be_bytes());
        for input in &plan.inputs {
            prefix.extend_from_slice(&input.vtxo_id.to_bytes());
        }
        let session_ctx =
            CustodySessionContext::new(plan.action_id.to_bytes(), plan.attempt).expect("ctx");

        let vtxo_for_input = |locator: FederationBarkVtxoLocator| -> (&Vtxo<Full>, PublicKey) {
            if locator == loc0 {
                (&vtxo0, key0)
            } else {
                (&vtxo1, key1)
            }
        };

        let make_send_auth = |part_index: usize,
                              destinations: Vec<ArkoorDestination>|
         -> FederationBarkFrostAuthorization {
            let input = &plan.inputs[part_index];
            let (vtxo, key) = vtxo_for_input(input.locator);
            let builder = ArkoorPackageBuilder::new_with_checkpoints([vtxo.clone()], destinations)
                .expect("builder");
            let part = &builder.builders[0];
            let intents = &builder.signing_intents()[0];
            let mut inner_auth = prefix.clone();
            inner_auth.extend_from_slice(&vtxo.serialize());
            for unsigned in part.build_unsigned_vtxos() {
                inner_auth.extend_from_slice(&unsigned.serialize());
            }
            for intent in intents {
                inner_auth.extend_from_slice(&intent.sighash);
                inner_auth.extend_from_slice(&intent.xonly_tweak);
            }
            let intent = &intents[0];
            let session_id = session_ctx.derive_session_id(2, part_index as u32, 0, &inner_auth);
            let transcript = build_musig2_transcript(
                &inner_auth,
                session_id,
                input.locator.index,
                intent.sighash,
                6,
                key,
                server_pubkey,
                Some(intent.xonly_tweak),
            );
            build_bark_auth(
                &config,
                &adapter,
                &plan,
                plan_commitment,
                FederationBarkSemanticPhase::SendPlanned,
                FederationBarkCustodyProtocol::Musig2,
                input.locator,
                intent.sighash,
                transcript,
            )
        };

        // 1. Legitimate deterministic split across both inputs MUST succeed.
        let mut htlc_rem = 10_000_u64;
        for (part_index, input) in plan.inputs.iter().enumerate() {
            let amt = u64::from(input.amount);
            let part_htlc = amt.min(htlc_rem);
            htlc_rem -= part_htlc;
            let part_change = amt - part_htlc;
            let mut dests = Vec::new();
            if part_htlc > 0 {
                dests.push(ArkoorDestination {
                    total_amount: BtcAmount::from_sat(part_htlc),
                    policy: VtxoPolicy::new_server_htlc_send(htlc_key, bark_ph, 1_500),
                });
            }
            if part_change > 0 {
                dests.push(ArkoorDestination {
                    total_amount: BtcAmount::from_sat(part_change),
                    policy: VtxoPolicy::new_pubkey(htlc_key),
                });
            }
            let valid_typed = make_send_auth(part_index, dests);
            validate_bark_signing_transcript(
                &plan,
                plan_commitment,
                plan.attempt,
                None,
                &adapter,
                server_pubkey,
                &valid_typed,
            )
            .expect("legitimate deterministic multi-input send split must succeed");
        }

        // 2. Multi-input HTLC amplification on input #1 (routing entire input to HTLC,
        //    stealing the change allocation) MUST be rejected.
        let second_amt = u64::from(plan.inputs[1].amount);
        let amplified_typed = make_send_auth(
            1,
            vec![ArkoorDestination {
                total_amount: BtcAmount::from_sat(second_amt),
                policy: VtxoPolicy::new_server_htlc_send(htlc_key, bark_ph, 1_500),
            }],
        );
        assert!(
            validate_bark_signing_transcript(
                &plan,
                plan_commitment,
                plan.attempt,
                None,
                &adapter,
                server_pubkey,
                &amplified_typed,
            )
            .is_err(),
            "multi-input HTLC amplification must be rejected"
        );

        // 3. Mismatched htlc_expiry (e.g. plan.expires_at - 1 or far-future height) MUST be rejected.
        let first_amt = u64::from(plan.inputs[0].amount);
        let first_htlc = first_amt.min(10_000);
        for bad_expiry in [1_499_u32, 499_999_999] {
            let bad_expiry_typed = make_send_auth(
                0,
                vec![ArkoorDestination {
                    total_amount: BtcAmount::from_sat(first_htlc),
                    policy: VtxoPolicy::new_server_htlc_send(htlc_key, bark_ph, bad_expiry),
                }],
            );
            assert!(
                validate_bark_signing_transcript(
                    &plan,
                    plan_commitment,
                    plan.attempt,
                    None,
                    &adapter,
                    server_pubkey,
                    &bad_expiry_typed,
                )
                .is_err(),
                "HTLC expiry {bad_expiry} != plan.expires_at must be rejected"
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_forfeit_musig2_transcript(
        inner_auth: &[u8],
        session_id: bark::custody::CustodySessionId,
        locator_index: u32,
        message: [u8; 32],
        op_tag: u8,
        pk0: PublicKey,
        pk1: PublicKey,
        xonly_tweak: Option<[u8; 32]>,
        leaf_vtxo_bytes: &[u8],
        funding_tx_bytes: &[u8],
    ) -> Vec<u8> {
        let mut transcript = inner_auth.to_vec();
        let trailer_start = transcript.len();
        for field in [
            MUSIG2_FORFEIT_REQUEST_TAG,
            &session_id.to_bytes(),
            &locator_index.to_be_bytes(),
            &message,
        ] {
            transcript.extend_from_slice(&(field.len() as u32).to_be_bytes());
            transcript.extend_from_slice(field);
        }
        transcript.push(op_tag);
        for pk in [pk0, pk1] {
            let bytes = pk.serialize();
            transcript.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
            transcript.extend_from_slice(&bytes);
        }
        match xonly_tweak {
            Some(tweak) => {
                transcript.push(1);
                transcript.extend_from_slice(&(tweak.len() as u32).to_be_bytes());
                transcript.extend_from_slice(&tweak);
            }
            None => transcript.push(0),
        }
        transcript.extend_from_slice(&(leaf_vtxo_bytes.len() as u32).to_be_bytes());
        transcript.extend_from_slice(leaf_vtxo_bytes);
        transcript.extend_from_slice(&(funding_tx_bytes.len() as u32).to_be_bytes());
        transcript.extend_from_slice(funding_tx_bytes);
        let trailer_len = (transcript.len() - trailer_start) as u32;
        transcript.extend_from_slice(&trailer_len.to_be_bytes());
        transcript
    }

    fn build_refresh_plan(
        vtxo: &Vtxo<Full>,
        input_locator: FederationBarkVtxoLocator,
        output_locator: FederationBarkVtxoLocator,
    ) -> FederationBarkActionPlan {
        let m1 = MemberId::new(1).expect("m1");
        let m2 = MemberId::new(2).expect("m2");
        let action_id = FederationBarkActionId::from_bytes([0x65; 32]).expect("action");
        let pred_id = FederationOperationId::from_bytes([0x66; 32]);
        let vtxo_bytes = vtxo.serialize();
        let vtxo_artifact = FederationBarkArtifact {
            kind: FederationBarkArtifactKind::Vtxo,
            hash: FederationBarkDigest::from_bytes(
                bitcoin::hashes::sha256::Hash::hash(&vtxo_bytes).to_byte_array(),
            )
            .expect("hash"),
            bytes: vtxo_bytes,
        };
        let mut plan = FederationBarkActionPlan {
            version: FEDERATION_BARK_OPERATION_VERSION,
            action_id,
            quote: None,
            kind: FederationBarkActionKind::Refresh,
            actor: m1,
            predecessor_operation_id: pred_id,
            payment_hash: None,
            inputs: vec![FederationBarkVtxoInput {
                vtxo_id: FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes()).expect("id"),
                locator: input_locator,
                amount: Amount::from(20_000),
            }],
            outputs: vec![cdk_federation_bark::FederationBarkVtxoOutput {
                locator: output_locator,
                amount: Amount::from(20_000),
                artifact_hash: FederationBarkDigest::from_bytes([0x67; 32]).expect("ah"),
            }],
            revocation_locator: None,
            external_amount: Amount::ZERO,
            fee_amount: Amount::ZERO,
            fee_bound: Amount::ZERO,
            certified_receive_htlcs: None,
            artifacts: Vec::new(),
            external_id: FederationBarkExternalId::derive_refresh(action_id, pred_id, 1)
                .expect("ext"),
            signer_set: vec![m1, m2],
            attempt: 1,
            expires_at: 900,
        };
        plan.bind_refresh_artifacts(800, 1_000, [vtxo_artifact])
            .expect("bind refresh");
        plan
    }

    /// Build a fully cosigned hArk round tree and return its first leaf, which
    /// pays `out_key`, together with the round funding transaction.
    fn build_refresh_round_leaf(
        server_pubkey: PublicKey,
        out_key: PublicKey,
        amount_sat: u64,
        unlock_hash: UnlockHash,
    ) -> (Vtxo<Full>, Transaction) {
        let secp = Secp256k1::new();
        let user_cosign_kp =
            bitcoin::key::Keypair::from_seckey_slice(&secp, &[0x21; 32]).expect("uc");
        let server_cosign_kp =
            bitcoin::key::Keypair::from_seckey_slice(&secp, &[0x22; 32]).expect("sc");
        let other_key = SecretKey::from_slice(&[0x31; 32])
            .expect("ok")
            .public_key(&secp);
        let spec = bark::ark::tree::signed::VtxoTreeSpec::new(
            vec![
                bark::ark::tree::signed::VtxoLeafSpec {
                    vtxo: VtxoRequest {
                        amount: BtcAmount::from_sat(amount_sat),
                        policy: VtxoPolicy::new_pubkey(out_key),
                    },
                    cosign_pubkey: None,
                    unlock_hash,
                },
                bark::ark::tree::signed::VtxoLeafSpec {
                    vtxo: VtxoRequest {
                        amount: BtcAmount::from_sat(15_000),
                        policy: VtxoPolicy::new_pubkey(other_key),
                    },
                    cosign_pubkey: None,
                    unlock_hash: UnlockHash::from_byte_array([0xee; 32]),
                },
            ],
            server_pubkey,
            101_000,
            24,
            vec![user_cosign_kp.public_key(), server_cosign_kp.public_key()],
        );
        let funding_tx = Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: Vec::new(),
            output: vec![spec.funding_tx_txout()],
        };
        let utxo = OutPoint::new(funding_tx.compute_txid(), 0);
        let unsigned = spec.into_unsigned_tree(utxo);
        let gen_nonces = |kp: &bitcoin::key::Keypair| -> (Vec<_>, Vec<_>) {
            unsigned
                .internal_sighashes
                .iter()
                .map(|sh| musig::nonce_pair_with_msg(kp, &sh.to_byte_array()))
                .unzip()
        };
        let (u_sec, u_pub) = gen_nonces(&user_cosign_kp);
        let (s_sec, s_pub) = gen_nonces(&server_cosign_kp);
        let agg_nonces = u_pub
            .iter()
            .zip(&s_pub)
            .map(|(u, s)| musig::AggregatedNonce::new(&[u, s]))
            .collect::<Vec<_>>();
        let u_sigs = unsigned.cosign_tree(&agg_nonces, &user_cosign_kp, u_sec);
        let s_sigs = unsigned.cosign_tree(&agg_nonces, &server_cosign_kp, s_sec);
        let sigs = unsigned
            .combine_partial_signatures(
                &agg_nonces,
                &std::collections::HashMap::new(),
                &[&u_sigs, &s_sigs],
            )
            .expect("combine");
        let signed_tree = unsigned.into_signed_tree(sigs);
        let leaf_vtxo = signed_tree
            .into_cached_tree()
            .output_vtxos()
            .next()
            .expect("leaf vtxo");
        (leaf_vtxo, funding_tx)
    }

    #[test]
    fn refresh_forfeit_requires_verified_round_output_leaf_matching_unlock_hash() {
        let secp = Secp256k1::new();
        let server_kp = bitcoin::key::Keypair::from_seckey_slice(&secp, &[0x11; 32]).expect("sk");
        let server_pubkey = server_kp.public_key();
        let (config, adapter) = test_adapter_and_config(server_pubkey);
        let loc0 = FederationBarkVtxoLocator::vtxo_custody(0);
        let out_loc = FederationBarkVtxoLocator::vtxo_custody(1);
        let key0 = adapter
            .derive(BarkKeyLocator::vtxo(loc0.index))
            .expect("k0")
            .public_key();
        let out_key = adapter
            .derive(BarkKeyLocator::vtxo(out_loc.index))
            .expect("out k")
            .public_key();
        let vtxo0 = test_vtxo(key0, server_pubkey, 20_000, 0x05);
        let plan = build_refresh_plan(&vtxo0, loc0, out_loc);
        let plan_commitment = FederationBarkOperation::ActionPlan(plan.clone())
            .commitment()
            .expect("commit");
        let session_ctx =
            CustodySessionContext::new(plan.action_id.to_bytes(), plan.attempt).expect("ctx");

        let pk_bytes = server_pubkey.serialize();
        let mut dummy_nonce_bytes = [0u8; 66];
        dummy_nonce_bytes[..33].copy_from_slice(&pk_bytes);
        dummy_nonce_bytes[33..].copy_from_slice(&pk_bytes);
        let dummy_nonce = musig::PublicNonce::from_byte_array(&dummy_nonce_bytes).expect("nonce");

        // 1. ROUND_FORFEIT_DOMAIN without verified leaf evidence MUST be rejected.
        let arbitrary_unlock = UnlockHash::from_byte_array([0xab; 32]);
        let arb_intent =
            HashLockedForfeitBundle::signing_intent(&vtxo0, arbitrary_unlock, dummy_nonce);
        let mut arb_inner = plan_commitment.to_bytes().to_vec();
        arb_inner.extend_from_slice(ROUND_FORFEIT_DOMAIN);
        arb_inner.extend_from_slice(&vtxo0.serialize());
        arb_inner.extend_from_slice(&arbitrary_unlock.to_byte_array());
        let arb_session = session_ctx.derive_session_id(22, 0, 0, &arb_inner);
        let arb_transcript = build_musig2_transcript(
            &arb_inner,
            arb_session,
            loc0.index,
            arb_intent.sighash,
            2,
            key0,
            server_pubkey,
            Some(arb_intent.xonly_tweak),
        );
        let arb_typed = build_bark_auth(
            &config,
            &adapter,
            &plan,
            plan_commitment,
            FederationBarkSemanticPhase::RefreshPlanned,
            FederationBarkCustodyProtocol::Musig2,
            loc0,
            arb_intent.sighash,
            arb_transcript,
        );
        assert!(
            validate_bark_signing_transcript(
                &plan,
                plan_commitment,
                plan.attempt,
                None,
                &adapter,
                server_pubkey,
                &arb_typed,
            )
            .is_err(),
            "ROUND_FORFEIT_DOMAIN without verified output leaf evidence must be rejected"
        );

        // 2. Build a real signed hArk VTXO tree whose leaf pays `out_key` for 20_000 sat
        //    under `real_unlock_hash`.
        let real_unlock = UnlockHash::from_byte_array([0xcd; 32]);
        let (leaf_vtxo, funding_tx) =
            build_refresh_round_leaf(server_pubkey, out_key, 20_000, real_unlock);
        let leaf_vtxo_bytes = leaf_vtxo.serialize();
        let funding_tx_bytes = bitcoin::consensus::serialize(&funding_tx);

        // 2a. Legitimate ROUND_LEAF_DOMAIN succeeds and `extract_round_leaf_evidence` parses it.
        let mut leaf_inner = plan_commitment.to_bytes().to_vec();
        leaf_inner.extend_from_slice(ROUND_LEAF_DOMAIN);
        leaf_inner.extend_from_slice(&leaf_vtxo_bytes);
        leaf_inner.extend_from_slice(&funding_tx_bytes);
        assert_eq!(
            extract_round_leaf_evidence(plan_commitment, &leaf_inner),
            Some((leaf_vtxo_bytes.clone(), funding_tx_bytes.clone()))
        );
        let leaf_msg = ExternalLeafVtxoCosignContext::signing_message_for(&leaf_vtxo, &funding_tx);
        let leaf_session = session_ctx.derive_session_id(21, 0, 0, &leaf_inner);
        let leaf_transcript = build_musig2_transcript(
            &leaf_inner,
            leaf_session,
            out_loc.index,
            leaf_msg,
            5,
            out_key,
            server_pubkey,
            None,
        );
        let leaf_typed = build_bark_auth(
            &config,
            &adapter,
            &plan,
            plan_commitment,
            FederationBarkSemanticPhase::RefreshPlanned,
            FederationBarkCustodyProtocol::Musig2,
            out_loc,
            leaf_msg,
            leaf_transcript,
        );
        validate_bark_signing_transcript(
            &plan,
            plan_commitment,
            plan.attempt,
            None,
            &adapter,
            server_pubkey,
            &leaf_typed,
        )
        .expect("legitimate ROUND_LEAF_DOMAIN must succeed");

        // 2b. Legitimate ROUND_FORFEIT_DOMAIN with matching leaf evidence + real_unlock succeeds.
        let real_intent = HashLockedForfeitBundle::signing_intent(&vtxo0, real_unlock, dummy_nonce);
        let mut real_inner = plan_commitment.to_bytes().to_vec();
        real_inner.extend_from_slice(ROUND_FORFEIT_DOMAIN);
        real_inner.extend_from_slice(&vtxo0.serialize());
        real_inner.extend_from_slice(&real_unlock.to_byte_array());
        let real_session = session_ctx.derive_session_id(22, 0, 0, &real_inner);
        let real_transcript = build_forfeit_musig2_transcript(
            &real_inner,
            real_session,
            loc0.index,
            real_intent.sighash,
            2,
            key0,
            server_pubkey,
            Some(real_intent.xonly_tweak),
            &leaf_vtxo_bytes,
            &funding_tx_bytes,
        );
        let real_typed = build_bark_auth(
            &config,
            &adapter,
            &plan,
            plan_commitment,
            FederationBarkSemanticPhase::RefreshPlanned,
            FederationBarkCustodyProtocol::Musig2,
            loc0,
            real_intent.sighash,
            real_transcript,
        );
        validate_bark_signing_transcript(
            &plan,
            plan_commitment,
            plan.attempt,
            None,
            &adapter,
            server_pubkey,
            &real_typed,
        )
        .expect("legitimate ROUND_FORFEIT_DOMAIN matching verified leaf unlock_hash must succeed");

        // 3. Mismatched unlock_hash (even with valid leaf evidence) MUST be rejected.
        let bad_unlock_transcript = build_forfeit_musig2_transcript(
            &arb_inner,
            arb_session,
            loc0.index,
            arb_intent.sighash,
            2,
            key0,
            server_pubkey,
            Some(arb_intent.xonly_tweak),
            &leaf_vtxo_bytes,
            &funding_tx_bytes,
        );
        let bad_unlock_typed = build_bark_auth(
            &config,
            &adapter,
            &plan,
            plan_commitment,
            FederationBarkSemanticPhase::RefreshPlanned,
            FederationBarkCustodyProtocol::Musig2,
            loc0,
            arb_intent.sighash,
            bad_unlock_transcript,
        );
        assert!(
            validate_bark_signing_transcript(
                &plan,
                plan_commitment,
                plan.attempt,
                None,
                &adapter,
                server_pubkey,
                &bad_unlock_typed,
            )
            .is_err(),
            "ROUND_FORFEIT_DOMAIN with unlock_hash differing from output leaf must be rejected"
        );

        // 4. Tampered funding_tx (wrong chain anchor) MUST be rejected.
        let mut wrong_funding_tx = funding_tx;
        wrong_funding_tx.lock_time = absolute::LockTime::from_height(1).expect("lt");
        let wrong_funding_bytes = bitcoin::consensus::serialize(&wrong_funding_tx);
        let bad_tx_transcript = build_forfeit_musig2_transcript(
            &real_inner,
            real_session,
            loc0.index,
            real_intent.sighash,
            2,
            key0,
            server_pubkey,
            Some(real_intent.xonly_tweak),
            &leaf_vtxo_bytes,
            &wrong_funding_bytes,
        );
        let bad_tx_typed = build_bark_auth(
            &config,
            &adapter,
            &plan,
            plan_commitment,
            FederationBarkSemanticPhase::RefreshPlanned,
            FederationBarkCustodyProtocol::Musig2,
            loc0,
            real_intent.sighash,
            bad_tx_transcript,
        );
        assert!(
            validate_bark_signing_transcript(
                &plan,
                plan_commitment,
                plan.attempt,
                None,
                &adapter,
                server_pubkey,
                &bad_tx_typed,
            )
            .is_err(),
            "ROUND_FORFEIT_DOMAIN with tampered funding_tx must be rejected"
        );
    }

    /// Build the leaf and forfeit authorizations of one finished round that was
    /// joined under `round_attempt` and is signed under `signing_attempt`.
    fn build_refresh_swap_authorizations(
        config: &FederationConfig,
        adapter: &FrostBark,
        server_pubkey: PublicKey,
        input_locator: FederationBarkVtxoLocator,
        output_locator: FederationBarkVtxoLocator,
        round_attempt: u32,
        signing_attempt: u32,
    ) -> (
        FederationBarkActionPlan,
        FederationBarkDigest,
        [FederationBarkFrostAuthorization; 2],
    ) {
        let derive = |locator: FederationBarkVtxoLocator| {
            adapter
                .derive(BarkKeyLocator::vtxo(locator.index))
                .expect("derived key")
                .public_key()
        };
        let input_key = derive(input_locator);
        let output_key = derive(output_locator);
        let input = test_vtxo(input_key, server_pubkey, 20_000, 0x05);
        let plan = build_refresh_plan(&input, input_locator, output_locator);
        let plan_commitment = FederationBarkOperation::ActionPlan(plan.clone())
            .commitment()
            .expect("plan commitment");
        let round_session =
            CustodySessionContext::new(plan.action_id.to_bytes(), round_attempt).expect("session");
        let unlock_hash = UnlockHash::from_byte_array([0xcd; 32]);
        let (leaf, funding_tx) =
            build_refresh_round_leaf(server_pubkey, output_key, 20_000, unlock_hash);
        let leaf_bytes = leaf.serialize();
        let funding_tx_bytes = bitcoin::consensus::serialize(&funding_tx);
        let phase = if signing_attempt == plan.attempt {
            FederationBarkSemanticPhase::RefreshPlanned
        } else {
            FederationBarkSemanticPhase::SigningAttemptAdvanced
        };
        let authorize = |locator, message, transcript| {
            let mut typed = build_bark_auth(
                config,
                adapter,
                &plan,
                plan_commitment,
                phase,
                FederationBarkCustodyProtocol::Musig2,
                locator,
                message,
                transcript,
            );
            typed.reference.attempt = signing_attempt;
            typed
        };

        let mut leaf_auth = plan_commitment.to_bytes().to_vec();
        leaf_auth.extend_from_slice(ROUND_LEAF_DOMAIN);
        leaf_auth.extend_from_slice(&leaf_bytes);
        leaf_auth.extend_from_slice(&funding_tx_bytes);
        let leaf_message = ExternalLeafVtxoCosignContext::signing_message_for(&leaf, &funding_tx);
        let leaf_typed = authorize(
            output_locator,
            leaf_message,
            build_musig2_transcript(
                &leaf_auth,
                round_session.derive_session_id(21, 0, 0, &leaf_auth),
                output_locator.index,
                leaf_message,
                5,
                output_key,
                server_pubkey,
                None,
            ),
        );

        let mut nonce_bytes = [0_u8; 66];
        nonce_bytes[..33].copy_from_slice(&server_pubkey.serialize());
        nonce_bytes[33..].copy_from_slice(&server_pubkey.serialize());
        let nonce = musig::PublicNonce::from_byte_array(&nonce_bytes).expect("nonce");
        let intent = HashLockedForfeitBundle::signing_intent(&input, unlock_hash, nonce);
        let mut forfeit_auth = plan_commitment.to_bytes().to_vec();
        forfeit_auth.extend_from_slice(ROUND_FORFEIT_DOMAIN);
        forfeit_auth.extend_from_slice(&input.serialize());
        forfeit_auth.extend_from_slice(&unlock_hash.to_byte_array());
        let forfeit_typed = authorize(
            input_locator,
            intent.sighash,
            build_forfeit_musig2_transcript(
                &forfeit_auth,
                round_session.derive_session_id(22, 0, 0, &forfeit_auth),
                input_locator.index,
                intent.sighash,
                2,
                input_key,
                server_pubkey,
                Some(intent.xonly_tweak),
                &leaf_bytes,
                &funding_tx_bytes,
            ),
        );
        (plan, plan_commitment, [leaf_typed, forfeit_typed])
    }

    #[test]
    fn validated_musig_outer_keys_match_the_signing_transcript_for_either_key_order() {
        let server_pubkey = SecretKey::from_slice(&[0x11; 32])
            .expect("server key")
            .public_key(&Secp256k1::new());
        let (config, adapter) = test_adapter_and_config(server_pubkey);
        let server_key = server_pubkey.serialize();
        let mut nonce = [0_u8; 66];
        nonce[..33].copy_from_slice(&server_key);
        nonce[33..].copy_from_slice(&server_key);
        let mut sorts_before_server = 0;
        let mut sorts_after_server = 0;

        for index in 0..8 {
            let (plan, plan_commitment, requests) = build_refresh_swap_authorizations(
                &config,
                &adapter,
                server_pubkey,
                FederationBarkVtxoLocator::vtxo_custody(index),
                FederationBarkVtxoLocator::vtxo_custody(index + 8),
                1,
                1,
            );
            for typed in requests {
                let validated = validate_bark_signing_transcript(
                    &plan,
                    plan_commitment,
                    plan.attempt,
                    None,
                    &adapter,
                    server_pubkey,
                    &typed,
                )
                .expect("honest refresh signature request");
                let user_key = adapter
                    .derive(BarkKeyLocator::vtxo(typed.reference.locator.index))
                    .expect("user key")
                    .public_key()
                    .serialize();
                if user_key < server_key {
                    sorts_before_server += 1;
                } else {
                    sorts_after_server += 1;
                }
                let transcript = cdk_frost::VirtualMusigTranscript::new(
                    cdk_frost::SigningSessionId::from_bytes([0x44; 32]).expect("session"),
                    [user_key, server_key],
                    user_key,
                    nonce,
                    nonce,
                    validated.message,
                    validated.musig_xonly_tweak,
                )
                .expect("signing transcript");
                assert_eq!(
                    validated.musig_outer_keys.as_ref(),
                    Some(transcript.outer_pubkeys()),
                    "participants must accept the transcript the coordinator signs"
                );
            }
        }
        assert!(sorts_before_server > 0 && sorts_after_server > 0);
    }

    #[test]
    fn refresh_retry_signs_only_the_round_of_its_recorded_attempt() {
        let server_pubkey = SecretKey::from_slice(&[0x11; 32])
            .expect("server key")
            .public_key(&Secp256k1::new());
        let (config, adapter) = test_adapter_and_config(server_pubkey);
        let validate = |round_attempt, signing_attempt, resumed_round_attempt| {
            let (plan, plan_commitment, requests) = build_refresh_swap_authorizations(
                &config,
                &adapter,
                server_pubkey,
                FederationBarkVtxoLocator::vtxo_custody(0),
                FederationBarkVtxoLocator::vtxo_custody(1),
                round_attempt,
                signing_attempt,
            );
            requests.map(|typed| {
                validate_bark_signing_transcript(
                    &plan,
                    plan_commitment,
                    signing_attempt,
                    resumed_round_attempt,
                    &adapter,
                    server_pubkey,
                    &typed,
                )
                .is_ok()
            })
        };

        // Bark keeps the round under the attempt that joined it. A retry that
        // records that attempt finishes the leaf and forfeit in its session.
        assert_eq!(validate(1, 2, Some(1)), [true, true]);
        assert_eq!(validate(1, 3, Some(1)), [true, true]);
        assert_eq!(validate(2, 3, Some(2)), [true, true]);
        // A retry without a recorded round signs only a round of its own.
        assert_eq!(validate(2, 2, None), [true, true]);
        assert_eq!(validate(1, 2, None), [false, false]);
        // Rounds of any attempt other than the recorded one stay invalid.
        assert_eq!(validate(2, 3, Some(1)), [false, false]);
        assert_eq!(validate(1, 3, Some(2)), [false, false]);
        assert_eq!(validate(3, 3, Some(2)), [false, false]);
        // A recorded round must be an earlier attempt of the plan.
        assert_eq!(validate(2, 2, Some(2)), [false, false]);
        assert_eq!(validate(0, 2, Some(0)), [false, false]);
    }

    #[test]
    fn lightning_send_retry_attempt_accepts_plan_custody_session_on_attempt_advance() {
        let server_pubkey = SecretKey::from_slice(&[0x11; 32])
            .expect("sk")
            .public_key(&Secp256k1::new());
        let (config, adapter) = test_adapter_and_config(server_pubkey);
        let loc0 = FederationBarkVtxoLocator::vtxo_custody(0);
        let key0 = adapter
            .derive(BarkKeyLocator::vtxo(loc0.index))
            .expect("k0")
            .public_key();
        let vtxo0 = test_vtxo(key0, server_pubkey, 10_000, 0x05);
        let payment_hash = FederationBarkDigest::from_bytes([0x88; 32]).expect("ph");
        let (plan, plan_commitment) = build_lightning_send_plan(
            std::slice::from_ref(&vtxo0),
            &[loc0],
            8_000,
            1_000,
            1_500,
            payment_hash,
        );
        let htlc_key = adapter
            .derive(BarkKeyLocator::vtxo(plan.outputs[0].locator.index))
            .expect("hk")
            .public_key();
        let bark_ph = bark::ark::lightning::PaymentHash::from(payment_hash.to_bytes());
        let destinations = vec![
            ArkoorDestination {
                total_amount: BtcAmount::from_sat(9_000),
                policy: VtxoPolicy::new_server_htlc_send(htlc_key, bark_ph, 1_500),
            },
            ArkoorDestination {
                total_amount: BtcAmount::from_sat(1_000),
                policy: VtxoPolicy::new_pubkey(htlc_key),
            },
        ];
        let builder =
            ArkoorPackageBuilder::new_with_checkpoints([vtxo0.clone()], destinations).expect("b");
        let part = &builder.builders[0];
        let intents = &builder.signing_intents()[0];
        let mut inner_auth = plan_commitment.to_bytes().to_vec();
        inner_auth.extend_from_slice(LIGHTNING_SEND_DOMAIN);
        inner_auth.extend_from_slice(&payment_hash.to_bytes());
        inner_auth.extend_from_slice(&u64::from(plan.external_amount).to_be_bytes());
        inner_auth.extend_from_slice(&u64::from(plan.fee_amount).to_be_bytes());
        for input in &plan.inputs {
            inner_auth.extend_from_slice(&input.vtxo_id.to_bytes());
        }
        inner_auth.extend_from_slice(&vtxo0.serialize());
        for unsigned in part.build_unsigned_vtxos() {
            inner_auth.extend_from_slice(&unsigned.serialize());
        }
        for intent in intents {
            inner_auth.extend_from_slice(&intent.sighash);
            inner_auth.extend_from_slice(&intent.xonly_tweak);
        }

        // Bark checkpoints `send.custody_session` at `plan.attempt` (1) during
        // `apply_lightning_send`, and reuses that checkpoint during retry attempt 2.
        let plan_session_ctx =
            CustodySessionContext::new(plan.action_id.to_bytes(), plan.attempt).expect("ctx");
        let retry_attempt = 2_u32;

        // Attestation (FROST) under SigningAttemptAdvanced(attempt = 2).
        let outputs = part.all_outputs().collect::<Vec<_>>();
        let attest_msg = ArkoorCosignAttestation::sighash(vtxo0.id(), &outputs);
        let attest_session = plan_session_ctx.derive_session_id(1, 0, 0, &inner_auth);
        let attest_transcript =
            build_schnorr_transcript(&inner_auth, attest_session, loc0.index, attest_msg, 6);
        let mut attest_typed = build_bark_auth(
            &config,
            &adapter,
            &plan,
            plan_commitment,
            FederationBarkSemanticPhase::SigningAttemptAdvanced,
            FederationBarkCustodyProtocol::Frost,
            loc0,
            attest_msg,
            attest_transcript,
        );
        attest_typed.reference.attempt = retry_attempt;
        validate_bark_signing_transcript(
            &plan,
            plan_commitment,
            retry_attempt,
            None,
            &adapter,
            server_pubkey,
            &attest_typed,
        )
        .expect("LightningSend attestation retry at attempt 2 must be accepted");

        // MuSig2 intent under SigningAttemptAdvanced(attempt = 2).
        let intent = &intents[0];
        let musig_session = plan_session_ctx.derive_session_id(2, 0, 0, &inner_auth);
        let musig_transcript = build_musig2_transcript(
            &inner_auth,
            musig_session,
            loc0.index,
            intent.sighash,
            6,
            key0,
            server_pubkey,
            Some(intent.xonly_tweak),
        );
        let mut musig_typed = build_bark_auth(
            &config,
            &adapter,
            &plan,
            plan_commitment,
            FederationBarkSemanticPhase::SigningAttemptAdvanced,
            FederationBarkCustodyProtocol::Musig2,
            loc0,
            intent.sighash,
            musig_transcript,
        );
        musig_typed.reference.attempt = retry_attempt;
        validate_bark_signing_transcript(
            &plan,
            plan_commitment,
            retry_attempt,
            None,
            &adapter,
            server_pubkey,
            &musig_typed,
        )
        .expect("LightningSend MuSig2 retry at attempt 2 must be accepted");

        // Unrelated attempt (e.g. attempt 3 when authorization_attempt is 2) must still fail.
        let wrong_ctx = CustodySessionContext::new(plan.action_id.to_bytes(), 3).expect("ctx3");
        let wrong_session = wrong_ctx.derive_session_id(2, 0, 0, &inner_auth);
        let wrong_transcript = build_musig2_transcript(
            &inner_auth,
            wrong_session,
            loc0.index,
            intent.sighash,
            6,
            key0,
            server_pubkey,
            Some(intent.xonly_tweak),
        );
        let mut wrong_typed = build_bark_auth(
            &config,
            &adapter,
            &plan,
            plan_commitment,
            FederationBarkSemanticPhase::SigningAttemptAdvanced,
            FederationBarkCustodyProtocol::Musig2,
            loc0,
            intent.sighash,
            wrong_transcript,
        );
        wrong_typed.reference.attempt = retry_attempt;
        assert!(
            validate_bark_signing_transcript(
                &plan,
                plan_commitment,
                retry_attempt,
                None,
                &adapter,
                server_pubkey,
                &wrong_typed,
            )
            .is_err(),
            "unrelated attempt session ID must still be rejected"
        );
    }

    #[test]
    fn emergency_exit_retry_requires_advanced_custody_attempt() {
        let server_pubkey = SecretKey::from_slice(&[0x11; 32])
            .expect("sk")
            .public_key(&Secp256k1::new());
        let (config, adapter) = test_adapter_and_config(server_pubkey);
        let loc0 = FederationBarkVtxoLocator::vtxo_custody(0);
        let key0 = adapter
            .derive(BarkKeyLocator::vtxo(loc0.index))
            .expect("k0")
            .public_key();
        let vtxo0 = test_vtxo(key0, server_pubkey, 50_000, 0x39);
        let dest_script = ScriptBuf::new_p2tr_tweaked(
            bitcoin::key::TweakedPublicKey::dangerous_assume_tweaked(key0.x_only_public_key().0),
        );
        let (plan, plan_commitment) = build_exit_plan(&[vtxo0], &[loc0], dest_script);
        let model =
            EmergencyExitDrainModel::from_plan(&plan, &adapter, server_pubkey).expect("model");
        let tip_height = 850_u32;
        let lock_time = absolute::LockTime::from_height(tip_height).expect("lock time");
        let output_value_sat = model
            .expected_pass2_output_sat(lock_time)
            .expect("pass2 output");
        let entry = &model.entries[0];
        let sighash = model
            .compute_input_sighash(0, lock_time, output_value_sat)
            .expect("sighash");
        let mut inner_auth = plan_commitment.to_bytes().to_vec();
        inner_auth.extend_from_slice(UNILATERAL_EXIT_DOMAIN);
        inner_auth.extend_from_slice(&entry.vtxo.id().to_bytes());
        inner_auth.extend_from_slice(&entry.vtxo.amount().to_sat().to_be_bytes());
        inner_auth.extend_from_slice(&entry.clause.pubkey().serialize());
        inner_auth.extend_from_slice(entry.clause.tapscript().as_bytes());
        inner_auth.extend_from_slice(&entry.clause.control_block(&entry.vtxo).serialize());
        inner_auth.extend_from_slice(&sighash);

        let drain_params = EmergencyExitDrainParams {
            lock_time_height: tip_height,
            output_value_sat,
        };
        let retry_attempt = 2_u32;

        // Stale attempt-1 session ID must be rejected when authorization_attempt is 2.
        let stale_ctx =
            CustodySessionContext::new(plan.action_id.to_bytes(), plan.attempt).expect("ctx1");
        let stale_session = stale_ctx.derive_session_id(30, 0, 0, &inner_auth);
        let stale_transcript = build_schnorr_exit_transcript(
            &inner_auth,
            stale_session,
            entry.input.locator.index,
            sighash,
            9,
            drain_params,
        );
        let mut stale_typed = build_bark_auth(
            &config,
            &adapter,
            &plan,
            plan_commitment,
            FederationBarkSemanticPhase::SigningAttemptAdvanced,
            FederationBarkCustodyProtocol::Frost,
            entry.input.locator,
            sighash,
            stale_transcript,
        );
        stale_typed.reference.attempt = retry_attempt;
        assert!(
            validate_bark_signing_transcript(
                &plan,
                plan_commitment,
                retry_attempt,
                None,
                &adapter,
                server_pubkey,
                &stale_typed,
            )
            .is_err(),
            "stale attempt-1 session ID must be rejected for EmergencyExit retry"
        );

        // Propagated attempt-2 session ID succeeds cleanly.
        let retry_ctx =
            CustodySessionContext::new(plan.action_id.to_bytes(), retry_attempt).expect("ctx2");
        let retry_session = retry_ctx.derive_session_id(30, 0, 0, &inner_auth);
        let retry_transcript = build_schnorr_exit_transcript(
            &inner_auth,
            retry_session,
            entry.input.locator.index,
            sighash,
            9,
            drain_params,
        );
        let mut retry_typed = build_bark_auth(
            &config,
            &adapter,
            &plan,
            plan_commitment,
            FederationBarkSemanticPhase::SigningAttemptAdvanced,
            FederationBarkCustodyProtocol::Frost,
            entry.input.locator,
            sighash,
            retry_transcript,
        );
        retry_typed.reference.attempt = retry_attempt;
        validate_bark_signing_transcript(
            &plan,
            plan_commitment,
            retry_attempt,
            None,
            &adapter,
            server_pubkey,
            &retry_typed,
        )
        .expect("propagated attempt-2 session ID must succeed for EmergencyExit retry");
    }
}
