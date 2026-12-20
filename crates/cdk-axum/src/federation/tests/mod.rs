use std::sync::Arc;

use bip39::Mnemonic;
use cdk::federation::{
    FederationAlephBftBackupRequest, FederationAlephBftFinalizedItemStatus,
    FederationAlephBftNetworkMessageBatchRequest, FederationAlephBftNetworkMessageRequest,
    FederationAlephBftNetworkMessageResponse, FederationAlephBftUnitPayload,
    FederationConsensusItem, FederationConsensusModuleFact, FederationConsensusRuntime,
    FederationDkgActivationRequest, FederationDkgCeremonyId, FederationDkgSetupMethod,
    FederationDkgTranscript, FederationDkgTranscriptHash, FederationDkgTranscriptSignature,
    FederationError, FederationJournalAppendOutcome, FederationOperationEnvelope,
    FederationOperationId, FederationPaymentObservationPolicy,
    FederationPaymentObservationReportAction, FederationPeerStatusRequest,
    FederationRecoveryBarrier, FederationRestMessageKind, FederationSignedRequest,
    MemberConfigPrivate,
};
use cdk::mint::{MintInput, QuoteId};
use cdk::nuts::nut00::KnownMethod;
use cdk::nuts::{
    CurrencyUnit, MeltQuoteBolt11Request, MeltQuoteBolt11Response, MeltQuoteState, MintRequest,
    PaymentMethod,
};
use cdk::Amount;
use cdk_fake_wallet::{create_fake_invoice, FakeInvoiceDescription};
use cdk_federation::consensus::aleph_bft_network::{
    CdkAlephBftNetworkInboundHandle, CdkAlephBftNetworkPumpConfig,
};
use cdk_federation::consensus::aleph_bft_runtime::{CdkAlephBftActivityHint, CdkAlephBftNetwork};
use cdk_federation::test_support::aleph_bft::Network;
use cdk_federation::test_support::fixtures::*;
use cdk_federation::test_support::parity_scale_codec::Encode;
use cdk_federation::*;
use tower::ServiceExt;

use super::*;
#[cfg(feature = "federation-bdk")]
use crate::auth::AuthHeader;

mod aleph_bft_routes;
mod dkg_setup_routes;
mod dkg_transcript_signature;
mod error_status;
#[cfg(feature = "federation-bdk")]
mod onchain_mint_quote_route;
mod private_operation_route;
mod status;

fn mint_state(node: FederationNode) -> MintState {
    MintState {
        mint: Arc::clone(&node.mint),
        cache: Arc::new(crate::cache::HttpCache::default()),
        node,
    }
}

async fn federation_route_state() -> (MintState, FederationConfig, MemberConfigPrivate) {
    let (node, public_config, peer_private) =
        cdk_federation::test_support::fixtures::federation_route_state().await;
    (mint_state(node), public_config, peer_private)
}

async fn federation_route_state_with_local_private() -> (
    MintState,
    FederationConfig,
    MemberConfigPrivate,
    MemberConfigPrivate,
) {
    let (node, public_config, local_private, peer_private) =
        cdk_federation::test_support::fixtures::federation_route_state_with_local_private().await;
    (mint_state(node), public_config, local_private, peer_private)
}

async fn federation_route_state_three_with_local_private() -> (
    MintState,
    FederationConfig,
    MemberConfigPrivate,
    MemberConfigPrivate,
    MemberConfigPrivate,
) {
    let (node, public_config, first_private, second_private, third_private) =
        cdk_federation::test_support::fixtures::federation_route_state_three_with_local_private()
            .await;
    (
        mint_state(node),
        public_config,
        first_private,
        second_private,
        third_private,
    )
}

async fn federation_route_state_for_private(
    public_config: FederationConfig,
    local_private: MemberConfigPrivate,
) -> MintState {
    mint_state(
        cdk_federation::test_support::fixtures::federation_route_state_for_private(
            public_config,
            local_private,
        )
        .await,
    )
}

async fn federation_route_state_for_private_with_db(
    public_config: FederationConfig,
    local_private: MemberConfigPrivate,
    db: Arc<cdk_sqlite::MintSqliteDatabase>,
    seed: &[u8],
) -> MintState {
    mint_state(
        cdk_federation::test_support::fixtures::federation_route_state_for_private_with_db(
            public_config,
            local_private,
            db,
            seed,
        )
        .await,
    )
}

async fn federation_route_state_for_private_with_db_and_aleph_bft(
    public_config: FederationConfig,
    local_private: MemberConfigPrivate,
    db: Arc<cdk_sqlite::MintSqliteDatabase>,
    seed: &[u8],
) -> MintState {
    mint_state(
        cdk_federation::test_support::fixtures::federation_route_state_for_private_with_db_and_aleph_bft(
            public_config,
            local_private,
            db,
            seed,
        )
        .await,
    )
}

async fn durable_dkg_transcript_fixture() -> (
    MintState,
    FederationConfig,
    MemberConfigPrivate,
    MemberConfigPrivate,
    FederationDkgTranscriptHash,
) {
    let (node, public_config, local_private, peer_private, transcript_hash) =
        cdk_federation::test_support::fixtures::durable_dkg_transcript_fixture().await;
    (
        mint_state(node),
        public_config,
        local_private,
        peer_private,
        transcript_hash,
    )
}

async fn response_error_detail(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body bytes");
    String::from_utf8_lossy(&bytes).to_string()
}
