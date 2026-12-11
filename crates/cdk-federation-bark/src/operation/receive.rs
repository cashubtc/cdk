//! Receive-intent, prepared-invoice, and certified-HTLC operation payloads.

use bitcoin::hashes::sha256::Hash as Sha256Hash;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::PublicKey;
use bitcoin::Network;
use cdk_common::federation::canonical::canonical_json_bytes;
use cdk_common::federation::{
    FederationOperationId, FederationOperationSignature, MemberId, Result,
};
use cdk_common::Amount;
use lightning_invoice::{Bolt11Invoice, Bolt11InvoiceDescriptionRef};
use serde::{Deserialize, Serialize};

use crate::FederationBarkEvidenceCertificate;

use super::{
    domain_hash, ensure_count, ensure_members_sorted_unique, ensure_quote, ensure_strictly_sorted,
    ensure_version, invalid_bark, validate_artifacts, FederationBarkActionId,
    FederationBarkArtifact, FederationBarkArtifactKind, FederationBarkDigest,
    FederationBarkExternalId, FederationBarkUnit, FederationBarkVtxoLocator,
    FederationBarkVtxoState, FederationBarkVtxoTransition, BARK_DESCRIPTION_DOMAIN,
    BARK_MAILBOX_SCOPE_DOMAIN, BARK_RECEIVE_EXTERNAL_ID_DOMAIN, BARK_RECEIVE_HTLC_PACKAGE_DOMAIN,
    BARK_RECEIVE_REQUEST_DOMAIN, BARK_RECEIVE_RESULT_DOMAIN, FEDERATION_BARK_OPERATION_VERSION,
    FEDERATION_MAX_BARK_DESCRIPTION_BYTES, FEDERATION_MAX_BARK_INVOICE_BYTES,
};

/// Signed proof that one member durably stored an encrypted receive secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkReceiveSecretAcknowledgement {
    /// Member that persisted and acknowledged the protected record.
    pub member: MemberId,
    /// Commitment to the exact protected record and receive scope.
    pub record_hash: FederationBarkDigest,
    /// Member identity signature over the acknowledgement transcript.
    pub signature: FederationOperationSignature,
}

/// First-receive anti-DoS proof fixed by the accepted receive intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FederationBarkReceiveProof {
    /// The pinned Ark capability does not require a proof.
    NoProof,
}

/// Core fields shared by [`FederationBarkReceiveIntent`] and
/// [`crate::FederationBarkReceiveSecretBinding`], validated by a single routine.
pub(crate) struct ReceiveCoreFields<'a> {
    pub quote: &'a str,
    pub cashu_amount: Amount,
    pub gross_amount: Amount,
    pub receive_fee: Amount,
    pub minimum_net_amount: Amount,
    pub unit: FederationBarkUnit,
    pub destination: FederationBarkVtxoLocator,
    pub mailbox_scope: FederationBarkDigest,
    pub mailbox_id: &'a [u8; 33],
    pub minimum_cltv_delta: u32,
    pub fee_policy_version: u16,
    pub anti_dos_policy_version: u16,
    pub expires_at: u64,
}

pub(crate) fn validate_receive_core_fields(fields: &ReceiveCoreFields<'_>) -> Result<()> {
    ensure_quote(fields.quote)?;
    fields.destination.validate()?;
    if fields.cashu_amount == Amount::ZERO
        || fields.gross_amount != fields.cashu_amount
        || fields.receive_fee != Amount::ZERO
        || fields.minimum_net_amount < fields.cashu_amount
        || fields.unit != FederationBarkUnit::Sat
    {
        return Err(invalid_bark(
            "v1 receive amounts must be non-zero, fee-free, and fully collateralized",
        ));
    }
    if fields.minimum_cltv_delta == 0
        || fields.fee_policy_version != 1
        || fields.anti_dos_policy_version != 1
        || fields.expires_at == 0
    {
        return Err(invalid_bark("unsupported receive policy or expiry"));
    }
    if fields.mailbox_scope != federation_bark_mailbox_scope(fields.mailbox_id)? {
        return Err(invalid_bark(
            "receive mailbox identifier differs from its scope commitment",
        ));
    }
    Ok(())
}

