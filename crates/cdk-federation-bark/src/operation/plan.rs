//! Side-effecting Bark action plans (send, claim, revocation, refresh, exit).

use bitcoin::hashes::Hash;
use bitcoin::Network;
use cdk_common::federation::canonical::canonical_json_bytes;
use cdk_common::federation::{
    FederationAllocatedAddressRef, FederationOperationId, MemberId, Result,
};
use cdk_common::Amount;
use lightning_invoice::Bolt11Invoice;
use serde::{Deserialize, Serialize};

use crate::FederationBarkEvidencePhase;

use super::{
    bounded_bark_artifact, checked_sum, ensure_count, ensure_members_sorted_unique, ensure_quote,
    ensure_strictly_sorted, ensure_version, federation_bark_exit_allocation_quote,
    federation_bark_receive_htlc_package_hash, invalid_bark, validate_artifacts,
    FederationBarkActionId, FederationBarkActionKind, FederationBarkArtifact,
    FederationBarkArtifactKind, FederationBarkCertifiedReceiveHtlcs, FederationBarkDigest,
    FederationBarkExternalId, FederationBarkObservationStatus, FederationBarkVtxoInput,
    FederationBarkVtxoLocator, FederationBarkVtxoOutput, FederationBarkVtxoState,
    BARK_EXIT_REQUEST_DOMAIN, BARK_REFRESH_REQUEST_DOMAIN, BARK_SEND_REQUEST_DOMAIN,
    FEDERATION_MAX_BARK_INVOICE_BYTES, FEDERATION_MAX_BARK_REFRESH_INPUTS,
    FEDERATION_MAX_BARK_REFRESH_INPUT_ARTIFACT_BYTES,
};

/// Kind-specific payload of a side-effecting [`FederationBarkActionPlan`].
///
/// Each variant carries only the fields meaningful for that action kind so
/// cross-kind optionals and contradictory combinations cannot be represented.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FederationBarkActionPlanPayload {
    /// Claim certified incoming Lightning HTLCs into one federation VTXO output.
    IncomingClaim {
        /// Cashu mint quote authorizing this receive claim.
        quote: String,
        /// Lightning payment hash bound to the receive quote.
        payment_hash: FederationBarkDigest,
        /// Exact destination allocation for the claimed VTXO.
        output: FederationBarkVtxoOutput,
        /// Certified HTLC evidence combined with the claim authorization.
        certified_receive_htlcs: Box<FederationBarkCertifiedReceiveHtlcs>,
    },
    /// Send an outgoing Lightning payment from reserved VTXOs.
    LightningSend {
        /// Cashu melt quote authorizing this outgoing payment.
        quote: String,
        /// Lightning payment hash of the target invoice.
        payment_hash: FederationBarkDigest,
        /// Exact HTLC/change key allocation.
        output: FederationBarkVtxoOutput,
        /// Exact revocation key allocation reserved for failed-send recovery.
        revocation_locator: FederationBarkVtxoLocator,
        /// Value leaving Bark custody as an external Lightning payment.
        external_amount: Amount,
        /// Exact planned fee.
        fee_amount: Amount,
        /// Maximum accepted fee under Cashu and Bark policy.
        fee_bound: Amount,
    },
    /// Recover pending-spend HTLCs after a failed outgoing Lightning payment.
    FailedSendRevocation {
        /// Cashu melt quote of the failed outgoing send.
        quote: String,
        /// Lightning payment hash of the failed send.
        payment_hash: FederationBarkDigest,
        /// Exact recovery output allocation (matching the send's revocation locator).
        output: FederationBarkVtxoOutput,
    },
    /// Refresh expiring spendable VTXOs through an Ark round.
    Refresh {
        /// Exact replacement output allocation.
        output: FederationBarkVtxoOutput,
        /// Exact planned refresh fee.
        fee_amount: Amount,
        /// Maximum accepted refresh fee under Bark policy.
        fee_bound: Amount,
    },
    /// Unilaterally exit expiring VTXOs into a Bark recovery on-chain address.
    EmergencyExit {
        /// Minimum net value that must arrive under Bark recovery custody.
        minimum_recovered: Amount,
        /// Maximum fee accepted for the final drain (also the budgeted fee).
        fee_bound: Amount,
    },
}

/// Exact side-effecting plan accepted before Bark or Ark execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkActionPlan {
    /// Nested operation format.
    pub version: u16,
    /// Stable economic action lineage.
    pub action_id: FederationBarkActionId,
    /// Member selected to execute the first attempt.
    pub actor: MemberId,
    /// Accepted predecessor operation or quote observation.
    pub predecessor_operation_id: FederationOperationId,
    /// Exact sorted input reservation set.
    pub inputs: Vec<FederationBarkVtxoInput>,
    /// Exact sorted canonical artifacts needed by the plan.
    pub artifacts: Vec<FederationBarkArtifact>,
    /// Stable accepted execution identity; never sent as a custom Ark field.
    pub external_id: FederationBarkExternalId,
    /// Initial deterministic signer set, sorted by member.
    pub signer_set: Vec<MemberId>,
    /// Initial accepted custody attempt.
    pub attempt: u32,
    /// Consensus-visible action expiry or chain-height bound.
    pub expires_at: u64,
    /// Kind-specific plan fields.
    pub payload: FederationBarkActionPlanPayload,
}

