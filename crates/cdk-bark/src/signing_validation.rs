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
use bark::ark::vtxo::{Full, Vtxo};
use bark::ark::{ProtocolEncoding, SignedVtxoRequest, VtxoRequest};
use bark::custody::{CustodySessionContext, CustodySessionId, VtxoSigningOperation};
use bitcoin::consensus::Decodable;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::PublicKey;
use bitcoin::Transaction;
use cdk_common::federation::FederationError;
use cdk_federation_bark::{
    FederationBarkActionKind, FederationBarkActionPlan, FederationBarkCustodyProtocol,
    FederationBarkDigest, FederationBarkFrostAuthorization, FederationBarkVtxoId,
};
use cdk_frost_bark::{BarkKeyLocator, FrostBark};

const SCHNORR_REQUEST_TAG: &[u8] = b"cdk/bark/schnorr-request/v1";
const MUSIG2_REQUEST_TAG: &[u8] = b"cdk/bark/musig2-request/v1";
const LIGHTNING_SEND_DOMAIN: &[u8] = b"bark/lightning-send-authorization/v1";
const LIGHTNING_REVOCATION_DOMAIN: &[u8] = b"bark/lightning-revocation-authorization/v1";
const ROUND_ATTEMPT_DOMAIN: &[u8] = b"bark/round-attempt-authorization/v1";
const DELEGATED_ROUND_DOMAIN: &[u8] = b"bark/delegated-round-authorization/v1";
const ROUND_LEAF_DOMAIN: &[u8] = b"bark/round-leaf-authorization/v1";
const ROUND_FORFEIT_DOMAIN: &[u8] = b"bark/round-forfeit-authorization/v1";
const UNILATERAL_EXIT_DOMAIN: &[u8] = b"bark/unilateral-exit-authorization/v1";

/// Fixed byte length of `schnorr_request_transcript`'s structured trailer:
/// `len(27) + tag(27) + len(32) + session(32) + len(4) + locator(4) + len(32) + msg(32) + op(1)`.
const SCHNORR_TRAILER_LEN: usize = 4 + 27 + 4 + 32 + 4 + 4 + 4 + 32 + 1;
/// Fixed byte length of a 2-key `musig_request_transcript` trailer without tweak:
/// `len(26) + tag(26) + len(32) + session(32) + len(4) + locator(4) + len(32) + msg(32) + op(1) + 2*(len(33)+33) + tweak_flag(1)`.
const MUSIG2_TRAILER_NO_TWEAK_LEN: usize = 4 + 26 + 4 + 32 + 4 + 4 + 4 + 32 + 1 + 2 * (4 + 33) + 1;
/// Fixed byte length of a 2-key `musig_request_transcript` trailer with tweak.
const MUSIG2_TRAILER_WITH_TWEAK_LEN: usize = MUSIG2_TRAILER_NO_TWEAK_LEN + 4 + 32;

/// Validated cryptographic parameters extracted from a Bark custody transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedBarkSigningTranscript {
    /// Expected `[user_pubkey, server_pubkey]` outer keys for virtual MuSig2.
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
}