/// Intent accepted before invoice creation or preimage disclosure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkReceiveIntent {
    /// Nested operation format.
    pub version: u16,
    /// Deterministic action lineage.
    pub action_id: FederationBarkActionId,
    /// Cashu mint quote reserved by this receive.
    pub quote: String,
    /// Member eligible to execute invoice preparation first.
    pub actor: MemberId,
    /// Cashu liability requested by the client.
    pub cashu_amount: Amount,
    /// Exact invoice amount accepted for creation.
    pub gross_amount: Amount,
    /// Exact Ark receive fee.
    pub receive_fee: Amount,
    /// Minimum federation-custodied value required after claim.
    pub minimum_net_amount: Amount,
    /// Explicit v1 currency unit.
    pub unit: FederationBarkUnit,
    /// Commitment to the bounded user description.
    pub description_hash: FederationBarkDigest,
    /// Exact bounded direct BOLT11 description required for actor failover.
    pub description: Option<String>,
    /// BOLT11 payment hash.
    pub payment_hash: FederationBarkDigest,
    /// Commitment to the protected preimage.
    pub preimage_commitment: FederationBarkDigest,
    /// Persist-before-acknowledgement proofs, sorted by member.
    pub secret_acknowledgements: Vec<FederationBarkReceiveSecretAcknowledgement>,
    /// Consensus-owned destination key locator.
    pub destination: FederationBarkVtxoLocator,
    /// Commitment to the member-independent mailbox scope.
    pub mailbox_scope: FederationBarkDigest,
    /// Exact notification-only mailbox identifier supplied to the Ark server.
    #[serde(with = "cdk_common::federation::hex_serde::fixed_array")]
    pub mailbox_id: [u8; 33],
    /// Commitment to the pinned Ark server identity and capability snapshot.
    pub ark_server: FederationBarkDigest,
    /// Immutable Bitcoin network.
    pub network: Network,
    /// Smallest final-CLTV delta allowed by the accepted policy.
    pub minimum_cltv_delta: u32,
    /// Accepted receive fee policy version.
    pub fee_policy_version: u16,
    /// Accepted anti-DoS policy version.
    pub anti_dos_policy_version: u16,
    /// Exact anti-DoS proof mode.
    pub receive_proof: FederationBarkReceiveProof,
    /// Consensus-visible invoice intent expiry.
    pub expires_at: u64,
}

impl FederationBarkReceiveIntent {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure_version(self.version)?;
        validate_receive_core_fields(&ReceiveCoreFields {
            quote: &self.quote,
            cashu_amount: self.cashu_amount,
            gross_amount: self.gross_amount,
            receive_fee: self.receive_fee,
            minimum_net_amount: self.minimum_net_amount,
            unit: self.unit,
            destination: self.destination,
            mailbox_scope: self.mailbox_scope,
            mailbox_id: &self.mailbox_id,
            minimum_cltv_delta: self.minimum_cltv_delta,
            fee_policy_version: self.fee_policy_version,
            anti_dos_policy_version: self.anti_dos_policy_version,
            expires_at: self.expires_at,
        })?;
        let description = self.description.as_deref().unwrap_or_default();
        if description.len() > FEDERATION_MAX_BARK_DESCRIPTION_BYTES
            || self.description_hash
                != federation_bark_description_hash(self.description.as_deref())?
        {
            return Err(invalid_bark(
                "receive description exceeds 4 KiB or differs from its commitment",
            ));
        }
        ensure_count(
            "receive-secret acknowledgements",
            self.secret_acknowledgements.len(),
            false,
        )?;
        ensure_members_sorted_unique(
            &self
                .secret_acknowledgements
                .iter()
                .map(|acknowledgement| acknowledgement.member)
                .collect::<Vec<_>>(),
        )?;
        let expected_record = self.secret_acknowledgements[0].record_hash;
        if self
            .secret_acknowledgements
            .iter()
            .any(|acknowledgement| acknowledgement.record_hash != expected_record)
        {
            return Err(invalid_bark(
                "receive-secret acknowledgements do not bind one record",
            ));
        }
        if !self
            .secret_acknowledgements
            .iter()
            .any(|acknowledgement| acknowledgement.member == self.actor)
        {
            return Err(invalid_bark(
                "receive actor must have acknowledged the protected secret",
            ));
        }
        Ok(())
    }
}