#[derive(Serialize)]
struct FederationBarkLightningSendRequestBinding<'a> {
    domain: &'static str,
    version: u16,
    action_id: FederationBarkActionId,
    quote: &'a str,
    actor: MemberId,
    predecessor_operation_id: FederationOperationId,
    payment_hash: FederationBarkDigest,
    inputs: &'a [FederationBarkVtxoInput],
    output_locator: FederationBarkVtxoLocator,
    output_amount: Amount,
    revocation_locator: FederationBarkVtxoLocator,
    external_amount: Amount,
    fee_amount: Amount,
    fee_bound: Amount,
    external_id: FederationBarkExternalId,
    signer_set: &'a [MemberId],
    attempt: u32,
    expires_at: u64,
}

/// Canonical round request bound by an accepted refresh plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkRefreshRequest {
    /// Domain separator for the canonical request.
    pub domain: String,
    /// Request schema version.
    pub version: u16,
    /// Stable maintenance action.
    pub action_id: FederationBarkActionId,
    /// Exact predecessor used for deterministic selection.
    pub predecessor_operation_id: FederationOperationId,
    /// Exact sorted refresh inputs.
    pub inputs: Vec<FederationBarkVtxoInput>,
    /// Consensus-allocated round output locator.
    pub output_locator: FederationBarkVtxoLocator,
    /// Exact replacement value.
    pub output_amount: Amount,
    /// Accepted refresh fee.
    pub fee: Amount,
    /// First height at which refresh execution is permitted.
    pub trigger_height: u32,
    /// Height at which the plan must escalate to emergency exit.
    pub emergency_height: u32,
    /// Earliest expiry among the exact inputs.
    pub minimum_expiry: u32,
    /// Stable Ark retry identifier.
    pub external_id: FederationBarkExternalId,
    /// Accepted signer attempt.
    pub attempt: u32,
}

/// Canonical emergency-exit request into an allocated Bark recovery script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkExitRequest {
    /// Domain separator for the canonical request.
    pub domain: String,
    /// Request schema version.
    pub version: u16,
    /// Stable recovery action.
    pub action_id: FederationBarkActionId,
    /// Exact predecessor used for deterministic selection.
    pub predecessor_operation_id: FederationOperationId,
    /// Exact sorted exit inputs.
    pub inputs: Vec<FederationBarkVtxoInput>,
    /// Consensus allocation owned by Bark's recovery application.
    pub destination: FederationAllocatedAddressRef,
    /// Exact destination script committed by the allocation.
    #[serde(with = "cdk_common::federation::hex_serde::bytes")]
    pub destination_script: Vec<u8>,
    /// Immutable Bitcoin network.
    pub network: Network,
    /// Exact fee rate used for the final drain, in sat/kwu.
    pub fee_rate_sat_per_kwu: u64,
    /// Maximum fee accepted for the final drain.
    pub fee_bound: Amount,
    /// Minimum value that must arrive under Bark recovery custody.
    pub minimum_recovered: Amount,
    /// First height at which emergency exit execution is permitted.
    pub trigger_height: u32,
    /// Earliest expiry among the exact inputs.
    pub minimum_expiry: u32,
    /// Required drain-transaction confirmation depth.
    pub minimum_confirmations: u32,
    /// Stable publication retry identifier.
    pub external_id: FederationBarkExternalId,
    /// Accepted signer attempt.
    pub attempt: u32,
}

impl FederationBarkActionPlan {
    /// Action kind selected by this plan's typed payload.
    #[must_use]
    pub const fn kind(&self) -> FederationBarkActionKind {
        match &self.payload {
            FederationBarkActionPlanPayload::IncomingClaim { .. } => {
                FederationBarkActionKind::IncomingClaim
            }
            FederationBarkActionPlanPayload::LightningSend { .. } => {
                FederationBarkActionKind::LightningSend
            }
            FederationBarkActionPlanPayload::FailedSendRevocation { .. } => {
                FederationBarkActionKind::FailedSendRevocation
            }
            FederationBarkActionPlanPayload::Refresh { .. } => FederationBarkActionKind::Refresh,
            FederationBarkActionPlanPayload::EmergencyExit { .. } => {
                FederationBarkActionKind::EmergencyExit
            }
        }
    }

