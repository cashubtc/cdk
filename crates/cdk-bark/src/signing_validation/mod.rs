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
use bark::custody::{CustodySessionContext, VtxoSigningOperation};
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
    FederationBarkActionKind, FederationBarkActionPlan, FederationBarkActionPlanPayload,
    FederationBarkArtifactKind, FederationBarkCustodyProtocol, FederationBarkDigest,
    FederationBarkExitRequest, FederationBarkFrostAuthorization, FederationBarkVtxoId,
    FederationBarkVtxoInput,
};
use cdk_frost::bark::{BarkKeyLocator, FrostBark};

#[cfg(test)]
mod tests;
mod transcript;

#[cfg(test)]
use self::transcript::parse_operation_tag;
use self::transcript::read_fixed;
pub(crate) use self::transcript::{
    CustodyRequestTranscript, CustodyTranscriptPayload, EmergencyExitDrainParams,
};

const LIGHTNING_SEND_DOMAIN: &[u8] = b"bark/lightning-send-authorization/v1";
const LIGHTNING_REVOCATION_DOMAIN: &[u8] = b"bark/lightning-revocation-authorization/v1";
const ROUND_ATTEMPT_DOMAIN: &[u8] = b"bark/round-attempt-authorization/v1";
const DELEGATED_ROUND_DOMAIN: &[u8] = b"bark/delegated-round-authorization/v1";
pub(crate) const ROUND_LEAF_DOMAIN: &[u8] = b"bark/round-leaf-authorization/v1";
const ROUND_FORFEIT_DOMAIN: &[u8] = b"bark/round-forfeit-authorization/v1";
const UNILATERAL_EXIT_DOMAIN: &[u8] = b"bark/unilateral-exit-authorization/v1";
/// P2TR dust threshold in satoshis matching `bark::ark::bitcoin_ext::P2TR_DUST`.
const EMERGENCY_EXIT_P2TR_DUST_SAT: u64 = 330;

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