/// Exact canonical BOLT11 invoice accepted after an intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkReceivePrepared {
    /// Nested operation format.
    pub version: u16,
    /// Receive action lineage.
    pub action_id: FederationBarkActionId,
    /// Cashu quote from the receive intent.
    pub quote: String,
    /// Member that obtained and validated the idempotent Ark result.
    pub actor: MemberId,
    /// Accepted receive-intent operation.
    pub intent_operation_id: FederationOperationId,
    /// Exact canonical BOLT11 invoice.
    pub invoice: String,
    /// Invoice payment hash.
    pub payment_hash: FederationBarkDigest,
    /// Exact invoice amount.
    pub gross_amount: Amount,
    /// Minimum net VTXO value proven by invoice preparation.
    pub expected_net_amount: Amount,
    /// Immutable Bitcoin network.
    pub network: Network,
    /// Exact invoice expiry encoded in the accepted result.
    pub expires_at: u64,
    /// Actual final-CLTV delta returned by the Ark server.
    pub final_cltv_delta: u32,
    /// Exact fee returned by the Ark server.
    pub receive_fee: Amount,
    /// Commitment to the exact outgoing Ark request.
    pub request_hash: FederationBarkDigest,
    /// Commitment to the canonical Ark result.
    pub result_hash: FederationBarkDigest,
    /// Stable external retry identifier.
    pub external_id: FederationBarkExternalId,
}

impl FederationBarkReceivePrepared {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure_version(self.version)?;
        ensure_quote(&self.quote)?;
        if self.invoice.is_empty() || self.invoice.len() > FEDERATION_MAX_BARK_INVOICE_BYTES {
            return Err(invalid_bark("Bark invoice is empty or exceeds 64 KiB"));
        }
        if self.gross_amount == Amount::ZERO
            || self.receive_fee != Amount::ZERO
            || self.expected_net_amount < self.gross_amount
            || self.expires_at == 0
            || self.final_cltv_delta == 0
        {
            return Err(invalid_bark(
                "prepared receive violates v1 amount or expiry rules",
            ));
        }
        Ok(())
    }

    /// Construct and fully validate the exact invoice result for an accepted intent.
    pub fn from_invoice(
        actor: MemberId,
        intent_operation_id: FederationOperationId,
        intent: &FederationBarkReceiveIntent,
        invoice: Bolt11Invoice,
    ) -> Result<Self> {
        let expires_at = invoice
            .expires_at()
            .ok_or_else(|| invalid_bark("Bark invoice expiry overflows"))?
            .as_secs();
        let final_cltv_delta = u32::try_from(invoice.min_final_cltv_expiry_delta())
            .map_err(|_| invalid_bark("Bark invoice final CLTV exceeds u32"))?;
        let expected_net_amount = intent
            .gross_amount
            .checked_sub(intent.receive_fee)
            .ok_or_else(|| invalid_bark("Bark receive fee exceeds gross amount"))?;
        let mut prepared = Self {
            version: FEDERATION_BARK_OPERATION_VERSION,
            action_id: intent.action_id,
            quote: intent.quote.clone(),
            actor,
            intent_operation_id,
            invoice: invoice.to_string(),
            payment_hash: FederationBarkDigest::from_bytes(invoice.payment_hash().to_byte_array())?,
            gross_amount: intent.gross_amount,
            expected_net_amount,
            network: invoice.network(),
            expires_at,
            final_cltv_delta,
            receive_fee: intent.receive_fee,
            request_hash: federation_bark_receive_request_hash(intent_operation_id, intent)?,
            result_hash: FederationBarkDigest::from_bytes([1; 32])?,
            external_id: receive_external_id(intent_operation_id, intent.action_id)?,
        };
        prepared.result_hash = receive_result_hash(&prepared)?;
        prepared.validate_against_intent(intent)?;
        Ok(prepared)
    }

    /// Validate every prepared field and the canonical invoice against its accepted intent.
    pub fn validate_against_intent(&self, intent: &FederationBarkReceiveIntent) -> Result<()> {
        self.validate()?;
        intent.validate()?;
        if self.action_id != intent.action_id
            || self.quote != intent.quote
            || self.payment_hash != intent.payment_hash
            || self.gross_amount != intent.gross_amount
            || self.receive_fee != intent.receive_fee
            || self.expected_net_amount
                != intent
                    .gross_amount
                    .checked_sub(intent.receive_fee)
                    .ok_or_else(|| invalid_bark("Bark receive fee exceeds gross amount"))?
            || self.network != intent.network
        {
            return Err(invalid_bark(
                "prepared receive differs from accepted intent bindings",
            ));
        }
        if !intent
            .secret_acknowledgements
            .iter()
            .any(|acknowledgement| acknowledgement.member == self.actor)
        {
            return Err(invalid_bark(
                "prepared receive actor did not acknowledge the protected secret",
            ));
        }
        let invoice = self
            .invoice
            .parse::<Bolt11Invoice>()
            .map_err(|_| invalid_bark("prepared receive contains an invalid BOLT11 invoice"))?;
        invoice
            .check_signature()
            .map_err(|_| invalid_bark("prepared receive invoice signature is invalid"))?;
        if invoice.to_string() != self.invoice
            || invoice.network() != intent.network
            || invoice.payment_hash().to_byte_array() != intent.payment_hash.to_bytes()
        {
            return Err(invalid_bark(
                "prepared receive invoice identity, network, or payment hash differs",
            ));
        }
        let expected_msat = u64::from(intent.gross_amount)
            .checked_mul(1_000)
            .ok_or_else(|| invalid_bark("Bark invoice amount overflows millisatoshis"))?;
        if invoice.amount_milli_satoshis() != Some(expected_msat) {
            return Err(invalid_bark(
                "prepared receive invoice amount differs from accepted gross amount",
            ));
        }
        match invoice.description() {
            Bolt11InvoiceDescriptionRef::Direct(description)
                if description.to_string() == intent.description.as_deref().unwrap_or_default() => {
            }
            Bolt11InvoiceDescriptionRef::Direct(_) | Bolt11InvoiceDescriptionRef::Hash(_) => {
                return Err(invalid_bark(
                    "prepared receive requires the exact accepted direct description",
                ));
            }
        }
        let invoice_expiry = invoice
            .expires_at()
            .ok_or_else(|| invalid_bark("Bark invoice expiry overflows"))?
            .as_secs();
        let invoice_cltv = u32::try_from(invoice.min_final_cltv_expiry_delta())
            .map_err(|_| invalid_bark("Bark invoice final CLTV exceeds u32"))?;
        if self.expires_at != invoice_expiry
            || self.expires_at > intent.expires_at
            || self.final_cltv_delta != invoice_cltv
            || self.final_cltv_delta < intent.minimum_cltv_delta
        {
            return Err(invalid_bark(
                "prepared receive invoice expiry or final CLTV violates accepted policy",
            ));
        }
        if self.request_hash
            != federation_bark_receive_request_hash(self.intent_operation_id, intent)?
            || self.external_id != receive_external_id(self.intent_operation_id, intent.action_id)?
            || self.result_hash != receive_result_hash(self)?
        {
            return Err(invalid_bark(
                "prepared receive request, result, or retry commitment differs",
            ));
        }
        Ok(())
    }
}