    /// Cashu quote authorizing this plan, when present.
    #[must_use]
    pub fn quote(&self) -> Option<&str> {
        match &self.payload {
            FederationBarkActionPlanPayload::IncomingClaim { quote, .. }
            | FederationBarkActionPlanPayload::LightningSend { quote, .. }
            | FederationBarkActionPlanPayload::FailedSendRevocation { quote, .. } => {
                Some(quote.as_str())
            }
            FederationBarkActionPlanPayload::Refresh { .. }
            | FederationBarkActionPlanPayload::EmergencyExit { .. } => None,
        }
    }

    /// Payment hash bound to this plan, when present.
    #[must_use]
    pub const fn payment_hash(&self) -> Option<FederationBarkDigest> {
        match &self.payload {
            FederationBarkActionPlanPayload::IncomingClaim { payment_hash, .. }
            | FederationBarkActionPlanPayload::LightningSend { payment_hash, .. }
            | FederationBarkActionPlanPayload::FailedSendRevocation { payment_hash, .. } => {
                Some(*payment_hash)
            }
            FederationBarkActionPlanPayload::Refresh { .. }
            | FederationBarkActionPlanPayload::EmergencyExit { .. } => None,
        }
    }

    /// Output allocations declared by this plan (one for Ark/Lightning plans, empty for exit).
    #[must_use]
    pub fn outputs(&self) -> &[FederationBarkVtxoOutput] {
        match &self.payload {
            FederationBarkActionPlanPayload::IncomingClaim { output, .. }
            | FederationBarkActionPlanPayload::LightningSend { output, .. }
            | FederationBarkActionPlanPayload::FailedSendRevocation { output, .. }
            | FederationBarkActionPlanPayload::Refresh { output, .. } => {
                std::slice::from_ref(output)
            }
            FederationBarkActionPlanPayload::EmergencyExit { .. } => &[],
        }
    }

    /// Single output allocation for non-exit plans.
    #[must_use]
    pub const fn output(&self) -> Option<&FederationBarkVtxoOutput> {
        match &self.payload {
            FederationBarkActionPlanPayload::IncomingClaim { output, .. }
            | FederationBarkActionPlanPayload::LightningSend { output, .. }
            | FederationBarkActionPlanPayload::FailedSendRevocation { output, .. }
            | FederationBarkActionPlanPayload::Refresh { output, .. } => Some(output),
            FederationBarkActionPlanPayload::EmergencyExit { .. } => None,
        }
    }

    /// Revocation key allocation for outgoing Lightning sends.
    #[must_use]
    pub const fn revocation_locator(&self) -> Option<FederationBarkVtxoLocator> {
        match &self.payload {
            FederationBarkActionPlanPayload::LightningSend {
                revocation_locator, ..
            } => Some(*revocation_locator),
            _ => None,
        }
    }

    /// Value leaving Bark custody (Lightning send amount or emergency-exit minimum recovered).
    #[must_use]
    pub const fn external_amount(&self) -> Amount {
        match &self.payload {
            FederationBarkActionPlanPayload::LightningSend {
                external_amount, ..
            } => *external_amount,
            FederationBarkActionPlanPayload::EmergencyExit {
                minimum_recovered, ..
            } => *minimum_recovered,
            _ => Amount::ZERO,
        }
    }

    /// Planned fee amount.
    #[must_use]
    pub const fn fee_amount(&self) -> Amount {
        match &self.payload {
            FederationBarkActionPlanPayload::LightningSend { fee_amount, .. }
            | FederationBarkActionPlanPayload::Refresh { fee_amount, .. } => *fee_amount,
            FederationBarkActionPlanPayload::EmergencyExit { fee_bound, .. } => *fee_bound,
            _ => Amount::ZERO,
        }
    }

    /// Maximum accepted fee bound.
    #[must_use]
    pub const fn fee_bound(&self) -> Amount {
        match &self.payload {
            FederationBarkActionPlanPayload::LightningSend { fee_bound, .. }
            | FederationBarkActionPlanPayload::Refresh { fee_bound, .. }
            | FederationBarkActionPlanPayload::EmergencyExit { fee_bound, .. } => *fee_bound,
            _ => Amount::ZERO,
        }
    }

    /// Certified incoming HTLC evidence for incoming claims.
    #[must_use]
    pub fn certified_receive_htlcs(&self) -> Option<&FederationBarkCertifiedReceiveHtlcs> {
        match &self.payload {
            FederationBarkActionPlanPayload::IncomingClaim {
                certified_receive_htlcs,
                ..
            } => Some(certified_receive_htlcs),
            _ => None,
        }
    }