/// Shared read-only context passed to every per-action signing validator.
struct SigningValidationContext<'a> {
    plan: &'a FederationBarkActionPlan,
    plan_commitment: FederationBarkDigest,
    adapter: &'a FrostBark,
    server_pubkey: PublicKey,
    derived_key: PublicKey,
    typed: &'a FederationBarkFrostAuthorization,
    inner_auth: &'a [u8],
    trailer: &'a CustodyRequestTranscript,
    session_ctx: CustodySessionContext,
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
            .saturating_add(plan.outputs().len())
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
        CustodyRequestTranscript::decode(typed.reference.protocol, &typed.request_transcript)?;

    if trailer.locator_index != typed.reference.locator.index || trailer.message != typed.message {
        return Err(invalid(
            "Bark custody transcript trailer differs from authorization fields",
        ));
    }

    let musig_outer_keys = match typed.reference.protocol {
        FederationBarkCustodyProtocol::Frost => None,
        FederationBarkCustodyProtocol::Musig2 => {
            let public_keys = trailer.public_keys();
            if public_keys.len() != 2
                || public_keys[0] != derived_key
                || public_keys[1] != server_pubkey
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
            if plan.kind() == FederationBarkActionKind::Refresh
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

    if trailer.exit_drain_params().is_some()
        && plan.kind() != FederationBarkActionKind::EmergencyExit
    {
        return Err(invalid(
            "Bark non-exit action may not carry emergency exit drain parameters",
        ));
    }
    if trailer.forfeit_leaf().is_some()
        && (plan.kind() != FederationBarkActionKind::Refresh
            || trailer.operation != VtxoSigningOperation::Forfeit)
    {
        return Err(invalid(
            "Bark non-forfeit action may not carry round-forfeit leaf evidence",
        ));
    }

    let ctx = SigningValidationContext {
        plan,
        plan_commitment,
        adapter,
        server_pubkey,
        derived_key,
        typed,
        inner_auth,
        trailer: &trailer,
        session_ctx,
    };

    match plan.kind() {
        FederationBarkActionKind::IncomingClaim => ctx.validate_htlc_arkoor_spend(true)?,
        FederationBarkActionKind::FailedSendRevocation => ctx.validate_htlc_arkoor_spend(false)?,
        FederationBarkActionKind::LightningSend => ctx.validate_lightning_send()?,
        FederationBarkActionKind::Refresh => ctx.validate_refresh()?,
        FederationBarkActionKind::EmergencyExit => ctx.validate_emergency_exit()?,
    }

    Ok(ValidatedBarkSigningTranscript {
        musig_outer_keys,
        musig_xonly_tweak: trailer.xonly_tweak(),
        message: typed.message,
    })
}

impl SigningValidationContext<'_> {
    /// Unified validation for HTLC-to-pubkey Arkoor spends (`IncomingClaim` and
    /// `FailedSendRevocation`).
    fn validate_htlc_arkoor_spend(&self, is_incoming_claim: bool) -> Result<(), FederationError> {
        let expected_op = if is_incoming_claim {
            VtxoSigningOperation::LightningReceive
        } else {
            VtxoSigningOperation::LightningSend
        };
        if self.trailer.operation != expected_op {
            return Err(invalid(if is_incoming_claim {
                "Bark incoming claim uses an unauthorized signing operation"
            } else {
                "Bark failed-send revocation uses an unauthorized signing operation"
            }));
        }
        let payment_hash = self.plan.payment_hash().ok_or_else(|| {
            invalid(if is_incoming_claim {
                "accepted Bark claim payment hash is missing"
            } else {
                "accepted Bark revocation payment hash is missing"
            })
        })?;
        let output = self.plan.output().ok_or_else(|| {
            invalid(if is_incoming_claim {
                "accepted Bark claim output count is invalid"
            } else {
                "accepted Bark revocation output count is invalid"
            })
        })?;

        let mut prefix = self.plan_commitment.to_bytes().to_vec();
        if !is_incoming_claim {
            prefix.extend_from_slice(LIGHTNING_REVOCATION_DOMAIN);
            prefix.extend_from_slice(&payment_hash.to_bytes());
            for input in &self.plan.inputs {
                prefix.extend_from_slice(&input.vtxo_id.to_bytes());
            }
        }
        let rest = self
            .inner_auth
            .strip_prefix(prefix.as_slice())
            .ok_or_else(|| {
                invalid(if is_incoming_claim {
                    "Bark claim transcript omits accepted plan commitment"
                } else {
                    "Bark revocation transcript differs from accepted prefix"
                })
            })?;
        let mut cursor = Cursor::new(rest);
        let input_vtxo = Vtxo::<Full>::decode(&mut cursor).map_err(|_| {
            invalid(if is_incoming_claim {
                "Bark claim transcript input VTXO is invalid"
            } else {
                "Bark revocation transcript input VTXO is invalid"
            })
        })?;
        self.validate_plan_input_vtxo(&input_vtxo)?;

        let htlc_hash = match (is_incoming_claim, input_vtxo.policy()) {
            (true, VtxoPolicy::ServerHtlcRecv(policy)) => Some(policy.payment_hash.to_byte_array()),
            (true, VtxoPolicy::ServerHtlcRecv_v0(policy)) => {
                Some(policy.payment_hash.to_byte_array())
            }
            (false, VtxoPolicy::ServerHtlcSend(policy)) => {
                Some(policy.payment_hash.to_byte_array())
            }
            (false, VtxoPolicy::ServerHtlcSend_v0(policy)) => {
                Some(policy.payment_hash.to_byte_array())
            }
            _ => None,
        };
        if htlc_hash != Some(payment_hash.to_bytes()) {
            return Err(invalid(if is_incoming_claim {
                "Bark claim input VTXO does not match accepted HTLC payment hash"
            } else {
                "Bark revocation input VTXO does not match accepted HTLC payment hash"
            }));
        }

        let output_key = self
            .adapter
            .derive(BarkKeyLocator::vtxo(output.locator.index))
            .map_err(|_| {
                invalid(if is_incoming_claim {
                    "Bark claim output key derivation failed"
                } else {
                    "Bark revocation output key derivation failed"
                })
            })?
            .public_key();
        let builder = ArkoorPackageBuilder::new_claim_all_with_checkpoints(
            [input_vtxo.clone()],
            VtxoPolicy::new_pubkey(output_key),
        )
        .map_err(|_| {
            invalid(if is_incoming_claim {
                "Bark claim Arkoor reconstruction failed"
            } else {
                "Bark revocation Arkoor reconstruction failed"
            })
        })?;

        self.validate_reconstructed_arkoor_part(&prefix, &input_vtxo, &builder, None, None)
    }

    fn validate_lightning_send(&self) -> Result<(), FederationError> {
        if self.trailer.operation != VtxoSigningOperation::LightningSend {
            return Err(invalid(
                "Bark Lightning send uses an unauthorized signing operation",
            ));
        }
        let FederationBarkActionPlanPayload::LightningSend {
            payment_hash,
            output,
            external_amount,
            fee_amount,
            ..
        } = &self.plan.payload
        else {
            return Err(invalid("accepted Bark send plan payload is invalid"));
        };
        let expected_htlc_expiry = u32::try_from(self.plan.expires_at)
            .map_err(|_| invalid("accepted Bark send HTLC expiry exceeds u32"))?;
        // Bark uses `output.locator` as `htlc_key` for both the ServerHtlcSend
        // policy and any Pubkey change output (`bark::actions::lightning::pay`).
        let htlc_key = self
            .adapter
            .derive(BarkKeyLocator::vtxo(output.locator.index))
            .map_err(|_| invalid("Bark send HTLC key derivation failed"))?
            .public_key();

        let mut prefix = self.plan_commitment.to_bytes().to_vec();
        prefix.extend_from_slice(LIGHTNING_SEND_DOMAIN);
        prefix.extend_from_slice(&payment_hash.to_bytes());
        prefix.extend_from_slice(&u64::from(*external_amount).to_be_bytes());
        prefix.extend_from_slice(&u64::from(*fee_amount).to_be_bytes());
        for input in &self.plan.inputs {
            prefix.extend_from_slice(&input.vtxo_id.to_bytes());
        }
        let rest = self
            .inner_auth
            .strip_prefix(prefix.as_slice())
            .ok_or_else(|| {
                invalid("Bark Lightning send transcript differs from accepted prefix")
            })?;
        let mut cursor = Cursor::new(rest);
        let input_vtxo = Vtxo::<Full>::decode(&mut cursor)
            .map_err(|_| invalid("Bark Lightning send transcript input VTXO is invalid"))?;
        self.validate_plan_input_vtxo(&input_vtxo)?;

        // Deterministically compute the exact `(htlc_sat, change_sat)` split allocated to
        // this input across `plan.inputs` in canonical order, matching
        // `ArkoorPackageBuilder::allocate_outputs_to_inputs`.
        let total_htlc_sat = u64::from(*external_amount)
            .checked_add(u64::from(*fee_amount))
            .ok_or_else(|| invalid("Bark send HTLC amount overflow"))?;
        let target_vtxo_id = FederationBarkVtxoId::from_bytes(input_vtxo.id().to_bytes())
            .map_err(|_| invalid("Bark send input VTXO id is invalid"))?;
        let mut htlc_remaining = total_htlc_sat;
        let mut target_split: Option<(usize, u64, u64)> = None;
        for (part_index, input) in self.plan.inputs.iter().enumerate() {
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

        let builder =
            ArkoorPackageBuilder::new_with_checkpoints([input_vtxo.clone()], destinations)
                .map_err(|_| invalid("Bark Lightning send Arkoor reconstruction failed"))?;

        // `bark::FederationWallet::apply_lightning_send` persists `send.custody_session`
        // at `plan.attempt` and `execute_lightning_send_htlcs` requires `send_matches_plan`
        // against that persisted session. The FROST signing session, nonces, signer set,
        // and authorization reference still strictly bind the active `attempt`.
        let plan_session_ctx =
            CustodySessionContext::new(self.plan.action_id.to_bytes(), self.plan.attempt)
                .map_err(|_| invalid("Bark custody session context is invalid"))?;
        self.validate_reconstructed_arkoor_part(
            &prefix,
            &input_vtxo,
            &builder,
            Some(target_part_index),
            Some(plan_session_ctx),
        )
    }

    fn validate_reconstructed_arkoor_part(
        &self,
        prefix: &[u8],
        input_vtxo: &Vtxo<Full>,
        builder: &ArkoorPackageBuilder<bark::ark::arkoor::state::Initial>,
        expected_part_index: Option<usize>,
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
        if self.inner_auth != expected_inner.as_slice() {
            return Err(invalid(
                "Bark Arkoor transcript differs from deterministic reconstruction",
            ));
        }

        let part_count = self.plan.inputs.len();
        let part_matches = |kind: u8, item_index: u32| -> bool {
            let matches_ctx = |ctx: CustodySessionContext| match expected_part_index {
                Some(part_index) => u32::try_from(part_index).is_ok_and(|idx| {
                    ctx.derive_session_id(kind, idx, item_index, self.inner_auth)
                        == self.trailer.session_id
                }),
                None => (0..part_count).any(|part_index| {
                    u32::try_from(part_index).is_ok_and(|idx| {
                        ctx.derive_session_id(kind, idx, item_index, self.inner_auth)
                            == self.trailer.session_id
                    })
                }),
            };
            matches_ctx(self.session_ctx) || fallback_session_ctx.is_some_and(matches_ctx)
        };

        match self.typed.reference.protocol {
            FederationBarkCustodyProtocol::Frost => {
                let outputs = part.all_outputs().collect::<Vec<_>>();
                let expected_message = ArkoorCosignAttestation::sighash(input_vtxo.id(), &outputs);
                if self.typed.message != expected_message {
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
                    intent.sighash == self.typed.message
                        && Some(intent.xonly_tweak) == self.trailer.xonly_tweak()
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

    fn decode_refresh_plan_inputs(
        &self,
        cursor: &mut Cursor<&[u8]>,
        invalid_vtxo_err: &'static str,
        mismatch_err: &'static str,
    ) -> Result<Vec<Vtxo<Full>>, FederationError> {
        let mut parsed_inputs = Vec::with_capacity(self.plan.inputs.len());
        for expected_input in &self.plan.inputs {
            let vtxo = Vtxo::<Full>::decode(cursor).map_err(|_| invalid(invalid_vtxo_err))?;
            let input_key = self
                .adapter
                .derive(BarkKeyLocator::vtxo(expected_input.locator.index))
                .map_err(|_| invalid("Bark refresh input key derivation failed"))?
                .public_key();
            if FederationBarkVtxoId::from_bytes(vtxo.id().to_bytes())
                .map_err(|_| invalid("Bark refresh input VTXO id invalid"))?
                != expected_input.vtxo_id
                || vtxo.amount().to_sat() != u64::from(expected_input.amount)
                || vtxo.user_pubkey() != input_key
                || vtxo.server_pubkey() != self.server_pubkey
            {
                return Err(invalid(mismatch_err));
            }
            parsed_inputs.push(vtxo);
        }
        Ok(parsed_inputs)
    }

    fn validate_refresh(&self) -> Result<(), FederationError> {
        let output_spec = self
            .plan
            .output()
            .ok_or_else(|| invalid("accepted Bark refresh output count is invalid"))?;
        let output_key = self
            .adapter
            .derive(BarkKeyLocator::vtxo(output_spec.locator.index))
            .map_err(|_| invalid("Bark refresh output key derivation failed"))?
            .public_key();
        let expected_output_policy = VtxoPolicy::new_pubkey(output_key);
        let expected_output_amount = u64::from(output_spec.amount);

        let rest = self
            .inner_auth
            .strip_prefix(&self.plan_commitment.to_bytes())
            .ok_or_else(|| invalid("Bark refresh transcript omits accepted plan commitment"))?;

        if let Some(body) = rest.strip_prefix(ROUND_ATTEMPT_DOMAIN) {
            if self.typed.reference.protocol != FederationBarkCustodyProtocol::Frost
                || self.trailer.operation != VtxoSigningOperation::Round
            {
                return Err(invalid("Bark round attempt uses an unauthorized protocol"));
            }
            let mut slice = body;
            let challenge_bytes = read_fixed::<32>(&mut slice)?;
            let challenge = Challenge::new(challenge_bytes);
            let mut cursor = Cursor::new(slice);
            let parsed_inputs = self.decode_refresh_plan_inputs(
                &mut cursor,
                "Bark round attempt input VTXO is invalid",
                "Bark round attempt input VTXO differs from accepted plan",
            )?;
            let pos = usize::try_from(cursor.position())
                .map_err(|_| invalid("Bark round attempt cursor overflow"))?;
            let mut req_slice = &slice[pos..];
            let amount = u64::from_be_bytes(read_fixed::<8>(&mut req_slice)?);
            let policy_bytes = expected_output_policy.serialize();
            req_slice = req_slice
                .strip_prefix(policy_bytes.as_slice())
                .ok_or_else(|| {
                    invalid("Bark round attempt output policy differs from accepted plan")
                })?;
            let cosign_pk_bytes = read_fixed::<33>(&mut req_slice)?;
            let cosign_pubkey = PublicKey::from_slice(&cosign_pk_bytes)
                .map_err(|_| invalid("Bark round attempt cosign pubkey is invalid"))?;
            if amount != expected_output_amount || req_slice.is_empty() || req_slice.len() % 66 != 0
            {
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
            let matched = self.plan.inputs.iter().zip(&parsed_inputs).enumerate().any(
                |(input_index, (expected_input, vtxo))| {
                    expected_input.locator == self.typed.reference.locator
                        && RoundAttemptAttestation::sighash(challenge, vtxo.id(), &signed_reqs)
                            == self.typed.message
                        && u32::try_from(input_index).is_ok_and(|idx| {
                            self.session_ctx
                                .derive_session_id(20, idx, 0, self.inner_auth)
                                == self.trailer.session_id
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
            if self.typed.reference.protocol != FederationBarkCustodyProtocol::Frost
                || self.trailer.operation != VtxoSigningOperation::Round
            {
                return Err(invalid(
                    "Bark delegated round uses an unauthorized protocol",
                ));
            }
            let mut cursor = Cursor::new(body);
            let parsed_inputs = self.decode_refresh_plan_inputs(
                &mut cursor,
                "Bark delegated round input VTXO is invalid",
                "Bark delegated round input VTXO differs from accepted plan",
            )?;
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
            let matched = self.plan.inputs.iter().zip(&parsed_inputs).enumerate().any(
                |(input_index, (expected_input, vtxo))| {
                    expected_input.locator == self.typed.reference.locator
                        && DelegatedRoundParticipationAttestation::sighash(vtxo.id(), &outputs)
                            == self.typed.message
                        && u32::try_from(input_index).is_ok_and(|idx| {
                            self.session_ctx
                                .derive_session_id(23, idx, 0, self.inner_auth)
                                == self.trailer.session_id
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
            if self.typed.reference.protocol != FederationBarkCustodyProtocol::Musig2
                || self.trailer.operation != VtxoSigningOperation::Round
                || self.trailer.xonly_tweak().is_some()
                || self.typed.reference.locator != output_spec.locator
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
            if vtxo.user_pubkey() != self.derived_key {
                return Err(invalid(
                    "Bark round leaf VTXO differs from accepted refresh output",
                ));
            }
            self.validate_refresh_output_leaf(
                output_key,
                expected_output_amount,
                &expected_output_policy,
                None,
                &vtxo,
                &funding_tx,
            )?;
            let expected_message =
                ExternalLeafVtxoCosignContext::signing_message_for(&vtxo, &funding_tx);
            if self.typed.message != expected_message {
                return Err(invalid(
                    "Bark round leaf message differs from reconstructed sighash",
                ));
            }
            if self
                .session_ctx
                .derive_session_id(21, 0, 0, self.inner_auth)
                != self.trailer.session_id
            {
                return Err(invalid(
                    "Bark round leaf session identifier differs from accepted attempt",
                ));
            }
            return Ok(());
        }

        if let Some(body) = rest.strip_prefix(ROUND_FORFEIT_DOMAIN) {
            if self.typed.reference.protocol != FederationBarkCustodyProtocol::Musig2
                || self.trailer.operation != VtxoSigningOperation::Forfeit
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
            self.validate_plan_input_vtxo(&input_vtxo)?;

            let Some((leaf_vtxo_bytes, funding_tx_bytes)) = self.trailer.forfeit_leaf() else {
                return Err(invalid(
                    "Bark round forfeit transcript omits verified round output leaf evidence",
                ));
            };
            let output_vtxo = Vtxo::<Full>::deserialize(leaf_vtxo_bytes)
                .map_err(|_| invalid("Bark round forfeit output leaf VTXO is invalid"))?;
            if output_vtxo.serialize() != leaf_vtxo_bytes {
                return Err(invalid(
                    "Bark round forfeit output leaf VTXO encoding is not canonical",
                ));
            }
            let mut funding_cursor = Cursor::new(funding_tx_bytes);
            let funding_tx = Transaction::consensus_decode(&mut funding_cursor)
                .map_err(|_| invalid("Bark round forfeit funding transaction is invalid"))?;
            if usize::try_from(funding_cursor.position()).ok() != Some(funding_tx_bytes.len()) {
                return Err(invalid(
                    "Bark round forfeit funding transaction has trailing bytes",
                ));
            }
            self.validate_refresh_output_leaf(
                output_key,
                expected_output_amount,
                &expected_output_policy,
                Some(unlock_hash),
                &output_vtxo,
                &funding_tx,
            )?;

            // `hark_forfeit_sighash` is independent of the server nonce; construct a valid
            // dummy `PublicNonce` from the server pubkey to invoke `signing_intent`.
            let pk_bytes = self.server_pubkey.serialize();
            let mut dummy_nonce_bytes = [0u8; 66];
            dummy_nonce_bytes[..33].copy_from_slice(&pk_bytes);
            dummy_nonce_bytes[33..].copy_from_slice(&pk_bytes);
            let dummy_nonce = musig::PublicNonce::from_byte_array(&dummy_nonce_bytes)
                .map_err(|_| invalid("Bark forfeit nonce placeholder failed"))?;
            let intent =
                HashLockedForfeitBundle::signing_intent(&input_vtxo, unlock_hash, dummy_nonce);
            if self.typed.message != intent.sighash
                || self.trailer.xonly_tweak() != Some(intent.xonly_tweak)
            {
                return Err(invalid(
                    "Bark round forfeit message or tweak differs from reconstructed sighash",
                ));
            }
            let session_matches =
                self.plan
                    .inputs
                    .iter()
                    .enumerate()
                    .any(|(input_index, input)| {
                        input.locator == self.typed.reference.locator
                            && u32::try_from(input_index).is_ok_and(|idx| {
                                self.session_ctx
                                    .derive_session_id(22, idx, 0, self.inner_auth)
                                    == self.trailer.session_id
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

    fn validate_refresh_output_leaf(
        &self,
        output_key: PublicKey,
        expected_output_amount: u64,
        expected_output_policy: &VtxoPolicy,
        expected_unlock_hash: Option<UnlockHash>,
        vtxo: &Vtxo<Full>,
        funding_tx: &Transaction,
    ) -> Result<(), FederationError> {
        if vtxo.user_pubkey() != output_key
            || vtxo.server_pubkey() != self.server_pubkey
            || vtxo.amount().to_sat() != expected_output_amount
            || vtxo.policy() != expected_output_policy
        {
            return Err(invalid(
                "Bark round output leaf VTXO differs from accepted refresh output",
            ));
        }
        if let Ok(refresh_request) = self.plan.refresh_request() {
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

    fn validate_emergency_exit(&self) -> Result<(), FederationError> {
        if self.typed.reference.protocol != FederationBarkCustodyProtocol::Frost
            || self.trailer.operation != VtxoSigningOperation::UnilateralExit
        {
            return Err(invalid(
                "Bark emergency exit only authorizes unilateral-exit FROST signing",
            ));
        }
        let drain_params = self.trailer.exit_drain_params().ok_or_else(|| {
            invalid("Bark emergency exit transcript omits drain transaction parameters")
        })?;
        let model =
            EmergencyExitDrainModel::from_plan(self.plan, self.adapter, self.server_pubkey)?;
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

        let mut prefix = self.plan_commitment.to_bytes().to_vec();
        prefix.extend_from_slice(UNILATERAL_EXIT_DOMAIN);
        let mut slice = self
            .inner_auth
            .strip_prefix(prefix.as_slice())
            .ok_or_else(|| {
                invalid("Bark emergency exit transcript differs from accepted prefix")
            })?;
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

        if target_entry.input.locator != self.typed.reference.locator
            || u64::from(target_entry.input.amount) != amount_sat
            || pubkey != self.derived_key
            || target_entry.clause.pubkey() != self.derived_key
            || script_and_cb != expected_script_and_cb.as_slice()
            || sighash != expected_sighash
            || self.typed.message != expected_sighash
        {
            return Err(invalid(
                "Bark emergency exit transcript differs from reconstructed drain sighash",
            ));
        }
        if self
            .session_ctx
            .derive_session_id(30, 0, 0, self.inner_auth)
            != self.trailer.session_id
        {
            return Err(invalid(
                "Bark emergency exit session identifier differs from accepted attempt",
            ));
        }
        Ok(())
    }

    fn validate_plan_input_vtxo(&self, input_vtxo: &Vtxo<Full>) -> Result<(), FederationError> {
        let vtxo_id = FederationBarkVtxoId::from_bytes(input_vtxo.id().to_bytes())
            .map_err(|_| invalid("Bark input VTXO id is invalid"))?;
        let matches_plan = self.plan.inputs.iter().any(|input| {
            input.vtxo_id == vtxo_id
                && input.locator == self.typed.reference.locator
                && u64::from(input.amount) == input_vtxo.amount().to_sat()
        });
        if !matches_plan
            || input_vtxo.user_pubkey() != self.derived_key
            || input_vtxo.server_pubkey() != self.server_pubkey
        {
            return Err(invalid(
                "Bark input VTXO differs from accepted plan input or federation keys",
            ));
        }
        Ok(())
    }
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

fn invalid(reason: &'static str) -> FederationError {
    FederationError::FrostSigningInvalid { reason }
}
