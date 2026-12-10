//! Operator actions for federated BDK and Bark custody.

#[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
use cdk::federation::FEDERATION_REST_API_VERSION;
#[cfg(feature = "federation-bark")]
use cdk::federation::{
    FederationAddressAllocationScope, FederationAddressKeychain, FederationBarkActionId,
    FederationBarkActionKind, FederationBarkActionRecord, FederationBarkReconcileResponse,
    FederationBarkRecoveryAddressRequest, FederationBarkRecoveryAddressResponse,
    FederationBarkRetryResponse, FederationBarkSemanticPhase, FederationError,
};
#[cfg(feature = "federation-bdk")]
use cdk::federation::{
    FederationTransactionProposalId, FederationWalletRebroadcastResponse,
    FederationWalletTransactionStatus,
};
#[cfg(feature = "federation-bark")]
use cdk::mint::QuoteId;

#[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
use crate::node::mint_state::FederationNode;
#[cfg(feature = "federation-bark")]
use crate::payments::schedule::FederationPaymentAdvancement;

#[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
impl FederationNode {
    /// Read the redacted status of one federated on-chain transaction proposal.
    #[cfg(feature = "federation-bdk")]
    pub async fn wallet_transaction_status(
        &self,
        proposal_id: FederationTransactionProposalId,
    ) -> Result<FederationWalletTransactionStatus, cdk::Error> {
        let transactions = self.mint.federation_transaction_state().await?;
        Ok(FederationWalletTransactionStatus::from_transactions(
            &transactions,
            proposal_id,
        )?)
    }

    /// Rebroadcast one consensus-authorized on-chain transaction using its exact persisted bytes.
    #[cfg(feature = "federation-bdk")]
    pub async fn wallet_rebroadcast(
        &self,
        proposal_id: FederationTransactionProposalId,
    ) -> Result<FederationWalletRebroadcastResponse, cdk::Error> {
        // Resolve first so an unknown proposal never wakes unrelated transactions.
        self.wallet_transaction_status(proposal_id).await?;
        let advanced = self
            .federation
            .transaction_broadcaster
            .run_proposal_now(self, proposal_id)
            .await?
            > 0;
        let status = self.wallet_transaction_status(proposal_id).await?;
        Ok(FederationWalletRebroadcastResponse {
            version: FEDERATION_REST_API_VERSION,
            advanced,
            status,
        })
    }

    /// Reconcile local Bark runtime state against the accepted projection.
    #[cfg(feature = "federation-bark")]
    pub async fn bark_reconcile(&self) -> Result<FederationBarkReconcileResponse, cdk::Error> {
        let runtime = self
            .federation
            .bark_runtime()
            .cloned()
            .ok_or(cdk::Error::Internal)?;
        let accepted_frontier = self
            .mint
            .federation_bark_projection_frontier()
            .await?
            .unwrap_or(0);
        let local_frontier_before = runtime.status(accepted_frontier).await.local_frontier;
        Box::pin(crate::reconcile_federation_bark_runtime(
            &self.mint, &runtime,
        ))
        .await
        .map_err(|error| cdk::Error::Custom(error.to_string()))?;
        let runtime_status = runtime.status(accepted_frontier).await;
        Ok(FederationBarkReconcileResponse {
            version: FEDERATION_REST_API_VERSION,
            accepted_frontier,
            local_frontier_before,
            local_frontier_after: runtime_status.local_frontier,
            readiness: runtime_status.readiness.as_str().to_string(),
            degraded_reason: runtime_status
                .degraded_reason
                .map(crate::FederatedBarkDegradedReason::as_str)
                .map(str::to_string),
        })
    }

    /// Retry one accepted Bark action and return its before/after semantic phase.
    #[cfg(feature = "federation-bark")]
    pub async fn bark_retry_action(
        &self,
        action_id: FederationBarkActionId,
    ) -> Result<FederationBarkRetryResponse, cdk::Error> {
        let runtime = self.federation.bark_runtime().ok_or(cdk::Error::Internal)?;
        let projection = crate::federation_bark_recovery_projection(self, runtime).await?;
        let action = projection
            .actions
            .iter()
            .find(|action| action.action_id == action_id)
            .cloned()
            .ok_or_else(|| {
                cdk::Error::Federation(FederationError::ApplicationOperationInvalid {
                    reason: "operator retry target is not an accepted Bark action",
                })
            })?;
        let phase_before = action.phase;
        let advanced = self.retry_bark_action_inner(&action).await?;
        let phase_after = self
            .mint
            .federation_bark_action(action.action_id)
            .await?
            .map(|current| current.phase)
            .ok_or(cdk::Error::Internal)?;
        Ok(FederationBarkRetryResponse {
            version: FEDERATION_REST_API_VERSION,
            action_id: action.action_id,
            phase_before,
            phase_after,
            advanced: u64::try_from(advanced).unwrap_or(u64::MAX),
        })
    }