    fn validate_certified_receive_htlcs(
        &self,
        quote: &str,
        payment_hash: FederationBarkDigest,
        certified: &FederationBarkCertifiedReceiveHtlcs,
    ) -> Result<()> {
        ensure_version(certified.version)?;
        ensure_count(
            "certified receive HTLC transitions",
            certified.vtxo_transitions.len(),
            false,
        )?;
        ensure_strictly_sorted(
            "certified receive HTLC transitions",
            &certified.vtxo_transitions,
        )?;
        if certified.vtxo_transitions.len() != self.inputs.len() {
            return Err(invalid_bark(
                "certified receive HTLC count differs from claim inputs",
            ));
        }
        let mut certified_amount = Amount::ZERO;
        for (input, transition) in self.inputs.iter().zip(&certified.vtxo_transitions) {
            transition.locator.validate()?;
            if transition.previous_state.is_some()
                || transition.new_state != FederationBarkVtxoState::Observed
                || transition.vtxo_id != input.vtxo_id
                || transition.locator != input.locator
                || transition.amount != input.amount
                || transition.amount == Amount::ZERO
                || transition.expiry_height == 0
                || !self.artifacts.iter().any(|artifact| {
                    artifact.kind == FederationBarkArtifactKind::Vtxo
                        && artifact.hash == transition.artifact_hash
                })
            {
                return Err(invalid_bark(
                    "certified receive HTLC differs from its claim input or artifact",
                ));
            }
            certified_amount = certified_amount
                .checked_add(transition.amount)
                .ok_or_else(|| invalid_bark("certified receive HTLC amount overflow"))?;
        }
        let binding = &certified.certificate.binding;
        if u64::from(certified.minimum_expiry) != self.expires_at {
            return Err(invalid_bark(
                "certified receive HTLC expiry differs from its claim plan",
            ));
        }
        if binding.phase != FederationBarkEvidencePhase::ReceiveHtlcsReady
            || binding.action_id != self.action_id
            || binding.quote != quote
            || binding.evidence_operation_id != self.predecessor_operation_id
            || binding.payment_hash != payment_hash
            || binding.status != FederationBarkObservationStatus::Accepted
        {
            return Err(invalid_bark(
                "certified receive HTLC identity differs from its claim plan",
            ));
        }
        if binding.amount != certified_amount || binding.attempt != self.attempt {
            return Err(invalid_bark(
                "certified receive HTLC amount or attempt differs from its claim plan",
            ));
        }
        if binding.evidence_digest
            != federation_bark_receive_htlc_package_hash(
                certified.minimum_expiry,
                certified.request_hash,
                &certified.vtxo_transitions,
                &self.artifacts,
            )?
        {
            return Err(invalid_bark(
                "certified receive HTLC digest differs from its exact artifact package",
            ));
        }
        Ok(())
    }

    /// Decode the exact canonical invoice bound to an outgoing plan.
    pub fn lightning_send_invoice(&self) -> Result<Bolt11Invoice> {
        if !matches!(
            self.payload,
            FederationBarkActionPlanPayload::LightningSend { .. }
        ) {
            return Err(invalid_bark("Bark action is not a Lightning send"));
        }
        let invoice = self
            .artifacts
            .iter()
            .find(|artifact| artifact.kind == FederationBarkArtifactKind::Invoice)
            .ok_or_else(|| invalid_bark("Bark Lightning send invoice artifact is missing"))?;
        let invoice_text = std::str::from_utf8(&invoice.bytes)
            .map_err(|_| invalid_bark("Bark Lightning send invoice is not UTF-8"))?;
        let parsed = invoice_text
            .parse::<Bolt11Invoice>()
            .map_err(|_| invalid_bark("Bark Lightning send invoice is invalid"))?;
        if parsed.to_string() != invoice_text {
            return Err(invalid_bark("Bark Lightning send invoice is not canonical"));
        }
        Ok(parsed)
    }

    /// Bind the exact canonical BOLT11 invoice and Ark request transcript to
    /// an outgoing plan.
    pub fn bind_lightning_send_artifacts(&mut self, invoice: &Bolt11Invoice) -> Result<()> {
        let invoice_bytes = invoice.to_string().into_bytes();
        if invoice_bytes.is_empty() || invoice_bytes.len() > FEDERATION_MAX_BARK_INVOICE_BYTES {
            return Err(invalid_bark("Bark send invoice is empty or oversized"));
        }
        let request_bytes = self.lightning_send_request_bytes()?;
        let request = bounded_bark_artifact(FederationBarkArtifactKind::ArkRequest, request_bytes)?;
        let invoice = bounded_bark_artifact(FederationBarkArtifactKind::Invoice, invoice_bytes)?;
        let FederationBarkActionPlanPayload::LightningSend { output, .. } = &mut self.payload
        else {
            return Err(invalid_bark(
                "only a Lightning send may bind send artifacts",
            ));
        };
        output.artifact_hash = request.hash;
        self.artifacts = vec![request, invoice];
        self.artifacts.sort();
        Ok(())
    }