/// Certified incoming HTLC evidence carried by the claim authorization that
/// immediately consumes it.
///
/// Canonical VTXO bytes remain in the parent action plan's artifact set. This
/// nested record carries only the exact state transitions and their signed
/// evidence commitment, avoiding a second copy of the potentially large
/// artifacts while preserving the former readiness boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkCertifiedReceiveHtlcs {
    /// Nested evidence format.
    pub version: u16,
    /// Earliest HTLC policy expiry authenticated by Bark.
    pub minimum_expiry: u32,
    /// Commitment to the exact Bark hydration request.
    pub request_hash: FederationBarkDigest,
    /// Exact observed VTXO introductions, sorted by canonical identity.
    pub vtxo_transitions: Vec<FederationBarkVtxoTransition>,
    /// Independent-member certificate over the canonical HTLC evidence.
    pub certificate: FederationBarkEvidenceCertificate,
}

/// Commit to the complete backend-independent incoming HTLC package.
///
/// This digest is suitable for member attestations because every member can
/// recompute it from the canonical operation alone. It binds the hydration
/// request, every introduced VTXO transition, and the exact VTXO bytes without
/// requiring CDK's federation layer to decode Bark's private serialization.
pub fn federation_bark_receive_htlc_package_hash(
    minimum_expiry: u32,
    request_hash: FederationBarkDigest,
    transitions: &[FederationBarkVtxoTransition],
    artifacts: &[FederationBarkArtifact],
) -> Result<FederationBarkDigest> {
    #[derive(Serialize)]
    #[serde(deny_unknown_fields)]
    struct PackageCommitment<'a> {
        minimum_expiry: u32,
        request_hash: FederationBarkDigest,
        transitions: &'a [FederationBarkVtxoTransition],
        artifacts: Vec<&'a FederationBarkArtifact>,
    }

    if minimum_expiry == 0 {
        return Err(invalid_bark("receive HTLC package expiry is zero"));
    }
    ensure_count("receive HTLC transitions", transitions.len(), false)?;
    ensure_strictly_sorted("receive HTLC transitions", transitions)?;
    let vtxo_artifacts = artifacts
        .iter()
        .filter(|artifact| artifact.kind == FederationBarkArtifactKind::Vtxo)
        .collect::<Vec<_>>();
    if vtxo_artifacts.len() != transitions.len()
        || transitions.iter().any(|transition| {
            transition.previous_state.is_some()
                || transition.new_state != FederationBarkVtxoState::Observed
                || transition.amount == Amount::ZERO
                || transition.expiry_height == 0
                || vtxo_artifacts
                    .iter()
                    .filter(|artifact| artifact.hash == transition.artifact_hash)
                    .count()
                    != 1
        })
        || vtxo_artifacts.iter().any(|artifact| {
            transitions
                .iter()
                .filter(|transition| transition.artifact_hash == artifact.hash)
                .count()
                != 1
        })
    {
        return Err(invalid_bark(
            "receive HTLC package does not map one transition to each VTXO artifact",
        ));
    }
    validate_artifacts(
        &vtxo_artifacts
            .iter()
            .map(|artifact| (*artifact).clone())
            .collect::<Vec<_>>(),
    )?;
    domain_hash(
        BARK_RECEIVE_HTLC_PACKAGE_DOMAIN,
        &canonical_json_bytes(&PackageCommitment {
            minimum_expiry,
            request_hash,
            transitions,
            artifacts: vtxo_artifacts,
        })?,
    )
}