/// Independently parse `typed.request_transcript`, bind it to `plan`, and
/// cryptographically re-derive `typed.message` (and MuSig2 outer keys/tweak).
pub fn validate_bark_signing_transcript(
    plan: &FederationBarkActionPlan,
    plan_commitment: FederationBarkDigest,
    attempt: u32,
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
            Some([derived_key.serialize(), server_pubkey.serialize()])
        }
        FederationBarkCustodyProtocol::ThresholdDh => {
            return Err(invalid(
                "Bark action plans do not authorize threshold-DH custody",
            ));
        }
    };

    let session_ctx = CustodySessionContext::new(plan.action_id.to_bytes(), attempt)
        .map_err(|_| invalid("Bark custody session context is invalid"))?;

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
            if transcript.len() < SCHNORR_TRAILER_LEN {
                return Err(invalid("Bark Schnorr request transcript is truncated"));
            }
            let split = transcript.len() - SCHNORR_TRAILER_LEN;
            let (inner, tail) = transcript.split_at(split);
            let mut cursor = tail;
            let tag = read_len_prefixed(&mut cursor)?;
            if tag != SCHNORR_REQUEST_TAG {
                return Err(invalid("Bark Schnorr request transcript tag is invalid"));
            }
            let session_bytes = read_len_prefixed_array::<32>(&mut cursor)?;
            let locator_bytes = read_len_prefixed_array::<4>(&mut cursor)?;
            let message = read_len_prefixed_array::<32>(&mut cursor)?;
            let op_byte = read_u8(&mut cursor)?;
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
                },
            ))
        }
        FederationBarkCustodyProtocol::Musig2 => {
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
        typed,
        inner_auth,
        trailer,
        session_ctx,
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
        typed,
        inner_auth,
        trailer,
        session_ctx,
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
    let revocation_locator = plan
        .revocation_locator
        .ok_or_else(|| invalid("accepted Bark send revocation locator is missing"))?;
    let revocation_key = adapter
        .derive(BarkKeyLocator::vtxo(revocation_locator.index))
        .map_err(|_| invalid("Bark send revocation key derivation failed"))?
        .public_key();
    let mut allowed_change_keys = Vec::with_capacity(plan.outputs.len());
    for output in &plan.outputs {
        let key = adapter
            .derive(BarkKeyLocator::vtxo(output.locator.index))
            .map_err(|_| invalid("Bark send change key derivation failed"))?
            .public_key();
        allowed_change_keys.push((key, u64::from(output.amount)));
    }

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

    // Parse 1..=3 unsigned output VTXOs created for this part (HTLC send + optional change).
    let max_htlc_total = u64::from(plan.external_amount)
        .checked_add(u64::from(plan.fee_amount))
        .ok_or_else(|| invalid("Bark send HTLC amount overflow"))?;
    let mut destinations = Vec::new();
    let mut htlc_sum: u64 = 0;
    let mut total_out: u64 = 0;
    let max_part_outputs = plan.outputs.len().saturating_add(1);
    for _ in 0..max_part_outputs {
        let pos = cursor.position();
        match Vtxo::<Full>::decode(&mut cursor) {
            Ok(unsigned) => {
                let amount_sat = unsigned.amount().to_sat();
                match unsigned.policy() {
                    VtxoPolicy::ServerHtlcSend(policy)
                        if policy.user_pubkey == revocation_key
                            && policy.payment_hash.to_byte_array() == payment_hash.to_bytes() =>
                    {
                        htlc_sum = htlc_sum
                            .checked_add(amount_sat)
                            .ok_or_else(|| invalid("Bark send HTLC sum overflow"))?;
                    }
                    VtxoPolicy::ServerHtlcSend_v0(policy)
                        if policy.user_pubkey == revocation_key
                            && policy.payment_hash.to_byte_array() == payment_hash.to_bytes() =>
                    {
                        htlc_sum = htlc_sum
                            .checked_add(amount_sat)
                            .ok_or_else(|| invalid("Bark send HTLC sum overflow"))?;
                    }
                    VtxoPolicy::Pubkey(policy)
                        if allowed_change_keys.iter().any(|(key, max_amt)| {
                            *key == policy.user_pubkey && amount_sat <= *max_amt
                        }) => {}
                    _ => {
                        return Err(invalid(
                            "Bark Lightning send output VTXO pays an unauthorized policy or key",
                        ));
                    }
                }
                total_out = total_out
                    .checked_add(amount_sat)
                    .ok_or_else(|| invalid("Bark send output sum overflow"))?;
                destinations.push(ArkoorDestination {
                    total_amount: unsigned.amount(),
                    policy: unsigned.policy().clone(),
                });
                if total_out == input_vtxo.amount().to_sat() {
                    break;
                }
            }
            Err(_) => {
                cursor.set_position(pos);
                break;
            }
        }
    }
    if destinations.is_empty()
        || total_out != input_vtxo.amount().to_sat()
        || htlc_sum > max_htlc_total
    {
        return Err(invalid(
            "Bark Lightning send outputs do not conserve input value within plan bounds",
        ));
    }

    let builder = ArkoorPackageBuilder::new_with_checkpoints([input_vtxo.clone()], destinations)
        .map_err(|_| invalid("Bark Lightning send Arkoor reconstruction failed"))?;

    validate_reconstructed_arkoor_part(
        &prefix,
        &input_vtxo,
        &builder,
        plan.inputs.len(),
        typed,
        inner_auth,
        trailer,
        session_ctx,
    )
}

#[allow(clippy::too_many_arguments)]
fn validate_reconstructed_arkoor_part(
    prefix: &[u8],
    input_vtxo: &Vtxo<Full>,
    builder: &ArkoorPackageBuilder<bark::ark::arkoor::state::Initial>,
    part_count: usize,
    typed: &FederationBarkFrostAuthorization,
    inner_auth: &[u8],
    trailer: &ParsedTrailer,
    session_ctx: CustodySessionContext,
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

    match typed.reference.protocol {
        FederationBarkCustodyProtocol::Frost => {
            let outputs = part.all_outputs().collect::<Vec<_>>();
            let expected_message = ArkoorCosignAttestation::sighash(input_vtxo.id(), &outputs);
            if typed.message != expected_message {
                return Err(invalid(
                    "Bark Arkoor attestation message differs from reconstructed sighash",
                ));
            }
            let session_matches = (0..part_count).any(|part_index| {
                u32::try_from(part_index).is_ok_and(|idx| {
                    session_ctx.derive_session_id(1, idx, 0, inner_auth) == trailer.session_id
                })
            });
            if !session_matches {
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
            let session_matches = (0..part_count).any(|part_index| {
                u32::try_from(part_index).is_ok_and(|idx| {
                    session_ctx.derive_session_id(2, idx, item_index, inner_auth)
                        == trailer.session_id
                })
            });
            if !session_matches {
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
        if vtxo.user_pubkey() != output_key
            || vtxo.user_pubkey() != derived_key
            || vtxo.server_pubkey() != server_pubkey
            || vtxo.amount().to_sat() != expected_output_amount
            || *vtxo.policy() != expected_output_policy
        {
            return Err(invalid(
                "Bark round leaf VTXO differs from accepted refresh output",
            ));
        }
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

fn validate_emergency_exit(
    plan: &FederationBarkActionPlan,
    plan_commitment: FederationBarkDigest,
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
    let matches_input = plan.inputs.iter().any(|input| {
        input.vtxo_id == vtxo_id
            && input.locator == typed.reference.locator
            && u64::from(input.amount) == amount_sat
    });
    if !matches_input
        || pubkey != derived_key
        || sighash != typed.message
        || script_and_cb.len() < 33
        || !script_and_cb
            .windows(32)
            .any(|window| window == derived_key.x_only_public_key().0.serialize())
    {
        return Err(invalid(
            "Bark emergency exit transcript differs from accepted exit input",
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