    fn lightning_send_request_bytes(&self) -> Result<Vec<u8>> {
        let FederationBarkActionPlanPayload::LightningSend {
            quote,
            payment_hash,
            output,
            revocation_locator,
            external_amount,
            fee_amount,
            fee_bound,
        } = &self.payload
        else {
            return Err(invalid_bark("Bark action is not a Lightning send"));
        };
        canonical_json_bytes(&FederationBarkLightningSendRequestBinding {
            domain: BARK_SEND_REQUEST_DOMAIN,
            version: self.version,
            action_id: self.action_id,
            quote,
            actor: self.actor,
            predecessor_operation_id: self.predecessor_operation_id,
            payment_hash: *payment_hash,
            inputs: &self.inputs,
            output_locator: output.locator,
            output_amount: output.amount,
            revocation_locator: *revocation_locator,
            external_amount: *external_amount,
            fee_amount: *fee_amount,
            fee_bound: *fee_bound,
            external_id: self.external_id,
            signer_set: &self.signer_set,
            attempt: self.attempt,
            expires_at: self.expires_at,
        })
    }

    fn validate_lightning_send_artifacts(
        &self,
        payment_hash: FederationBarkDigest,
        output: &FederationBarkVtxoOutput,
        external_amount: Amount,
    ) -> Result<()> {
        if self.artifacts.len() != 2 {
            return Err(invalid_bark(
                "Bark Lightning send must bind one request and one invoice artifact",
            ));
        }
        let request = self
            .artifacts
            .iter()
            .find(|artifact| artifact.kind == FederationBarkArtifactKind::ArkRequest)
            .ok_or_else(|| invalid_bark("Bark Lightning send request artifact is missing"))?;
        let invoice = self.lightning_send_invoice()?;
        if request.bytes != self.lightning_send_request_bytes()?
            || output.artifact_hash != request.hash
        {
            return Err(invalid_bark(
                "Bark Lightning send request artifact differs from its plan",
            ));
        }
        invoice
            .check_signature()
            .map_err(|_| invalid_bark("Bark Lightning send invoice signature is invalid"))?;
        let expected_msat = u64::from(external_amount)
            .checked_mul(1_000)
            .ok_or_else(|| invalid_bark("Bark Lightning send amount overflow"))?;
        if invoice.payment_hash().to_byte_array() != payment_hash.to_bytes()
            || invoice.amount_milli_satoshis() != Some(expected_msat)
        {
            return Err(invalid_bark(
                "Bark Lightning send invoice differs from its payment bindings",
            ));
        }
        Ok(())
    }

    /// Bind the exact round request and immutable input VTXOs to a refresh plan.
    pub fn bind_refresh_artifacts(
        &mut self,
        trigger_height: u32,
        minimum_expiry: u32,
        input_vtxos: impl IntoIterator<Item = FederationBarkArtifact>,
    ) -> Result<()> {
        let FederationBarkActionPlanPayload::Refresh {
            output, fee_amount, ..
        } = &mut self.payload
        else {
            return Err(invalid_bark("only a refresh may bind a round request"));
        };
        let emergency_height = u32::try_from(self.expires_at)
            .map_err(|_| invalid_bark("Bark refresh deadline exceeds u32"))?;
        let request = FederationBarkRefreshRequest {
            domain: BARK_REFRESH_REQUEST_DOMAIN.to_string(),
            version: self.version,
            action_id: self.action_id,
            predecessor_operation_id: self.predecessor_operation_id,
            inputs: self.inputs.clone(),
            output_locator: output.locator,
            output_amount: output.amount,
            fee: *fee_amount,
            trigger_height,
            emergency_height,
            minimum_expiry,
            external_id: self.external_id,
            attempt: self.attempt,
        };
        request.validate()?;
        let request = bounded_bark_artifact(
            FederationBarkArtifactKind::ArkRequest,
            canonical_json_bytes(&request)?,
        )?;
        output.artifact_hash = request.hash;
        self.artifacts = input_vtxos.into_iter().collect();
        self.artifacts.push(request);
        self.artifacts.sort();
        self.artifacts.dedup();
        Ok(())
    }

    /// Decode and canonically verify the exact refresh request artifact.
    pub fn refresh_request(&self) -> Result<FederationBarkRefreshRequest> {
        if !matches!(
            self.payload,
            FederationBarkActionPlanPayload::Refresh { .. }
        ) {
            return Err(invalid_bark("Bark action is not a refresh"));
        }
        let artifact = self
            .artifacts
            .iter()
            .find(|artifact| artifact.kind == FederationBarkArtifactKind::ArkRequest)
            .ok_or_else(|| invalid_bark("Bark refresh request artifact is missing"))?;
        let request = serde_json::from_slice::<FederationBarkRefreshRequest>(&artifact.bytes)
            .map_err(|_| invalid_bark("Bark refresh request artifact is invalid"))?;
        if canonical_json_bytes(&request)? != artifact.bytes {
            return Err(invalid_bark("Bark refresh request is not canonical"));
        }
        request.validate()?;
        Ok(request)
    }