/// Commit to a bounded direct BOLT11 description, treating absence as the empty string.
pub fn federation_bark_description_hash(description: Option<&str>) -> Result<FederationBarkDigest> {
    let description = description.unwrap_or_default();
    if description.len() > FEDERATION_MAX_BARK_DESCRIPTION_BYTES {
        return Err(invalid_bark("Bark receive description exceeds 4 KiB"));
    }
    domain_hash(BARK_DESCRIPTION_DOMAIN, description.as_bytes())
}

/// Commit to the exact notification-only Ark mailbox identifier.
pub fn federation_bark_mailbox_scope(mailbox_id: &[u8; 33]) -> Result<FederationBarkDigest> {
    PublicKey::from_slice(mailbox_id)
        .map_err(|_| invalid_bark("invalid Bark mailbox identifier"))?;
    domain_hash(BARK_MAILBOX_SCOPE_DOMAIN, mailbox_id)
}

/// Commit to the exact accepted receive request sent to the Ark adapter.
pub fn federation_bark_receive_request_hash(
    intent_operation_id: FederationOperationId,
    intent: &FederationBarkReceiveIntent,
) -> Result<FederationBarkDigest> {
    #[derive(Serialize)]
    struct RequestCommitment<'a> {
        intent_operation_id: FederationOperationId,
        intent: &'a FederationBarkReceiveIntent,
    }
    domain_hash(
        BARK_RECEIVE_REQUEST_DOMAIN,
        &canonical_json_bytes(&RequestCommitment {
            intent_operation_id,
            intent,
        })?,
    )
}

fn receive_result_hash(prepared: &FederationBarkReceivePrepared) -> Result<FederationBarkDigest> {
    #[derive(Serialize)]
    struct ResultCommitment<'a> {
        action_id: FederationBarkActionId,
        intent_operation_id: FederationOperationId,
        invoice: &'a str,
        payment_hash: FederationBarkDigest,
        gross_amount: Amount,
        expected_net_amount: Amount,
        network: Network,
        expires_at: u64,
        final_cltv_delta: u32,
        receive_fee: Amount,
        request_hash: FederationBarkDigest,
        external_id: FederationBarkExternalId,
    }
    domain_hash(
        BARK_RECEIVE_RESULT_DOMAIN,
        &canonical_json_bytes(&ResultCommitment {
            action_id: prepared.action_id,
            intent_operation_id: prepared.intent_operation_id,
            invoice: &prepared.invoice,
            payment_hash: prepared.payment_hash,
            gross_amount: prepared.gross_amount,
            expected_net_amount: prepared.expected_net_amount,
            network: prepared.network,
            expires_at: prepared.expires_at,
            final_cltv_delta: prepared.final_cltv_delta,
            receive_fee: prepared.receive_fee,
            request_hash: prepared.request_hash,
            external_id: prepared.external_id,
        })?,
    )
}

fn receive_external_id(
    intent_operation_id: FederationOperationId,
    action_id: FederationBarkActionId,
) -> Result<FederationBarkExternalId> {
    let mut transcript = Vec::new();
    transcript.extend_from_slice(&intent_operation_id.to_bytes());
    transcript.extend_from_slice(&action_id.to_bytes());
    FederationBarkExternalId::from_bytes(
        Sha256Hash::hash(&[BARK_RECEIVE_EXTERNAL_ID_DOMAIN, transcript.as_slice()].concat())
            .to_byte_array(),
    )
}