    /// Allocate (if needed) and derive the deterministic Bark recovery address for `request`.
    #[cfg(feature = "federation-bark")]
    pub async fn bark_recovery_address(
        &self,
        request: &FederationBarkRecoveryAddressRequest,
    ) -> Result<FederationBarkRecoveryAddressResponse, cdk::Error> {
        let federation = self
            .mint
            .federation_config()
            .cloned()
            .ok_or(cdk::Error::Internal)?;
        let wallet = federation
            .public_config()
            .frost_wallet
            .as_ref()
            .ok_or(cdk::Error::Internal)?;
        let recovery =
            cdk::federation::federation_bark_recovery_application(federation.public_config())?
                .ok_or(cdk::Error::Internal)?;
        let quote = request.allocation_quote()?;
        let scope = FederationAddressAllocationScope {
            application_id: recovery.application_id(),
            application_key_epoch: recovery.application_key_epoch(),
        };
        let allocation = match self
            .mint
            .federation_address_allocation(scope, &quote)
            .await?
        {
            Some(allocation) => allocation,
            None => {
                let envelope = federation.address_allocation_operation(
                    &quote,
                    recovery.application_id(),
                    recovery.application_key_epoch(),
                    FederationAddressKeychain::External,
                )?;
                self.submit_federation_envelope(envelope)
                    .await?
                    .ensure_accepted()?;
                self.mint
                    .federation_address_allocation(scope, &quote)
                    .await?
                    .ok_or(cdk::Error::Internal)?
            }
        };
        let script = recovery.derive_script(
            federation.public_config(),
            &wallet.root,
            false,
            allocation.derivation_index,
        )?;
        let address = cdk_common::bitcoin::Address::from_script(&script, recovery.network())
            .map_err(|_| cdk::Error::Internal)?;
        Ok(FederationBarkRecoveryAddressResponse {
            version: FEDERATION_REST_API_VERSION,
            reserve_id: request.reserve_id.clone(),
            application_id: recovery.application_id(),
            application_key_epoch: recovery.application_key_epoch(),
            derivation_index: allocation.derivation_index,
            address: address.to_string(),
        })
    }

    #[cfg(feature = "federation-bark")]
    async fn retry_bark_action_inner(
        &self,
        action: &FederationBarkActionRecord,
    ) -> Result<usize, cdk::Error> {
        match action.action_kind {
            Some(FederationBarkActionKind::LightningSend)
            | Some(FederationBarkActionKind::FailedSendRevocation) => {
                let quote = action_quote_id(action)?;
                let outcome =
                    crate::advance_federated_bark_melt_quote(self, &quote, 0, false).await?;
                Ok(usize::from(matches!(
                    outcome,
                    FederationPaymentAdvancement::Progressed
                )))
            }
            Some(FederationBarkActionKind::IncomingClaim) | None => {
                if action.phase == FederationBarkSemanticPhase::ReceiveIntent {
                    return crate::advance_federated_bark_receive_intent(self, action.action_id)
                        .await;
                }
                let quote = action_quote_id(action)?;
                let outcome =
                    crate::advance_federated_bark_mint_quote(self, &quote, 0, false).await?;
                Ok(usize::from(matches!(
                    outcome,
                    FederationPaymentAdvancement::Progressed
                )))
            }
            Some(FederationBarkActionKind::Refresh)
            | Some(FederationBarkActionKind::EmergencyExit) => {
                crate::retry_federated_bark_maintenance_action(self.clone(), action.action_id).await
            }
        }
    }
}

#[cfg(feature = "federation-bark")]
fn action_quote_id(action: &FederationBarkActionRecord) -> Result<QuoteId, cdk::Error> {
    action
        .quote
        .as_deref()
        .ok_or(cdk::Error::Internal)?
        .parse::<QuoteId>()
        .map_err(|_| cdk::Error::Internal)
}