    /// Bind the exact Bark recovery allocation, final-drain policy,
    /// immutable input VTXOs, and precomputed exit transaction packages.
    #[allow(clippy::too_many_arguments)]
    pub fn bind_emergency_exit_artifacts(
        &mut self,
        destination: FederationAllocatedAddressRef,
        destination_script: Vec<u8>,
        network: Network,
        fee_rate_sat_per_kwu: u64,
        trigger_height: u32,
        minimum_confirmations: u32,
        input_vtxos: impl IntoIterator<Item = FederationBarkArtifact>,
        exit_transactions: impl IntoIterator<Item = Vec<u8>>,
    ) -> Result<()> {
        let FederationBarkActionPlanPayload::EmergencyExit {
            minimum_recovered,
            fee_bound,
        } = &self.payload
        else {
            return Err(invalid_bark(
                "only an emergency exit may bind a recovery destination",
            ));
        };
        let minimum_expiry = u32::try_from(self.expires_at)
            .map_err(|_| invalid_bark("Bark exit expiry exceeds u32"))?;
        let request = FederationBarkExitRequest {
            domain: BARK_EXIT_REQUEST_DOMAIN.to_string(),
            version: self.version,
            action_id: self.action_id,
            predecessor_operation_id: self.predecessor_operation_id,
            inputs: self.inputs.clone(),
            destination,
            destination_script,
            network,
            fee_rate_sat_per_kwu,
            fee_bound: *fee_bound,
            minimum_recovered: *minimum_recovered,
            trigger_height,
            minimum_expiry,
            minimum_confirmations,
            external_id: self.external_id,
            attempt: self.attempt,
        };
        request.validate()?;
        let request = bounded_bark_artifact(
            FederationBarkArtifactKind::ArkRequest,
            canonical_json_bytes(&request)?,
        )?;
        self.artifacts = input_vtxos.into_iter().collect();
        self.artifacts.push(request);
        for transaction in exit_transactions {
            self.artifacts.push(bounded_bark_artifact(
                FederationBarkArtifactKind::Transaction,
                transaction,
            )?);
        }
        self.artifacts.sort();
        self.artifacts.dedup();
        Ok(())
    }

