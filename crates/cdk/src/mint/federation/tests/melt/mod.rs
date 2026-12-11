use cdk_common::database::mint::{
    FederationIndexRange, FederationJournalEntryKey, FederationPaymentObservationSelection,
    FederationSignatureShareKey,
};

use super::super::federation_operation_uuid;
use super::super::helpers;
use super::{address_allocation, transaction_signing, *};
use crate::mint::melt::shared as melt_shared;

mod internal_and_onchain;
mod quotes;
mod rejections;
mod settlement;

/// Reusable single-mint melt test harness with a counting payment processor.
struct FederationMeltTestHarness {
    runtime_config: FederationRuntimeConfig,
    mint: Mint,
    localstore: Arc<MintSqliteDatabase>,
    make_payment_calls: Arc<AtomicUsize>,
    journal: InMemoryFederationJournal,
}

impl FederationMeltTestHarness {
    async fn new() -> Self {
        let runtime_config = runtime_config();
        let (mint, localstore, make_payment_calls) =
            federated_test_mint_with_counting_payment_processor(runtime_config.clone()).await;
        Self {
            runtime_config,
            mint,
            localstore,
            make_payment_calls,
            journal: InMemoryFederationJournal::new(),
        }
    }

    async fn apply_bolt11_quote(&mut self, amount_msat: u64) -> QuoteId {
        let quote = QuoteId::new();
        let quote_entry = appended_entry(
            &mut self.journal,
            melt_quote_op(
                &self.runtime_config,
                quote.clone(),
                pending_melt_quote_request(amount_msat),
            ),
        );
        persist_and_apply_entry(&self.mint, &quote_entry).await;
        quote
    }

    /// Persist a melt operation on `quote`, verify applying it returns an error
    /// matching `assert_error`, and assert no quote/proof/output/payment side
    /// effects were materialized.
    async fn assert_melt_rejected_before_state_changes<F>(
        &mut self,
        quote: &QuoteId,
        inputs: Vec<Proof>,
        outputs: Option<Vec<BlindedMessage>>,
        label: &str,
        assert_error: F,
    ) where
        F: FnOnce(Error),
    {
        let input_ys: Vec<PublicKey> = inputs
            .iter()
            .map(|proof| proof.y().expect("melt input y"))
            .collect();
        let checked_outputs = outputs.clone().unwrap_or_default();
        let melt_entry = appended_entry(
            &mut self.journal,
            self.runtime_config
                .operation_envelope(FederationOperation::Melt(FederationMeltOperation::new(
                    MeltRequest::new(quote.to_string(), inputs, outputs),
                ))),
        );
        persist_journal_entry(&self.localstore, &melt_entry).await;

        let err = self
            .mint
            .apply_federation_journal_entries(std::slice::from_ref(&melt_entry))
            .await
            .expect_err(&format!("{label} must be rejected"));
        assert_error(err);

        assert_rejected_melt_left_no_materialization(
            &self.localstore,
            melt_entry.operation_id,
            quote,
            &input_ys,
            &checked_outputs,
            &self.make_payment_calls,
            label,
        )
        .await;
    }
}
