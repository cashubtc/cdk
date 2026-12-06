use std::sync::Arc;

use async_trait::async_trait;
use cdk::error::{ErrorCode, ErrorResponse};
use cdk::federation::{
    FederationApplicationState, FederationJournalAppendOutcome, FederationJournalDigest,
    FederationJournalEntry, FederationOperationEnvelope, FederationOperationId,
    FederationOperationStatus, FederationSubmitOperationResponse,
};
use cdk::mint::{Mint, QuoteId};
use cdk_federation::test_support::cdk_bark::{
    submit_federated_bark_melt_with_plan, FederatedBarkNode, FederatedBarkPeers,
    FederatedBarkReceiveSecretStore, FederatedBarkRuntime,
};
use futures::future::BoxFuture;

use super::*;

struct MockBarkMeltNode {
    mint: Arc<Mint>,
    incoming_lock: tokio::sync::Mutex<()>,
    prior_publisher_response: Option<FederationSubmitOperationResponse>,
    submit_envelope_response: Option<FederationSubmitOperationResponse>,
}

#[async_trait]
impl FederatedBarkNode for MockBarkMeltNode {
    fn mint(&self) -> &Mint {
        &self.mint
    }

    fn bark_runtime(&self) -> Option<&Arc<FederatedBarkRuntime>> {
        None
    }

    fn bark_receive_secrets(&self) -> Option<Arc<FederatedBarkReceiveSecretStore>> {
        None
    }

    fn bark_incoming_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.incoming_lock
    }

    fn submit_envelope(
        &self,
        _envelope: FederationOperationEnvelope,
    ) -> BoxFuture<'_, Result<FederationSubmitOperationResponse, cdk::Error>> {
        let response = self.submit_envelope_response.clone();
        Box::pin(async move { response.ok_or(cdk::Error::Internal) })
    }

    fn submit_ordered_successor_group(
        &self,
        _envelopes: Vec<FederationOperationEnvelope>,
    ) -> BoxFuture<'_, Result<Vec<FederationSubmitOperationResponse>, cdk::Error>> {
        Box::pin(async {
            Err(
                FederationError::AlephBft(FederationAlephBftError::OrderedGroupInvalid {
                    reason: "ordered group is only partially present in the journal",
                })
                .into(),
            )
        })
    }

    async fn validate_envelope_admission(
        &self,
        _envelope: &FederationOperationEnvelope,
    ) -> Result<(), cdk::Error> {
        Ok(())
    }

    async fn ensure_ready_for_public_submit(&self) -> Result<(), cdk::Error> {
        Ok(())
    }

    async fn wait_for_prior_wallet_publisher(
        &self,
        _operation_id: FederationOperationId,
    ) -> Result<Option<FederationSubmitOperationResponse>, cdk::Error> {
        Ok(self.prior_publisher_response.clone())
    }

    fn bark_peers(&self) -> Result<Box<dyn FederatedBarkPeers + '_>, cdk::Error> {
        Err(cdk::Error::Internal)
    }
}

#[tokio::test]
async fn bark_melt_non_primary_preserves_cashu_rejection_error() {
    let (public_config, first_private, _) = transport_config();
    let state = federation_route_state_for_private(public_config, first_private).await;
    let config = state.mint.federation_config().expect("federation config");
    let quote_id = QuoteId::new();
    let melt_envelope = config
        .melt_operation(cdk::nuts::MeltRequest::new(
            quote_id.clone(),
            Vec::new(),
            None,
        ))
        .expect("melt envelope");
    let melt_op_id = melt_envelope.operation_id().expect("melt op id");
    let rejected_entry = FederationJournalEntry {
        index: 0,
        operation_id: melt_op_id,
        envelope: melt_envelope.clone(),
        conflict_keys: melt_envelope.operation.conflict_keys(),
        previous_order_digest: FederationJournalDigest::genesis(),
        order_digest: FederationJournalDigest::from_bytes([1; 32]),
        consensus_evidence: None,
        application: FederationApplicationState::Rejected {
            response: ErrorResponse::new(
                ErrorCode::TokenAlreadySpent,
                "Token already spent".to_string(),
            ),
        },
    };
    let rejected_response = FederationSubmitOperationResponse::from_outcome(
        FederationJournalAppendOutcome::Appended(rejected_entry),
    );
    let node = MockBarkMeltNode {
        mint: Arc::clone(&state.mint),
        incoming_lock: tokio::sync::Mutex::new(()),
        prior_publisher_response: Some(rejected_response),
        submit_envelope_response: None,
    };

    let err = submit_federated_bark_melt_with_plan(&node, melt_envelope, &quote_id)
        .await
        .expect_err("rejected melt must return Cashu error");
    assert!(
        matches!(err, cdk::Error::TokenAlreadySpent),
        "non-primary must preserve structured Cashu rejection error, got: {err:?}"
    );
}