    /// Decode and canonically verify the exact emergency-exit request.
    pub fn emergency_exit_request(&self) -> Result<FederationBarkExitRequest> {
        if !matches!(
            self.payload,
            FederationBarkActionPlanPayload::EmergencyExit { .. }
        ) {
            return Err(invalid_bark("Bark action is not an emergency exit"));
        }
        let artifact = self
            .artifacts
            .iter()
            .find(|artifact| artifact.kind == FederationBarkArtifactKind::ArkRequest)
            .ok_or_else(|| invalid_bark("Bark exit request artifact is missing"))?;
        let request = serde_json::from_slice::<FederationBarkExitRequest>(&artifact.bytes)
            .map_err(|_| invalid_bark("Bark exit request artifact is invalid"))?;
        if canonical_json_bytes(&request)? != artifact.bytes {
            return Err(invalid_bark("Bark exit request is not canonical"));
        }
        request.validate()?;
        Ok(request)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        ensure_version(self.version)?;
        ensure_count("Bark inputs", self.inputs.len(), false)?;
        ensure_count("Bark signer set", self.signer_set.len(), false)?;
        ensure_count("Bark artifacts", self.artifacts.len(), true)?;
        ensure_strictly_sorted("Bark inputs", &self.inputs)?;
        ensure_strictly_sorted("Bark artifacts", &self.artifacts)?;
        ensure_members_sorted_unique(&self.signer_set)?;
        for input in &self.inputs {
            input.locator.validate()?;
            if input.amount == Amount::ZERO {
                return Err(invalid_bark("Bark action input must be non-zero"));
            }
        }
        if self
            .inputs
            .windows(2)
            .any(|pair| pair[0].vtxo_id == pair[1].vtxo_id)
        {
            return Err(invalid_bark("duplicate Bark action input VTXO"));
        }
        if let Some(output) = self.output() {
            output.locator.validate()?;
            if output.amount == Amount::ZERO
                && !matches!(
                    self.payload,
                    FederationBarkActionPlanPayload::LightningSend { .. }
                )
            {
                return Err(invalid_bark("Bark action output must be non-zero"));
            }
            if !self
                .artifacts
                .iter()
                .any(|artifact| artifact.hash == output.artifact_hash)
            {
                return Err(invalid_bark(
                    "Bark action output does not reference a canonical artifact",
                ));
            }
        }
        validate_artifacts(&self.artifacts)?;
        if self.attempt == 0 || self.expires_at == 0 || self.fee_amount() > self.fee_bound() {
            return Err(invalid_bark("invalid Bark attempt, expiry, or fee bound"));
        }
        let vtxo_artifact_count = self
            .artifacts
            .iter()
            .filter(|artifact| artifact.kind == FederationBarkArtifactKind::Vtxo)
            .count();

        match &self.payload {
            FederationBarkActionPlanPayload::LightningSend {
                quote,
                payment_hash,
                output,
                revocation_locator,
                external_amount,
                ..
            } => {
                ensure_quote(quote)?;
                revocation_locator.validate()?;
                if *external_amount == Amount::ZERO
                    || output.locator == *revocation_locator
                    || self.inputs.iter().any(|input| {
                        input.locator == output.locator || input.locator == *revocation_locator
                    })
                {
                    return Err(invalid_bark(
                        "Lightning send amount or key allocations are invalid",
                    ));
                }
                if self.external_id
                    != FederationBarkExternalId::derive_lightning_send(
                        self.action_id,
                        self.predecessor_operation_id,
                        self.attempt,
                    )?
                {
                    return Err(invalid_bark(
                        "Lightning send external id differs from its accepted action",
                    ));
                }
                self.validate_lightning_send_artifacts(*payment_hash, output, *external_amount)?;
            }
            FederationBarkActionPlanPayload::FailedSendRevocation { quote, output, .. } => {
                ensure_quote(quote)?;
                if self
                    .inputs
                    .iter()
                    .any(|input| input.locator == output.locator)
                    || self
                        .artifacts
                        .iter()
                        .filter(|artifact| artifact.kind == FederationBarkArtifactKind::ArkRequest)
                        .count()
                        != 1
                    || vtxo_artifact_count < self.inputs.len()
                    || self.external_id
                        != FederationBarkExternalId::derive_failed_send_revocation(
                            self.action_id,
                            self.predecessor_operation_id,
                            self.attempt,
                        )?
                {
                    return Err(invalid_bark(
                        "failed-send revocation must bind exact HTLC inputs and one recovery output",
                    ));
                }
            }
            FederationBarkActionPlanPayload::IncomingClaim {
                quote,
                payment_hash,
                certified_receive_htlcs,
                ..
            } => {
                ensure_quote(quote)?;
                self.validate_certified_receive_htlcs(
                    quote,
                    *payment_hash,
                    certified_receive_htlcs,
                )?;
                if vtxo_artifact_count < self.inputs.len() {
                    return Err(invalid_bark(
                        "incoming claim must bind every input, one output allocation, and zero claim fee",
                    ));
                }
            }
            FederationBarkActionPlanPayload::Refresh {
                output, fee_amount, ..
            } => {
                let request = self.refresh_request()?;
                let request_artifact = self
                    .artifacts
                    .iter()
                    .find(|artifact| artifact.kind == FederationBarkArtifactKind::ArkRequest)
                    .ok_or_else(|| invalid_bark("refresh request artifact is missing"))?;
                if request.action_id != self.action_id
                    || request.predecessor_operation_id != self.predecessor_operation_id
                    || request.inputs != self.inputs
                    || request.output_locator != output.locator
                    || request.output_amount != output.amount
                    || request.fee != *fee_amount
                    || request.emergency_height
                        != u32::try_from(self.expires_at).unwrap_or(u32::MAX)
                    || request.external_id != self.external_id
                    || request.attempt != self.attempt
                    || output.artifact_hash != request_artifact.hash
                    || self.external_id
                        != FederationBarkExternalId::derive_refresh(
                            self.action_id,
                            self.predecessor_operation_id,
                            self.attempt,
                        )?
                    || vtxo_artifact_count < self.inputs.len()
                {
                    return Err(invalid_bark(
                        "refresh must bind exact inputs, timing, fee, and one round output",
                    ));
                }
            }
            FederationBarkActionPlanPayload::EmergencyExit {
                minimum_recovered,
                fee_bound,
            } => {
                let request = self.emergency_exit_request()?;
                if *minimum_recovered == Amount::ZERO
                    || request.action_id != self.action_id
                    || request.predecessor_operation_id != self.predecessor_operation_id
                    || request.inputs != self.inputs
                    || request.fee_bound != *fee_bound
                    || request.minimum_recovered != *minimum_recovered
                    || request.minimum_expiry != u32::try_from(self.expires_at).unwrap_or(u32::MAX)
                    || request.external_id != self.external_id
                    || request.attempt != self.attempt
                    || self.external_id
                        != FederationBarkExternalId::derive_emergency_exit(
                            self.action_id,
                            self.predecessor_operation_id,
                            self.attempt,
                        )?
                    || vtxo_artifact_count < self.inputs.len()
                    || !self
                        .artifacts
                        .iter()
                        .any(|artifact| artifact.kind == FederationBarkArtifactKind::Transaction)
                {
                    return Err(invalid_bark(
                        "emergency exit must bind exact inputs, BDK destination, transactions, and fee policy",
                    ));
                }
            }
        }
        let inputs = checked_sum(self.inputs.iter().map(|input| input.amount))?;
        let outputs = checked_sum(self.outputs().iter().map(|output| output.amount))?;
        let accounted = outputs
            .checked_add(self.external_amount())
            .and_then(|amount| amount.checked_add(self.fee_amount()))
            .ok_or_else(|| invalid_bark("Bark action accounting overflow"))?;
        if inputs != accounted {
            return Err(invalid_bark(
                "Bark action inputs do not equal outputs, payment, and fee",
            ));
        }
        Ok(())
    }
}