#[tokio::test]
async fn bark_melt_rank0_idempotent_retry_returns_existing_journal_outcome() {
    let (public_config, first_private, _) = transport_config();
    let state = federation_route_state_for_private(public_config, first_private).await;
    let config = state.mint.federation_config().expect("federation config");
    let quote_id = QuoteId::new();
    let melt_envelope = config
        .melt_operation(cdk::nuts::MeltRequest::new(
            quote_id.clone(),
            Vec::new(),
            None,
        ))
        .expect("melt envelope");
    let melt_op_id = melt_envelope.operation_id().expect("melt op id");
    let applied_entry = FederationJournalEntry {
        index: 0,
        operation_id: melt_op_id,
        envelope: melt_envelope.clone(),
        conflict_keys: melt_envelope.operation.conflict_keys(),
        previous_order_digest: FederationJournalDigest::genesis(),
        order_digest: FederationJournalDigest::from_bytes([1; 32]),
        consensus_evidence: None,
        application: FederationApplicationState::Applied {},
    };
    let mut tx = state
        .mint
        .localstore()
        .begin_transaction()
        .await
        .expect("begin tx");
    tx.add_federation_journal_entry(&applied_entry)
        .await
        .expect("persist applied melt entry");
    tx.commit().await.expect("commit applied melt entry");

    let node = MockBarkMeltNode {
        mint: Arc::clone(&state.mint),
        incoming_lock: tokio::sync::Mutex::new(()),
        prior_publisher_response: None,
        submit_envelope_response: None,
    };

    let response = submit_federated_bark_melt_with_plan(&node, melt_envelope, &quote_id)
        .await
        .expect("idempotent retry on rank-0 must return existing applied melt outcome");
    assert_eq!(
        response.outcome.entry().status(),
        FederationOperationStatus::Applied
    );
    assert_eq!(response.outcome.entry().operation_id, melt_op_id);
}

#[tokio::test]
async fn bark_melt_ordered_successor_group_survives_plan_conflict_when_melt_applies() {
    let (public_config, first_private, _) = transport_config();
    let state = federation_route_state_for_private(public_config, first_private).await;

    // Reserve a conflict key in consensus via an earlier operation.
    let contested_quote = QuoteId::new();
    let winning = mint_quote_envelope(&state, &contested_quote);
    state
        .submit_federation_envelope(winning)
        .await
        .expect("submit winning operation")
        .ensure_accepted()
        .expect("winning operation accepted");

    // Submit a successor group whose predecessor applies cleanly and whose
    // inline successor collides on the already-reserved conflict key.
    let fresh_quote = QuoteId::new();
    let predecessor = mint_quote_envelope(&state, &fresh_quote);
    let config = state.mint.federation_config().expect("federation config");
    let competing_successor = config.mint_quote_operation(
        contested_quote.clone(),
        cdk::mint::MintQuoteRequest::Bolt11(MintQuoteBolt11Request {
            amount: Amount::from(99),
            unit: CurrencyUnit::Sat,
            description: Some("competing".to_string()),
            pubkey: None,
        }),
        cdk::mint::MintQuoteResponse::Bolt11(MintQuoteBolt11Response {
            quote: contested_quote.to_string(),
            request: format!("invoice-competing-{contested_quote}"),
            amount: Some(Amount::from(99)),
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::Known(KnownMethod::Bolt11),
            amount_paid: Amount::ZERO,
            amount_issued: Amount::ZERO,
            updated_at: 0,
            state: MintQuoteState::Unpaid,
            expiry: Some(10_000),
            pubkey: None,
        }),
    );

    let bark_node: &dyn FederatedBarkNode = &state.node;
    let responses = bark_node
        .submit_ordered_successor_group(vec![predecessor, competing_successor])
        .await
        .expect("ordered group must return per-item outcomes even when inline successor loses conflict race");
    assert_eq!(responses.len(), 2);
    assert_eq!(
        responses[0].outcome.entry().status(),
        FederationOperationStatus::Applied,
        "predecessor operation must apply despite competing successor conflict"
    );
    assert!(
        matches!(
            responses[1].outcome.entry().application,
            FederationApplicationState::ConsensusRejected {}
        ),
        "competing successor must be consensus-rejected on the contested conflict key"
    );
}