/// Return whether an accepted refresh cannot fit the fixed FROST
/// authorization budget and must retain its reservations for emergency exit.
#[must_use]
pub fn federation_bark_refresh_requires_recovery(plan: &FederationBarkActionPlan) -> bool {
    if !matches!(
        plan.payload,
        FederationBarkActionPlanPayload::Refresh { .. }
    ) || plan.inputs.len() > FEDERATION_MAX_BARK_REFRESH_INPUTS
    {
        return true;
    }
    let mut input_artifact_count = 0_usize;
    let mut input_artifact_bytes = 0_usize;
    for artifact in &plan.artifacts {
        if artifact.kind != FederationBarkArtifactKind::Vtxo {
            continue;
        }
        input_artifact_count = input_artifact_count.saturating_add(1);
        let Some(next) = input_artifact_bytes.checked_add(artifact.bytes.len()) else {
            return true;
        };
        input_artifact_bytes = next;
    }
    input_artifact_count != plan.inputs.len()
        || input_artifact_bytes > FEDERATION_MAX_BARK_REFRESH_INPUT_ARTIFACT_BYTES
}

impl FederationBarkRefreshRequest {
    fn validate(&self) -> Result<()> {
        ensure_version(self.version)?;
        if self.domain != BARK_REFRESH_REQUEST_DOMAIN {
            return Err(invalid_bark("Bark refresh request domain differs"));
        }
        ensure_count("Bark refresh inputs", self.inputs.len(), false)?;
        ensure_strictly_sorted("Bark refresh inputs", &self.inputs)?;
        self.output_locator.validate()?;
        if self.inputs.iter().any(|input| input.amount == Amount::ZERO)
            || self
                .inputs
                .iter()
                .any(|input| input.locator == self.output_locator)
            || self.output_amount == Amount::ZERO
            || self.attempt == 0
            || self.trigger_height == 0
            || self.trigger_height >= self.emergency_height
            || self.emergency_height >= self.minimum_expiry
        {
            return Err(invalid_bark("Bark refresh request is unsafe or incomplete"));
        }
        let input_amount = checked_sum(self.inputs.iter().map(|input| input.amount))?;
        if input_amount.checked_sub(self.fee) != Some(self.output_amount)
            || self.external_id
                != FederationBarkExternalId::derive_refresh(
                    self.action_id,
                    self.predecessor_operation_id,
                    self.attempt,
                )?
        {
            return Err(invalid_bark(
                "Bark refresh request amount or external id differs",
            ));
        }
        Ok(())
    }
}

impl FederationBarkExitRequest {
    fn validate(&self) -> Result<()> {
        ensure_version(self.version)?;
        if self.domain != BARK_EXIT_REQUEST_DOMAIN {
            return Err(invalid_bark("Bark exit request domain differs"));
        }
        ensure_count("Bark exit inputs", self.inputs.len(), false)?;
        ensure_strictly_sorted("Bark exit inputs", &self.inputs)?;
        ensure_quote(&self.destination.quote)?;
        let destination_script = bitcoin::ScriptBuf::from_bytes(self.destination_script.clone());
        if self.destination.application_key_epoch == 0
            || self.destination.quote != federation_bark_exit_allocation_quote(self.action_id)
            || self.destination.derivation_index
                > cdk_common::federation::FEDERATION_MAX_DERIVATION_INDEX
            || !destination_script.is_p2tr()
            || self.inputs.iter().any(|input| input.amount == Amount::ZERO)
            || self.fee_rate_sat_per_kwu == 0
            || self.fee_bound == Amount::ZERO
            || self.minimum_recovered == Amount::ZERO
            || self.minimum_confirmations == 0
            || self.attempt == 0
            || self.trigger_height == 0
            || self.trigger_height >= self.minimum_expiry
        {
            return Err(invalid_bark("Bark exit request is unsafe or incomplete"));
        }
        let input_amount = checked_sum(self.inputs.iter().map(|input| input.amount))?;
        if input_amount.checked_sub(self.fee_bound) != Some(self.minimum_recovered)
            || self.external_id
                != FederationBarkExternalId::derive_emergency_exit(
                    self.action_id,
                    self.predecessor_operation_id,
                    self.attempt,
                )?
        {
            return Err(invalid_bark(
                "Bark exit request amount or external id differs",
            ));
        }
        Ok(())
    }
}
