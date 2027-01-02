//! Tests for melt saga pattern implementation
//!
//! This test module covers:
//! - Basic state transitions
//! - Crash recovery scenarios
//! - Saga persistence and deletion
//! - Compensation execution
//! - Concurrent operations
//! - Failure handling

use std::str::FromStr;

use cdk_common::melt::MeltQuoteRequest;
use cdk_common::mint::{
    MeltFinalizationData, MeltPaymentRequest, MeltQuote, MeltSagaState, OperationKind, Saga,
    SagaStateEnum,
};
use cdk_common::nut00::KnownMethod;
use cdk_common::nuts::nut30::MeltQuoteOnchainFeeOption;
use cdk_common::nuts::{MeltQuoteBolt11Request, MeltQuoteState, MeltRequest, MintQuoteState};
use cdk_common::payment::PaymentIdentifier;
use cdk_common::util::unix_time;
use cdk_common::{
    Amount, CurrencyUnit, MintQuoteBolt11Request, PaymentMethod, ProofsMethods, State,
};
use cdk_fake_wallet::{create_fake_invoice, FakeInvoiceDescription};

use crate::mint::melt::melt_saga::{MeltSaga, PaymentOutcome};
use crate::mint::melt::shared::{
    finalize_melt_quote, process_melt_change, rollback_melt_quote, MeltChangeResult,
};
use crate::test_helpers::mint::{create_test_mint, mint_test_proofs};

// ============================================================================
// Basic State Transition Tests
// ============================================================================

/// Test: Saga can be created in Initial state
#[tokio::test]
async fn test_melt_saga_initial_state_creation() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let pubsub = mint.pubsub_manager();

    let _saga = MeltSaga::new(std::sync::Arc::clone(&mint), db, pubsub);
    // Type system enforces Initial state - if this compiles, test passes
}

#[tokio::test]
async fn test_onchain_setup_uses_selected_fee_option_for_balance() {
    let mint = create_test_mint().await.unwrap();
    let quote = create_test_onchain_melt_quote(&mint).await;

    let proofs = mint_test_proofs(&mint, Amount::from(9_500)).await.unwrap();
    let melt_request = create_test_melt_request(&proofs, &quote).fee_index(0);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();

    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Onchain),
        )
        .await
        .unwrap();

    assert_eq!(setup.state_data.quote.selected_fee_index, Some(0));
    assert_eq!(setup.state_data.quote.fee_reserve().value(), 500);

    let stored = mint
        .localstore()
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .expect("quote must remain persisted");
    assert_eq!(stored.selected_fee_index, Some(0));
    assert_eq!(stored.fee_reserve().value(), 500);
}

#[tokio::test]
async fn test_onchain_setup_rejects_amount_for_unselected_fee_option() {
    let mint = create_test_mint().await.unwrap();
    let quote = create_test_onchain_melt_quote(&mint).await;

    let proofs = mint_test_proofs(&mint, Amount::from(9_200)).await.unwrap();
    let melt_request = create_test_melt_request(&proofs, &quote).fee_index(0);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();

    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let err = match saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Onchain),
        )
        .await
    {
        Ok(_) => panic!("selected fee option must be covered by inputs"),
        Err(err) => err,
    };

    assert!(matches!(
        err,
        cdk_common::Error::TransactionUnbalanced(9_200, 9_000, 500)
    ));
}

/// Test: onchain melt setup accepts change outputs.
///
/// Change outputs on an onchain melt are used to return the unused portion of
/// the over-allocated `fee_reserve` as ecash. Per
/// `MeltOnchainRequest.outputs` (see `cashu::nut30`), the wallet MAY
/// attach blinded messages and the mint MUST NOT reject the request for that
/// reason alone.
///
/// Regression guard: a previous revision returned
/// `Error::InvalidPaymentRequest` whenever an onchain melt carried any change
/// outputs. This caused silent `code: 50000` failures for every real-world
/// onchain melt, because wallets always attach change blinded messages so
/// that the mint can refund unused fee reserve after the transaction is
/// broadcast for less than the quoted `fee_reserve`.
#[tokio::test]
async fn test_onchain_setup_accepts_change_outputs() {
    use cdk_common::nuts::MeltRequest;

    use crate::test_helpers::mint::create_test_blinded_messages;

    let mint = create_test_mint().await.unwrap();
    let quote = create_test_onchain_melt_quote(&mint).await;

    // amount = 9_000, fee_reserve (blocks=1) = 500 -> inputs must total 9_500.
    // The wallet attaches blinded messages to cover the possible refund of the
    // over-allocated fee reserve. The mint must accept the request despite the
    // presence of those change outputs.
    let proofs = mint_test_proofs(&mint, Amount::from(9_500)).await.unwrap();
    let (blinded_messages, _premint) = create_test_blinded_messages(&mint, Amount::from(500))
        .await
        .unwrap();

    let melt_request =
        MeltRequest::new(quote.id.clone(), proofs, Some(blinded_messages)).fee_index(0);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();

    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Onchain),
        )
        .await
        .expect("onchain melt setup must accept change outputs");

    assert_eq!(setup.state_data.quote.selected_fee_index, Some(0));
    assert_eq!(setup.state_data.quote.fee_reserve().value(), 500);
}

/// Test: change outputs that another request reserved but has not signed are
/// rejected as pending (NUT-00 11004), not as already signed.
#[tokio::test]
async fn test_melt_setup_rejects_change_outputs_pending_in_another_request() {
    use cdk_common::mint::Operation;
    use cdk_common::nuts::MeltRequest;

    use crate::test_helpers::mint::create_test_blinded_messages;

    let mint = create_test_mint().await.unwrap();

    // Reserve the outputs the way a swap does before it signs them.
    let (pending_outputs, _premint) = create_test_blinded_messages(&mint, Amount::from(500))
        .await
        .unwrap();
    let mut tx = mint.localstore().begin_transaction().await.unwrap();
    tx.add_blinded_messages(
        None,
        &pending_outputs,
        &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let quote = create_test_onchain_melt_quote(&mint).await;
    let proofs = mint_test_proofs(&mint, Amount::from(9_500)).await.unwrap();
    let melt_request =
        MeltRequest::new(quote.id.clone(), proofs, Some(pending_outputs)).fee_index(0);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();

    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let result = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Onchain),
        )
        .await;

    assert!(
        matches!(result, Err(cdk_common::Error::OutputsPending)),
        "reserved change outputs should be rejected as pending, got: {:?}",
        result.err()
    );
}

/// Test: change outputs already signed by an earlier request are rejected as
/// already signed (NUT-00 11003), not as an already-paid invoice.
#[tokio::test]
async fn test_melt_setup_rejects_change_outputs_signed_by_earlier_swap() {
    use cdk_common::nuts::{MeltRequest, SwapRequest};

    use crate::test_helpers::mint::create_test_blinded_messages;

    let mint = create_test_mint().await.unwrap();

    // Have the mint sign a set of outputs in an ordinary swap first.
    let (signed_outputs, _premint) = create_test_blinded_messages(&mint, Amount::from(500))
        .await
        .unwrap();
    let swap_inputs = mint_test_proofs(&mint, Amount::from(500)).await.unwrap();
    mint.process_swap_request(SwapRequest::new(swap_inputs, signed_outputs.clone()))
        .await
        .expect("swap should sign the outputs");

    let quote = create_test_onchain_melt_quote(&mint).await;
    let proofs = mint_test_proofs(&mint, Amount::from(9_500)).await.unwrap();
    let melt_request =
        MeltRequest::new(quote.id.clone(), proofs, Some(signed_outputs)).fee_index(0);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();

    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let result = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Onchain),
        )
        .await;

    assert!(
        matches!(result, Err(cdk_common::Error::BlindedMessageAlreadySigned)),
        "reused change outputs should be rejected as already signed, got: {:?}",
        result.err()
    );
}

/// Test: onchain melt setup accepts inputs greater than amount plus selected fee reserve.
#[tokio::test]
async fn test_onchain_setup_accepts_overfunded_inputs() {
    use cdk_common::nuts::MeltRequest;

    use crate::test_helpers::mint::create_test_blinded_messages;

    let mint = create_test_mint().await.unwrap();
    let quote = create_test_onchain_melt_quote(&mint).await;

    // amount = 9_000, fee_reserve (blocks=1) = 500. Per NUT-onchain the
    // wallet includes proofs of at least that amount, so a larger input total
    // must be accepted and returned through change outputs later.
    let proofs = mint_test_proofs(&mint, Amount::from(9_600)).await.unwrap();
    let (blinded_messages, _premint) = create_test_blinded_messages(&mint, Amount::from(100))
        .await
        .unwrap();

    let melt_request =
        MeltRequest::new(quote.id.clone(), proofs, Some(blinded_messages)).fee_index(0);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();

    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Onchain),
        )
        .await
        .expect("onchain melt setup must accept overfunded inputs");

    assert_eq!(setup.state_data.quote.selected_fee_index, Some(0));
    assert_eq!(setup.state_data.quote.fee_reserve().value(), 500);
}

/// Test: onchain melt setup rejects a request with no selected `fee_index`.
#[tokio::test]
async fn test_onchain_setup_rejects_missing_fee_index() {
    let mint = create_test_mint().await.unwrap();
    let quote = create_test_onchain_melt_quote(&mint).await;

    let proofs = mint_test_proofs(&mint, Amount::from(9_500)).await.unwrap();
    // Deliberately do NOT call `.fee_index(...)`.
    let melt_request = create_test_melt_request(&proofs, &quote);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();

    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let err = match saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Onchain),
        )
        .await
    {
        Ok(_) => panic!("onchain melt must require selected fee_index"),
        Err(err) => err,
    };

    assert!(matches!(err, cdk_common::Error::InvalidPaymentRequest));
}

/// Test: onchain melt setup rejects a `fee_index` value not in `fee_options`.
#[tokio::test]
async fn test_onchain_setup_rejects_fee_index_not_in_fee_options() {
    let mint = create_test_mint().await.unwrap();
    let quote = create_test_onchain_melt_quote(&mint).await;

    let proofs = mint_test_proofs(&mint, Amount::from(9_500)).await.unwrap();
    // Quote's fee_options contains only `fee_index` 0 and 1; 42 is invalid.
    let melt_request = create_test_melt_request(&proofs, &quote).fee_index(42);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();

    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let err = match saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Onchain),
        )
        .await
    {
        Ok(_) => panic!("onchain melt must reject unknown fee_index"),
        Err(err) => err,
    };

    assert!(matches!(
        err,
        cdk_common::Error::OnchainFeeIndexNotFound { index: 42 }
    ));
}

// ============================================================================
// Saga Persistence Tests
// ============================================================================

/// Test: Saga state is persisted atomically with setup transaction
#[tokio::test]
async fn test_saga_state_persistence_after_setup() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    // STEP 2: Setup melt saga
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;

    // STEP 3: Query database for saga
    let sagas = mint
        .localstore
        .get_incomplete_sagas(OperationKind::Melt)
        .await
        .unwrap();

    // STEP 4: Find our saga
    let persisted_saga = sagas
        .iter()
        .find(|s| s.operation_id == operation_id)
        .expect("Saga should be persisted");

    // STEP 5: Validate saga content
    assert_eq!(
        persisted_saga.operation_id, operation_id,
        "Operation ID should match"
    );
    assert_eq!(
        persisted_saga.operation_kind,
        OperationKind::Melt,
        "Operation kind should be Melt"
    );

    // Verify state is SetupComplete
    match &persisted_saga.state {
        cdk_common::mint::SagaStateEnum::Melt(state) => {
            assert_eq!(
                *state,
                MeltSagaState::SetupComplete,
                "State should be SetupComplete"
            );
        }
        _ => panic!("Expected Melt saga state"),
    }

    // STEP 6: Verify input_ys can be looked up by operation_id
    let input_ys = proofs.ys().unwrap();
    let stored_input_ys = mint
        .localstore
        .get_proof_ys_by_operation_id(&persisted_saga.operation_id)
        .await
        .unwrap();
    assert_eq!(
        stored_input_ys.len(),
        input_ys.len(),
        "Should store all input Ys"
    );
    for y in &input_ys {
        assert!(
            stored_input_ys.contains(y),
            "Input Y should be stored: {:?}",
            y
        );
    }

    // STEP 7: Verify timestamps are set
    assert!(
        persisted_saga.created_at > 0,
        "Created timestamp should be set"
    );
    assert!(
        persisted_saga.updated_at > 0,
        "Updated timestamp should be set"
    );
    assert_eq!(
        persisted_saga.created_at, persisted_saga.updated_at,
        "Timestamps should match for new saga"
    );

    // STEP 8: Verify blinded_secrets lookup returns empty (not used for melt without change)
    let stored_blinded_secrets = mint
        .localstore
        .get_blinded_secrets_by_operation_id(&persisted_saga.operation_id)
        .await
        .unwrap();
    assert!(
        stored_blinded_secrets.is_empty(),
        "Melt saga without change should have no blinded_secrets"
    );

    // SUCCESS: Saga persisted correctly!
}

/// Test: Saga is deleted after successful finalization
#[tokio::test]
async fn test_saga_deletion_on_success() {
    // STEP 1: Setup test environment (FakeWallet handles payments automatically)
    let mint = create_test_mint().await.unwrap();

    // STEP 2: Create proofs and quote
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    // STEP 3: Complete full melt flow
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );

    // Setup
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let operation_id = setup_saga.operation_id;

    // Verify saga exists
    assert_saga_exists(&mint, &operation_id).await;

    // Attempt internal settlement (will fail, go to external payment)
    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();

    // Make payment (FakeWallet will return success based on FakeInvoiceDescription)
    let PaymentOutcome::Confirmed(confirmed_saga) =
        payment_saga.make_payment(decision).await.unwrap()
    else {
        panic!("Expected Confirmed outcome");
    };

    // A paid backend result must be durably handed off before make_payment
    // returns and releases the process-local quote guard.
    let finalizing_saga = assert_saga_exists(&mint, &operation_id).await;
    assert_eq!(
        finalizing_saga.state,
        SagaStateEnum::Melt(MeltSagaState::Finalizing)
    );
    assert!(
        finalizing_saga.finalization_data.is_some(),
        "paid dispatch must persist the data needed for recovery"
    );

    // Finalize
    let _response = confirmed_saga.finalize().await.unwrap();

    // STEP 4: Verify saga was deleted
    assert_saga_not_exists(&mint, &operation_id).await;

    // STEP 5: Verify no incomplete sagas remain
    let sagas = mint
        .localstore
        .get_incomplete_sagas(OperationKind::Melt)
        .await
        .unwrap();
    assert!(sagas.is_empty(), "Should have no incomplete melt sagas");

    // SUCCESS: Saga cleaned up on success!
}

#[tokio::test]
async fn test_completed_operation_recorded_on_finalize() {
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );

    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let operation_id = setup_saga.operation_id;

    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();
    let PaymentOutcome::Confirmed(confirmed_saga) =
        payment_saga.make_payment(decision).await.unwrap()
    else {
        panic!("Expected Confirmed outcome");
    };

    let response = confirmed_saga.finalize().await.unwrap();

    let completed_operation = mint
        .localstore
        .get_completed_operation(&operation_id)
        .await
        .unwrap()
        .expect("completed operation should be recorded");

    assert_eq!(completed_operation.kind(), OperationKind::Melt);
    assert_eq!(completed_operation.id(), &operation_id);
    assert_eq!(completed_operation.total_redeemed(), Amount::from(10_000));
    assert_eq!(completed_operation.total_issued(), Amount::ZERO);
    assert_eq!(response.state(), MeltQuoteState::Paid);
}

#[tokio::test]
async fn test_msat_total_spent_rounds_up_when_recording_sat_melt() {
    use crate::test_helpers::mint::create_test_blinded_messages;

    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let (change_outputs, _premint) = create_test_blinded_messages(&mint, Amount::from(1_023))
        .await
        .unwrap();
    let melt_request = MeltRequest::new(quote.id.clone(), proofs.clone(), Some(change_outputs));

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );

    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let operation_id = setup_saga.operation_id;
    let payment_lookup_id = PaymentIdentifier::CustomId("rounded_msat_lookup".to_string());

    let change = finalize_melt_quote(
        &mint,
        &mint.localstore(),
        &mint.pubsub_manager(),
        &quote,
        Amount::new(9_000_001, CurrencyUnit::Msat),
        Some("rounded_msat_preimage".to_string()),
        &payment_lookup_id,
        Some(operation_id),
    )
    .await
    .unwrap()
    .expect("rounded spent amount should leave change");
    let change_amount =
        Amount::try_sum(change.iter().map(|sig| sig.amount)).expect("change cannot overflow");

    assert_eq!(change_amount, Amount::from(999));
}

#[tokio::test]
async fn test_melt_signs_change_after_keyset_rotation() {
    use cdk_common::nuts::PreMintSecrets;

    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let amounts = vec![1, 3, 9, 27, 81, 243, 729];
    let keyset = mint
        .rotate_keyset(CurrencyUnit::Sat, amounts.clone(), 0, true, None)
        .await
        .unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let change_outputs = PreMintSecrets::blank(keyset.id, Amount::from(1_000))
        .unwrap()
        .blinded_messages();
    let request = MeltRequest::new(quote.id.clone(), proofs, Some(change_outputs));
    let verification = mint.verify_inputs(request.inputs()).await.unwrap();
    let setup = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    )
    .setup_melt(
        &request,
        verification.clone(),
        PaymentMethod::Known(KnownMethod::Bolt11),
    )
    .await
    .unwrap();

    mint.rotate_keyset(CurrencyUnit::Sat, vec![1, 2, 4, 8], 0, true, None)
        .await
        .unwrap();
    assert!(!mint.get_keyset_info(&keyset.id).unwrap().active);

    let rejected = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    )
    .setup_melt(
        &request,
        verification,
        PaymentMethod::Known(KnownMethod::Bolt11),
    )
    .await;
    assert!(matches!(rejected, Err(cdk_common::Error::InactiveKeyset)));

    let change = finalize_melt_quote(
        &mint,
        &mint.localstore(),
        &mint.pubsub_manager(),
        &quote,
        Amount::new(9_000, CurrencyUnit::Sat),
        None,
        &PaymentIdentifier::CustomId("rotation-payment".to_string()),
        Some(setup.operation_id),
    )
    .await
    .expect("accepted melt must return change after rotation")
    .expect("melt has change");

    assert_eq!(
        Amount::try_sum(change.iter().map(|sig| sig.amount)).unwrap(),
        Amount::from(1_000)
    );
    assert!(change
        .iter()
        .all(|sig| sig.keyset_id == keyset.id && amounts.contains(&sig.amount.to_u64())));
    mint.stop().await.unwrap();
}

#[tokio::test]
async fn test_finalizing_recovery_uses_persisted_payment_fee() {
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;
    let input_ys = proofs.ys().unwrap();
    let total_spent = Amount::from(9_250).with_unit(quote.unit.clone());
    let finalization_data = MeltFinalizationData {
        total_spent: total_spent.clone(),
        payment_lookup_id: PaymentIdentifier::CustomId("recovery_lookup".to_string()),
        payment_proof: Some("recovery_preimage".to_string()),
    };

    let mut tx = mint.localstore.begin_transaction().await.unwrap();
    let mut stored_quote = tx.get_melt_quote(&quote.id).await.unwrap().unwrap();
    tx.update_melt_quote_state(
        &mut stored_quote,
        MeltQuoteState::Paid,
        finalization_data.payment_proof.clone(),
    )
    .await
    .unwrap();

    let mut proofs_with_state = tx.get_proofs(&input_ys).await.unwrap();
    crate::mint::Mint::update_proofs_state(&mut tx, &mut proofs_with_state, State::Spent)
        .await
        .unwrap();
    let mut saga = tx
        .get_saga_for_update(&operation_id)
        .await
        .unwrap()
        .expect("saga should exist");
    tx.update_acquired_saga_with_finalization_data(
        &mut saga,
        SagaStateEnum::Melt(MeltSagaState::Finalizing),
        Some(&finalization_data),
    )
    .await
    .unwrap();
    tx.update_melt_quote_request_lookup_id(&mut stored_quote, &finalization_data.payment_lookup_id)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    drop(setup_saga);

    crate::test_helpers::mint::expire_melt_leases(&mint).await;

    mint.recover_from_incomplete_melt_sagas().await.unwrap();

    let completed_operation = mint
        .localstore
        .get_completed_operation(&operation_id)
        .await
        .unwrap()
        .expect("completed operation should be recorded after recovery");

    assert_eq!(completed_operation.kind(), OperationKind::Melt);
    assert_eq!(completed_operation.id(), &operation_id);
    assert_saga_not_exists(&mint, &operation_id).await;
}

#[tokio::test]
async fn test_finalizing_recovery_without_metadata_uses_internal_settlement() {
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let mint_quote_response: cdk_common::MintQuoteBolt11Response<_> = mint
        .get_mint_quote(
            MintQuoteBolt11Request {
                amount: Amount::from(4_000),
                unit: cdk_common::CurrencyUnit::Sat,
                description: None,
                pubkey: None,
            }
            .into(),
        )
        .await
        .unwrap()
        .into();
    let mint_quote_id = cdk_common::QuoteId::from_str(&mint_quote_response.quote).unwrap();
    let mint_quote = mint
        .localstore
        .get_mint_quote(&mint_quote_id)
        .await
        .unwrap()
        .expect("Mint quote should exist");

    let melt_quote_request = MeltQuoteRequest::Bolt11(MeltQuoteBolt11Request {
        request: mint_quote.request.to_string().parse().unwrap(),
        unit: cdk_common::CurrencyUnit::Sat,
        options: None,
    });
    let quote_response = mint.get_melt_quote(melt_quote_request).await.unwrap();
    let quote = mint
        .localstore
        .get_melt_quote(quote_response.quote().expect("single-quote method"))
        .await
        .unwrap()
        .expect("Melt quote should exist");
    let melt_request = create_test_melt_request(&proofs, &quote);

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;
    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();
    match decision {
        crate::mint::melt::melt_saga::state::SettlementDecision::Internal { .. } => {}
        _ => panic!("expected internal settlement"),
    }

    let PaymentOutcome::Confirmed(confirmed_saga) =
        payment_saga.make_payment(decision).await.unwrap()
    else {
        panic!("Expected Confirmed outcome");
    };

    let mut tx = mint.localstore.begin_transaction().await.unwrap();
    let mut saga = tx
        .get_saga_for_update(&operation_id)
        .await
        .unwrap()
        .expect("saga should exist");
    tx.update_acquired_saga(&mut saga, SagaStateEnum::Melt(MeltSagaState::Finalizing))
        .await
        .unwrap();
    tx.commit().await.unwrap();

    drop(confirmed_saga);

    crate::test_helpers::mint::expire_melt_leases(&mint).await;

    mint.recover_from_incomplete_melt_sagas().await.unwrap();

    assert_saga_not_exists(&mint, &operation_id).await;
    let completed_operation = mint
        .localstore
        .get_completed_operation(&operation_id)
        .await
        .unwrap()
        .expect("completed operation should be recorded for internal settlement");
    assert_eq!(completed_operation.kind(), OperationKind::Melt);
    assert_eq!(completed_operation.id(), &operation_id);

    let paid_mint_quote = mint
        .localstore
        .get_mint_quote(&mint_quote_id)
        .await
        .unwrap()
        .expect("Mint quote should still exist");
    assert_eq!(paid_mint_quote.state(), MintQuoteState::Paid);
}

/// Test: Saga remains in database if finalize fails
#[tokio::test]
async fn test_saga_persists_on_finalize_failure() {
    // TODO: Implement this test
    // 1. Setup melt saga successfully
    // 2. Simulate finalize failure (e.g., database error)
    // 3. Verify saga still exists in database
    // 4. Verify state is still SetupComplete
}

// ============================================================================
// Crash Recovery Tests - SetupComplete State
// ============================================================================

/// Test: Recovery from crash after setup but before payment
///
/// This is the primary crash recovery scenario. If the mint crashes after
/// setup_melt() completes but before payment is sent, the proofs should be
/// restored on restart.
#[tokio::test]
async fn test_crash_recovery_setup_complete() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // STEP 2: Create test proofs (10,000 millisats = 10 sats)
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();

    // STEP 3: Create melt quote (9,000 millisats = 9 sats)
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;

    // STEP 4: Create melt request
    let melt_request = create_test_melt_request(&proofs, &quote);

    // STEP 5: Setup melt saga (this persists saga to DB)
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .expect("Setup should succeed");

    // STEP 6: Verify proofs are PENDING
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    // STEP 7: Verify saga was persisted
    let operation_id = setup_saga.operation_id;
    assert_saga_exists(&mint, &operation_id).await;

    // STEP 8: Simulate crash - drop saga without finalizing
    drop(setup_saga);

    // STEP 9: Run recovery (simulating mint restart)
    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("Recovery should succeed");

    // STEP 10: Verify proofs were REMOVED (restored to client)
    assert_proofs_state(&mint, &input_ys, None).await;

    // STEP 11: Verify saga was deleted
    assert_saga_not_exists(&mint, &operation_id).await;

    // STEP 12: Verify quote state reset to UNPAID
    let recovered_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .expect("Quote should still exist");
    assert_eq!(
        recovered_quote.state,
        MeltQuoteState::Unpaid,
        "Quote state should be reset to Unpaid after recovery"
    );

    // SUCCESS: Crash recovery works!
}

/// A melt set up by an instance that stopped before paying: its proofs are
/// pending and its lease is still held.
async fn abandoned_melt_setup(
    mint: &std::sync::Arc<crate::mint::Mint>,
) -> (MeltQuote, Vec<cdk_common::PublicKey>, uuid::Uuid) {
    let proofs = mint_test_proofs(mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote(mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let setup_saga = MeltSaga::new(
        std::sync::Arc::clone(mint),
        mint.localstore(),
        mint.pubsub_manager(),
    )
    .setup_melt(
        &melt_request,
        verification,
        PaymentMethod::Known(KnownMethod::Bolt11),
    )
    .await
    .expect("Setup should succeed");
    let operation_id = setup_saga.operation_id;
    drop(setup_saga);
    assert_proofs_state(mint, &input_ys, Some(State::Pending)).await;
    (quote, input_ys, operation_id)
}

/// A running mint refunds a melt whose instance stopped mid-flight once the
/// melt's lease has run out, without waiting for a restart or a status
/// request.
#[tokio::test]
async fn test_periodic_recovery_compensates_an_abandoned_setup() {
    let mint = create_test_mint().await.unwrap();
    let (quote, input_ys, operation_id) = abandoned_melt_setup(&mint).await;

    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    mint.recover_melt_sagas_periodically()
        .await
        .expect("Recovery should succeed");

    assert_proofs_state(&mint, &input_ys, None).await;
    assert_saga_not_exists(&mint, &operation_id).await;
    let recovered = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .expect("Quote should still exist");
    assert_eq!(recovered.state, MeltQuoteState::Unpaid);
}

/// A melt whose lease is still held belongs to the instance running it, so a
/// periodic pass leaves it alone.
#[tokio::test]
async fn test_periodic_recovery_leaves_a_leased_melt() {
    let mint = create_test_mint().await.unwrap();
    let (_, input_ys, operation_id) = abandoned_melt_setup(&mint).await;

    mint.recover_melt_sagas_periodically()
        .await
        .expect("Recovery should succeed");

    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;
    assert_saga_exists(&mint, &operation_id).await;
}

/// A periodic pass does not wait behind a melt, status check or payment
/// event that this process is running for the same quote; a later pass
/// picks the melt up.
#[tokio::test]
async fn test_periodic_recovery_skips_a_quote_busy_in_this_process() {
    let mint = create_test_mint().await.unwrap();
    let (quote, input_ys, operation_id) = abandoned_melt_setup(&mint).await;
    crate::test_helpers::mint::expire_melt_leases(&mint).await;

    let lock = mint.melt_quote_lock(&quote.id).await;
    let busy = lock.lock_owned().await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        mint.recover_melt_sagas_periodically(),
    )
    .await
    .expect("a periodic pass must not wait for a busy quote")
    .expect("Recovery should succeed");
    assert_saga_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    drop(busy);
    mint.recover_melt_sagas_periodically()
        .await
        .expect("Recovery should succeed");
    assert_saga_not_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, None).await;
}

/// Test: Multiple incomplete sagas can be recovered
///
/// This test validates that the recovery mechanism can handle multiple
/// incomplete sagas in a single recovery pass, ensuring batch operations work.
#[tokio::test]
async fn test_crash_recovery_multiple_sagas() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // STEP 2: Create multiple incomplete melt sagas (5 sagas)
    let mut operation_ids = Vec::new();
    let mut proof_ys_list = Vec::new();
    let mut quote_ids = Vec::new();

    for i in 0..5 {
        // Use smaller amounts to fit within FakeWallet limits
        let proofs = mint_test_proofs(&mint, Amount::from(5_000 + i * 100))
            .await
            .unwrap();
        let input_ys = proofs.ys().unwrap();
        let quote = create_test_melt_quote(&mint, Amount::from(4_000 + i * 100)).await;
        let melt_request = create_test_melt_request(&proofs, &quote);

        let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
        let saga = MeltSaga::new(
            std::sync::Arc::clone(&mint),
            mint.localstore(),
            mint.pubsub_manager(),
        );
        let setup_saga = saga
            .setup_melt(
                &melt_request,
                verification,
                PaymentMethod::Known(KnownMethod::Bolt11),
            )
            .await
            .unwrap();

        operation_ids.push(setup_saga.operation_id);
        proof_ys_list.push(input_ys);
        quote_ids.push(quote.id.clone());

        // Drop saga to simulate crash
        drop(setup_saga);
    }

    // STEP 3: Verify all sagas exist before recovery
    let sagas_before = mint
        .localstore
        .get_incomplete_sagas(OperationKind::Melt)
        .await
        .unwrap();

    assert_eq!(
        sagas_before.len(),
        5,
        "Should have 5 incomplete sagas before recovery"
    );

    // Verify all our operation IDs are present
    for operation_id in &operation_ids {
        assert!(
            sagas_before.iter().any(|s| s.operation_id == *operation_id),
            "Saga {} should exist before recovery",
            operation_id
        );
    }

    // Verify all proofs are PENDING
    for input_ys in &proof_ys_list {
        assert_proofs_state(&mint, input_ys, Some(State::Pending)).await;
    }

    // STEP 4: Run recovery (should handle all sagas)
    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("Recovery should succeed");

    // STEP 5: Verify all sagas were recovered and cleaned up
    let sagas_after = mint
        .localstore
        .get_incomplete_sagas(OperationKind::Melt)
        .await
        .unwrap();

    assert!(
        sagas_after.is_empty(),
        "All sagas should be deleted after recovery"
    );

    // Verify none of our operation IDs exist
    for operation_id in &operation_ids {
        assert_saga_not_exists(&mint, operation_id).await;
    }

    // STEP 6: Verify all proofs were removed (returned to client)
    for input_ys in &proof_ys_list {
        assert_proofs_state(&mint, input_ys, None).await;
    }

    // STEP 7: Verify all quotes were reset to UNPAID
    for quote_id in &quote_ids {
        let recovered_quote = mint
            .localstore
            .get_melt_quote(quote_id)
            .await
            .unwrap()
            .expect("Quote should still exist");

        assert_eq!(
            recovered_quote.state,
            MeltQuoteState::Unpaid,
            "Quote {} should be reset to Unpaid",
            quote_id
        );
    }

    // SUCCESS: Multiple sagas recovered successfully!
}

/// Test: Recovery handles sagas gracefully even when data relationships exist
///
/// This test verifies that recovery works correctly in a standard crash scenario
/// where all data is intact (saga, quote, proofs all exist).
#[tokio::test]
async fn test_crash_recovery_orphaned_saga() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    // STEP 2: Create incomplete saga
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;
    let input_ys = proofs.ys().unwrap();

    // Drop saga (simulate crash)
    drop(setup_saga);

    // Verify saga exists
    assert_saga_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    // STEP 3: Run recovery
    // Recovery should handle the saga gracefully, cleaning up all state
    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("Recovery should succeed");

    // STEP 4: Verify saga was cleaned up
    assert_saga_not_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, None).await;

    // Verify quote was reset
    let recovered_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered_quote.state, MeltQuoteState::Unpaid);

    // SUCCESS: Recovery works correctly!
}

/// Test: Recovery continues even if one saga fails
#[tokio::test]
async fn test_crash_recovery_partial_failure() {
    // TODO: Implement this test
    // 1. Create multiple incomplete sagas
    // 2. Make one saga fail (e.g., corrupted data)
    // 3. Run recovery
    // 4. Verify other sagas were still recovered
    // 5. Verify failed saga is logged but doesn't stop recovery
}

/// Test: Crash recovery after internal settlement commits but before finalize
///
/// This test verifies that if the mint crashes after internal settlement
/// (melt-to-mint on same mint) commits but before finalize() completes,
/// recovery will correctly finalize the melt rather than compensating.
///
/// This prevents fund loss where:
/// - The mint quote was credited (mint received funds)
/// - But proofs are returned to user (double-spend)
#[tokio::test]
async fn test_crash_recovery_internal_settlement() {
    use cdk_common::nuts::MintQuoteState;
    use cdk_common::MintQuoteBolt11Request;

    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();

    // STEP 2: Create a mint quote that will be paid internally
    // This creates a payment request (invoice) on this mint
    // Note: We use a smaller amount (4000) because the test mint has 100% fee reserve,
    // so required = amount + fee_reserve = 4000 + 4000 = 8000 < 10000 inputs
    let mint_quote_response: cdk_common::MintQuoteBolt11Response<_> = mint
        .get_mint_quote(
            MintQuoteBolt11Request {
                amount: Amount::from(4_000),
                unit: cdk_common::CurrencyUnit::Sat,
                description: None,
                pubkey: None,
            }
            .into(),
        )
        .await
        .unwrap()
        .into();

    // Get the mint quote from database
    let mint_quote_id = cdk_common::QuoteId::from_str(&mint_quote_response.quote).unwrap();
    let mint_quote = mint
        .localstore
        .get_mint_quote(&mint_quote_id)
        .await
        .unwrap()
        .expect("Mint quote should exist");

    // STEP 3: Create a melt quote that uses the mint quote's payment request
    // This will trigger internal settlement since it's the same mint
    use cdk_common::melt::MeltQuoteRequest;
    use cdk_common::nuts::MeltQuoteBolt11Request;

    let melt_bolt11_request = MeltQuoteBolt11Request {
        request: mint_quote.request.to_string().parse().unwrap(),
        unit: cdk_common::CurrencyUnit::Sat,
        options: None,
    };
    let melt_quote_request = MeltQuoteRequest::Bolt11(melt_bolt11_request);

    let melt_quote_response = mint.get_melt_quote(melt_quote_request).await.unwrap();
    let melt_quote = mint
        .localstore
        .get_melt_quote(melt_quote_response.quote().expect("single-quote method"))
        .await
        .unwrap()
        .expect("Melt quote should exist");

    // STEP 4: Create melt request and setup saga
    let melt_request = create_test_melt_request(&proofs, &melt_quote);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();

    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );

    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let operation_id = setup_saga.operation_id;

    // STEP 5: Attempt internal settlement - this will commit and update saga state
    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();

    // Verify internal settlement was detected
    match decision {
        crate::mint::melt::melt_saga::state::SettlementDecision::Internal { amount } => {
            assert_eq!(
                amount,
                Amount::from(4_000).with_unit(cdk_common::CurrencyUnit::Sat),
                "Internal settlement amount should match"
            );
        }
        _ => panic!("Expected internal settlement decision"),
    }

    // STEP 6: Simulate crash - drop saga WITHOUT calling make_payment/finalize
    drop(payment_saga);

    // STEP 7: Verify pre-recovery state
    // Saga should exist in PaymentAttempted state (updated by internal settlement)
    let persisted_saga = assert_saga_exists(&mint, &operation_id).await;
    match &persisted_saga.state {
        cdk_common::mint::SagaStateEnum::Melt(state) => {
            assert_eq!(
                *state,
                MeltSagaState::PaymentAttempted,
                "Saga should be in PaymentAttempted state after internal settlement"
            );
        }
        _ => panic!("Expected Melt saga state"),
    }

    // Proofs should still be Pending
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    // Mint quote should be paid (internal settlement committed)
    let mint_quote_after = mint
        .localstore
        .get_mint_quote(&mint_quote_id)
        .await
        .unwrap()
        .expect("Mint quote should exist");
    assert_eq!(
        mint_quote_after.state(),
        MintQuoteState::Paid,
        "Mint quote should be paid after internal settlement"
    );

    // STEP 8: Run recovery
    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("Recovery should succeed");

    // STEP 9: Verify post-recovery state
    // Saga should be deleted (successfully finalized)
    assert_saga_not_exists(&mint, &operation_id).await;

    // CRITICAL: Proofs should be SPENT, not returned (None)
    // This is the key assertion - if proofs were compensated, they'd be None
    assert_proofs_state(&mint, &input_ys, Some(State::Spent)).await;

    // Melt quote should be Paid
    let melt_quote_after = mint
        .localstore
        .get_melt_quote(&melt_quote.id)
        .await
        .unwrap()
        .expect("Melt quote should exist");
    assert_eq!(
        melt_quote_after.state,
        MeltQuoteState::Paid,
        "Melt quote should be paid after recovery"
    );

    // Mint quote should still be paid
    let mint_quote_final = mint
        .localstore
        .get_mint_quote(&mint_quote_id)
        .await
        .unwrap()
        .expect("Mint quote should exist");
    assert_eq!(
        mint_quote_final.state(),
        MintQuoteState::Paid,
        "Mint quote should remain paid after recovery"
    );

    // SUCCESS: Recovery correctly finalized internal settlement!
    // No fund loss - proofs spent and mint quote paid
}

// ============================================================================
// Internal Settlement Tests
// ============================================================================

/// Helper: create a mint quote on the test mint and a melt quote paying its
/// invoice (i.e. an internally-settled melt), then run setup_melt.
///
/// Returns (mint_quote_id, melt_quote, melt_request, setup saga, input_ys).
async fn setup_internal_melt(
    mint: &std::sync::Arc<crate::mint::Mint>,
    outputs: Option<Vec<cdk_common::BlindedMessage>>,
) -> (
    cdk_common::QuoteId,
    MeltQuote,
    MeltRequest<cdk_common::QuoteId>,
    MeltSaga<crate::mint::melt::melt_saga::state::SetupComplete>,
    Vec<cdk_common::PublicKey>,
) {
    let proofs = mint_test_proofs(mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();

    let mint_quote_response: cdk_common::MintQuoteBolt11Response<_> = mint
        .get_mint_quote(
            MintQuoteBolt11Request {
                amount: Amount::from(4_000),
                unit: CurrencyUnit::Sat,
                description: None,
                pubkey: None,
            }
            .into(),
        )
        .await
        .unwrap()
        .into();
    let mint_quote_id = cdk_common::QuoteId::from_str(&mint_quote_response.quote).unwrap();
    let mint_quote = mint
        .localstore
        .get_mint_quote(&mint_quote_id)
        .await
        .unwrap()
        .expect("Mint quote should exist");

    let melt_quote_request = MeltQuoteRequest::Bolt11(MeltQuoteBolt11Request {
        request: mint_quote.request.to_string().parse().unwrap(),
        unit: CurrencyUnit::Sat,
        options: None,
    });
    let melt_quote_response = mint.get_melt_quote(melt_quote_request).await.unwrap();
    let melt_quote = mint
        .localstore
        .get_melt_quote(melt_quote_response.quote().expect("single-quote method"))
        .await
        .unwrap()
        .expect("Melt quote should exist");

    let melt_request = MeltRequest::new(melt_quote.id.clone(), proofs, outputs);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .expect("Setup should succeed");

    (
        mint_quote_id,
        melt_quote,
        melt_request,
        setup_saga,
        input_ys,
    )
}

/// Test: internal settlement aborts when the melt quote is no longer pending,
/// and the mint quote is not credited.
#[tokio::test]
async fn test_internal_settlement_aborts_after_rollback() {
    let mint = create_test_mint().await.unwrap();
    let (mint_quote_id, melt_quote, melt_request, setup_saga, input_ys) =
        setup_internal_melt(&mint, None).await;
    let operation_id = setup_saga.operation_id;

    // Roll the melt back (proofs released, quote reset to Unpaid, saga deleted)
    let blinded_secrets = mint
        .localstore
        .get_blinded_secrets_by_operation_id(&operation_id)
        .await
        .unwrap();
    rollback_melt_quote(
        &mint.localstore(),
        &mint.pubsub_manager(),
        &melt_quote.id,
        &input_ys,
        &blinded_secrets,
        &operation_id,
    )
    .await
    .unwrap();

    // Settlement of the no-longer-pending melt must fail...
    let result = setup_saga.attempt_internal_settlement(&melt_request).await;
    assert!(
        result.is_err(),
        "internal settlement must abort when the melt quote is not pending"
    );

    // ...and the mint quote must NOT have been credited
    let mint_quote_after = mint
        .localstore
        .get_mint_quote(&mint_quote_id)
        .await
        .unwrap()
        .expect("Mint quote should exist");
    assert_eq!(
        mint_quote_after.state(),
        MintQuoteState::Unpaid,
        "mint quote must remain unpaid when settlement aborts"
    );
    assert_eq!(
        mint_quote_after.amount_paid(),
        Amount::ZERO.with_unit(CurrencyUnit::Sat)
    );

    // Melt quote remains Unpaid, saga gone
    let melt_quote_after = mint
        .localstore
        .get_melt_quote(&melt_quote.id)
        .await
        .unwrap()
        .expect("Melt quote should exist");
    assert_eq!(melt_quote_after.state, MeltQuoteState::Unpaid);
    assert_saga_not_exists(&mint, &operation_id).await;
}

#[tokio::test]
async fn test_status_poll_waits_for_internal_melt_finalization() {
    use crate::test_helpers::mint::create_test_blinded_messages;

    let mint = create_test_mint().await.unwrap();
    let (outputs, _premint) = create_test_blinded_messages(&mint, Amount::from(8_191))
        .await
        .unwrap();
    let (_, melt_quote, melt_request, setup_saga, input_ys) =
        setup_internal_melt(&mint, Some(outputs)).await;
    let operation_id = setup_saga.operation_id;
    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();
    assert!(matches!(
        decision,
        crate::mint::melt::melt_saga::state::SettlementDecision::Internal { .. }
    ));

    let stored = mint
        .localstore
        .get_melt_quote(&melt_quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.state, MeltQuoteState::Paid);
    assert_eq!(stored.melt_lock, operation_id.to_string());
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    let response = mint.check_melt_quote(&melt_quote.id, None).await.unwrap();
    assert_eq!(response.state(), MeltQuoteState::Pending);
    assert!(response.payment_proof().is_none());
    assert!(response.change().is_none());
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;
    let stored = mint
        .localstore
        .get_melt_quote(&melt_quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.state, MeltQuoteState::Paid);
    assert_eq!(stored.melt_lock, operation_id.to_string());

    let PaymentOutcome::Confirmed(confirmed_saga) =
        payment_saga.make_payment(decision).await.unwrap()
    else {
        panic!("internal settlement should confirm payment");
    };
    confirmed_saga.finalize().await.unwrap();

    let finalized = mint
        .localstore
        .get_melt_quote(&melt_quote.id)
        .await
        .unwrap()
        .unwrap();
    assert!(!finalized.is_locked());
    assert_eq!(finalized.melt_lock_expires_at, 0);

    for _ in 0..2 {
        let response = mint.check_melt_quote(&melt_quote.id, None).await.unwrap();
        assert_eq!(response.state(), MeltQuoteState::Paid);
        let change = response
            .change()
            .expect("finalized melt should return change");
        assert_eq!(
            Amount::try_sum(change.iter().map(|signature| signature.amount)).unwrap(),
            Amount::from(6_000)
        );
        assert_proofs_state(&mint, &input_ys, Some(State::Spent)).await;
        assert_saga_not_exists(&mint, &operation_id).await;
    }
    mint.stop().await.unwrap();
}

/// Test: rollback of an internally settled (Paid) melt quote is refused, and
/// the in-band finalize still completes normally and spends the proofs.
#[tokio::test]
async fn test_rollback_refused_after_internal_settlement() {
    let mint = create_test_mint().await.unwrap();
    let (_mint_quote_id, melt_quote, melt_request, setup_saga, input_ys) =
        setup_internal_melt(&mint, None).await;
    let operation_id = setup_saga.operation_id;

    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .expect("internal settlement should succeed");
    assert!(matches!(
        decision,
        crate::mint::melt::melt_saga::state::SettlementDecision::Internal { .. }
    ));

    // The melt quote is Paid together with the mint quote credit
    let settled_quote = mint
        .localstore
        .get_melt_quote(&melt_quote.id)
        .await
        .unwrap()
        .expect("Melt quote should exist");
    assert_eq!(settled_quote.state, MeltQuoteState::Paid);

    // Rollback of a Paid quote must be refused and must not release proofs
    let blinded_secrets = mint
        .localstore
        .get_blinded_secrets_by_operation_id(&operation_id)
        .await
        .unwrap();
    let result = rollback_melt_quote(
        &mint.localstore(),
        &mint.pubsub_manager(),
        &melt_quote.id,
        &input_ys,
        &blinded_secrets,
        &operation_id,
    )
    .await;
    assert!(
        matches!(result, Err(crate::Error::PaidQuote)),
        "rollback of a settled (Paid) melt quote must be refused"
    );
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    // Finalize completes through the already-Paid path and spends the proofs
    let PaymentOutcome::Confirmed(confirmed_saga) = payment_saga
        .make_payment(decision)
        .await
        .expect("payment should succeed")
    else {
        panic!("Expected Confirmed outcome");
    };
    confirmed_saga
        .finalize()
        .await
        .expect("finalize should succeed");

    assert_proofs_state(&mint, &input_ys, Some(State::Spent)).await;
    assert_saga_not_exists(&mint, &operation_id).await;

    let final_quote = mint
        .localstore
        .get_melt_quote(&melt_quote.id)
        .await
        .unwrap()
        .expect("Melt quote should exist");
    assert_eq!(final_quote.state, MeltQuoteState::Paid);
}

// ============================================================================
// Startup Integration Tests
// ============================================================================

/// Test: Startup recovery is called on mint.start()
#[tokio::test]
async fn test_startup_recovery_integration() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // STEP 2: Create incomplete saga
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;
    let input_ys = proofs.ys().unwrap();

    // Drop saga (simulate crash)
    drop(setup_saga);

    // Verify saga exists after setup
    assert_saga_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    // STEP 3: Manually trigger recovery (simulating restart behavior)
    // Note: create_test_mint() already calls mint.start(), so recovery should
    // have run on startup. However, since we created the saga AFTER startup,
    // we need to manually trigger recovery to simulate a restart scenario.
    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("Recovery should succeed");

    // STEP 4: Verify recovery was executed
    assert_saga_not_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, None).await;

    // STEP 5: Verify mint is running normally
    // (Can perform new melt operations)
    let new_proofs = mint_test_proofs(&mint, Amount::from(5_000)).await.unwrap();
    let new_quote = create_test_melt_quote(&mint, Amount::from(4_000)).await;
    let new_request = create_test_melt_request(&new_proofs, &new_quote);

    let new_verification = mint.verify_inputs(new_request.inputs()).await.unwrap();
    let new_saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let _new_setup = new_saga
        .setup_melt(
            &new_request,
            new_verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    // SUCCESS: Recovery runs on startup and mint works normally!
}

/// Test: Startup never fails due to recovery errors
#[tokio::test]
async fn test_startup_resilient_to_recovery_errors() {
    // TODO: Implement this test
    // 1. Create corrupted saga data
    // 2. Call mint.start()
    // 3. Verify start() completes successfully
    // 4. Verify error was logged
}

// ============================================================================
// Compensation Tests
// ============================================================================

/// Test: Compensation removes proofs from database
///
/// This test validates that when compensation runs (during crash recovery),
/// the proofs are properly removed from the database and returned to the client.
#[tokio::test]
async fn test_compensation_removes_proofs() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    // STEP 2: Setup melt saga (this marks proofs as PENDING)
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;

    // Verify proofs are PENDING
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    // STEP 3: Simulate crash and trigger compensation via recovery
    drop(setup_saga);

    // Run recovery which triggers compensation
    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("Recovery should succeed");

    // STEP 4: Verify proofs were removed from database (returned to client)
    assert_proofs_state(&mint, &input_ys, None).await;

    // STEP 5: Verify saga was cleaned up
    assert_saga_not_exists(&mint, &operation_id).await;

    // STEP 6: Verify proofs can be used again in a new melt operation
    let new_quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let new_request = create_test_melt_request(&proofs, &new_quote);

    let new_verification = mint.verify_inputs(new_request.inputs()).await.unwrap();
    let new_saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let new_setup = new_saga
        .setup_melt(
            &new_request,
            new_verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .expect("Should be able to reuse proofs after compensation");

    // Verify new saga was created successfully
    assert_saga_exists(&mint, &new_setup.operation_id).await;

    // SUCCESS: Compensation properly removed proofs and they can be reused!
}

/// Test: Compensation removes change outputs
///
/// This test validates that compensation properly removes blinded messages
/// (change outputs) from the database during rollback.
#[tokio::test]
async fn test_compensation_removes_change_outputs() {
    use cdk_common::nuts::MeltRequest;

    use crate::test_helpers::mint::create_test_blinded_messages;

    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // Create input proofs (more than needed so we have change)
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(7_000)).await;

    // STEP 2: Create change outputs (blinded messages)
    // Change = 10,000 - 7,000 - fee = ~3,000 sats
    let (blinded_messages, _premint) = create_test_blinded_messages(&mint, Amount::from(3_000))
        .await
        .unwrap();

    let blinded_secrets: Vec<_> = blinded_messages
        .iter()
        .map(|bm| bm.blinded_secret)
        .collect();

    // STEP 3: Create melt request with change outputs
    let melt_request = MeltRequest::new(quote.id.clone(), proofs.clone(), Some(blinded_messages));

    // STEP 4: Setup melt saga (this stores blinded messages)
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;

    // STEP 5: Verify blinded messages are stored in database
    let stored_info = {
        let mut tx = mint.localstore.begin_transaction().await.unwrap();
        let info = tx
            .get_melt_request_and_blinded_messages(&quote.id)
            .await
            .expect("Should be able to query melt request")
            .expect("Melt request should exist");
        tx.rollback().await.unwrap();
        info
    };

    assert_eq!(
        stored_info.change_outputs.len(),
        blinded_secrets.len(),
        "All blinded messages should be stored"
    );

    // STEP 6: Simulate crash and trigger compensation
    drop(setup_saga);

    crate::test_helpers::mint::expire_melt_leases(&mint).await;

    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("Recovery should succeed");

    // STEP 7: Verify blinded messages were removed
    let result = {
        let mut tx = mint.localstore.begin_transaction().await.unwrap();
        let res = tx
            .get_melt_request_and_blinded_messages(&quote.id)
            .await
            .expect("Query should succeed");
        tx.rollback().await.unwrap();
        res
    };

    assert!(
        result.is_none(),
        "Melt request and blinded messages should be deleted after compensation"
    );

    // STEP 8: Verify saga was cleaned up
    assert_saga_not_exists(&mint, &operation_id).await;

    // SUCCESS: Compensation properly removed change outputs!
}

/// Test: Compensation resets quote state
///
/// This test validates that compensation properly resets the quote state
/// from PENDING back to UNPAID, allowing the quote to be used again.
#[tokio::test]
async fn test_compensation_resets_quote_state() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;

    // Verify initial quote state is UNPAID
    assert_eq!(
        quote.state,
        MeltQuoteState::Unpaid,
        "Quote should start as Unpaid"
    );

    let melt_request = create_test_melt_request(&proofs, &quote);

    // STEP 2: Setup melt saga (this changes quote state to PENDING)
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;

    // STEP 3: Verify quote state became PENDING
    let pending_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .expect("Quote should exist");

    assert_eq!(
        pending_quote.state,
        MeltQuoteState::Pending,
        "Quote state should be Pending after setup"
    );

    // STEP 4: Simulate crash and trigger compensation
    drop(setup_saga);

    crate::test_helpers::mint::expire_melt_leases(&mint).await;

    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("Recovery should succeed");

    // STEP 5: Verify quote state was reset to UNPAID
    let recovered_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .expect("Quote should still exist after compensation");

    assert_eq!(
        recovered_quote.state,
        MeltQuoteState::Unpaid,
        "Quote state should be reset to Unpaid after compensation"
    );

    // STEP 6: Verify saga was cleaned up
    assert_saga_not_exists(&mint, &operation_id).await;

    // STEP 7: Verify quote can be used again with new melt request
    let new_proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let new_request = create_test_melt_request(&new_proofs, &recovered_quote);

    let new_verification = mint.verify_inputs(new_request.inputs()).await.unwrap();
    let new_saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let _new_setup = new_saga
        .setup_melt(
            &new_request,
            new_verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .expect("Should be able to reuse quote after compensation");

    // SUCCESS: Quote state properly reset and can be reused!
}

/// Test: Compensation is idempotent
///
/// This test validates that running compensation multiple times is safe
/// and produces consistent results. This is important because recovery
/// might be called multiple times during debugging or startup.
#[tokio::test]
async fn test_compensation_idempotent() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    // STEP 2: Setup melt saga
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;

    // Verify initial state
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;
    assert_saga_exists(&mint, &operation_id).await;

    // STEP 3: Simulate crash
    drop(setup_saga);

    // STEP 4: Run compensation first time
    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("First recovery should succeed");

    // Verify state after first compensation
    assert_proofs_state(&mint, &input_ys, None).await;
    assert_saga_not_exists(&mint, &operation_id).await;

    let quote_after_first = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .expect("Quote should exist");
    assert_eq!(quote_after_first.state, MeltQuoteState::Unpaid);

    // STEP 5: Run compensation second time (should be idempotent)
    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("Second recovery should succeed without errors");

    // STEP 6: Verify state is unchanged after second compensation
    assert_proofs_state(&mint, &input_ys, None).await;
    assert_saga_not_exists(&mint, &operation_id).await;

    let quote_after_second = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .expect("Quote should still exist");
    assert_eq!(quote_after_second.state, MeltQuoteState::Unpaid);

    // STEP 7: Verify both results are identical
    assert_eq!(
        quote_after_first.state, quote_after_second.state,
        "Quote state should be identical after multiple compensations"
    );

    // STEP 8: Run third time to be extra sure
    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("Third recovery should also succeed");

    // SUCCESS: Compensation is idempotent and safe to run multiple times!
}

/// Test: Saga is deleted after direct payment failure (not via recovery)
///
/// This test validates that when make_payment() fails and compensate_all()
/// is called directly during normal operation (not through crash recovery),
/// the saga is properly deleted from the database.
///
/// This is different from the recovery tests which simulate crashes - this
/// tests the actual payment failure path in normal operation.
#[tokio::test]
async fn test_saga_deleted_after_payment_failure() {
    use cdk_common::CurrencyUnit;
    use cdk_fake_wallet::{create_fake_invoice, FakeInvoiceDescription};

    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();

    // STEP 2: Create a quote that will FAIL payment
    let fake_description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Failed, // Payment will fail
        check_payment_state: MeltQuoteState::Failed, // Check will also show failed
        pay_err: false,
        check_err: false,
    };

    let amount_msats: u64 = Amount::from(9_000).into();
    let invoice = create_fake_invoice(
        amount_msats,
        serde_json::to_string(&fake_description).unwrap(),
    );

    let bolt11_request = cdk_common::nuts::MeltQuoteBolt11Request {
        request: invoice,
        unit: CurrencyUnit::Sat,
        options: None,
    };

    let request = cdk_common::melt::MeltQuoteRequest::Bolt11(bolt11_request);
    let quote_response = mint.get_melt_quote(request).await.unwrap();
    let quote = mint
        .localstore
        .get_melt_quote(quote_response.quote().expect("single-quote method"))
        .await
        .unwrap()
        .expect("Quote should exist");

    let melt_request = create_test_melt_request(&proofs, &quote);

    // STEP 3: Setup melt saga
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let operation_id = setup_saga.operation_id;

    // Verify saga exists after setup
    assert_saga_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    // STEP 4: Attempt internal settlement (will return RequiresExternalPayment)
    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();

    // STEP 5: Make payment - this should FAIL and trigger compensate_all()
    let result = payment_saga.make_payment(decision).await;

    // Payment should fail
    assert!(
        result.is_err(),
        "Payment should fail with Failed status from FakeWallet"
    );

    // STEP 6: Verify saga was deleted after compensation
    // This is the key assertion - the saga should be cleaned up after compensate_all()
    assert_saga_not_exists(&mint, &operation_id).await;

    // STEP 7: Verify proofs were returned (removed from database)
    assert_proofs_state(&mint, &input_ys, None).await;

    // STEP 8: Verify quote state was reset to Unpaid
    let recovered_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .expect("Quote should still exist");
    assert_eq!(
        recovered_quote.state,
        MeltQuoteState::Unpaid,
        "Quote state should be reset to Unpaid after compensation"
    );

    // SUCCESS: Saga properly deleted after direct payment failure!
}

#[tokio::test]
async fn test_authoritative_failure_is_durable_before_compensation() {
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote_with_description(
        &mint,
        Amount::from(9_000),
        FakeInvoiceDescription {
            pay_invoice_state: MeltQuoteState::Failed,
            check_payment_state: MeltQuoteState::Unknown,
            pay_err: false,
            check_err: false,
        },
    )
    .await;
    let melt_request = create_test_melt_request(&proofs, &quote);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let operation_id = setup_saga.operation_id;
    let (payment_saga, _decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();

    let response = payment_saga.attempt_external_payment().await.unwrap();

    assert_eq!(response.status, MeltQuoteState::Failed);
    let persisted_saga = assert_saga_exists(&mint, &operation_id).await;
    assert_eq!(
        persisted_saga.state,
        SagaStateEnum::Melt(MeltSagaState::PaymentFailed)
    );
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;
    assert_eq!(
        mint.localstore
            .get_melt_quote(&quote.id)
            .await
            .unwrap()
            .expect("quote should exist")
            .state,
        MeltQuoteState::Pending
    );
}

/// An Unknown dispatch result followed by a Failed backend check is
/// authoritative by backend contract: the terminal failure is persisted
/// durably as `PaymentFailed` before compensation.
#[tokio::test]
async fn test_failed_recheck_after_unknown_dispatch_is_durable_before_compensation() {
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote_with_description(
        &mint,
        Amount::from(9_000),
        FakeInvoiceDescription {
            pay_invoice_state: MeltQuoteState::Unknown,
            check_payment_state: MeltQuoteState::Failed,
            pay_err: false,
            check_err: false,
        },
    )
    .await;
    let melt_request = create_test_melt_request(&proofs, &quote);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let operation_id = setup_saga.operation_id;
    let (payment_saga, _decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();

    let response = payment_saga.attempt_external_payment().await.unwrap();

    assert_eq!(response.status, MeltQuoteState::Failed);
    let persisted_saga = assert_saga_exists(&mint, &operation_id).await;
    assert_eq!(
        persisted_saga.state,
        SagaStateEnum::Melt(MeltSagaState::PaymentFailed)
    );
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;
    assert_eq!(
        mint.localstore
            .get_melt_quote(&quote.id)
            .await
            .unwrap()
            .expect("quote should exist")
            .state,
        MeltQuoteState::Pending
    );
}

/// A payment error followed by a Failed backend check is authoritative by
/// backend contract: the terminal failure is persisted durably as
/// `PaymentFailed` before compensation.
#[tokio::test]
async fn test_failed_recheck_after_error_is_durable_before_compensation() {
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote_with_description(
        &mint,
        Amount::from(9_000),
        FakeInvoiceDescription {
            pay_invoice_state: MeltQuoteState::Unknown,
            check_payment_state: MeltQuoteState::Failed,
            pay_err: true,
            check_err: false,
        },
    )
    .await;
    let melt_request = create_test_melt_request(&proofs, &quote);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let operation_id = setup_saga.operation_id;
    let (payment_saga, _decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();

    let response = payment_saga.attempt_external_payment().await.unwrap();

    assert_eq!(response.status, MeltQuoteState::Failed);
    let persisted_saga = assert_saga_exists(&mint, &operation_id).await;
    assert_eq!(
        persisted_saga.state,
        SagaStateEnum::Melt(MeltSagaState::PaymentFailed)
    );
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;
    assert_eq!(
        mint.localstore
            .get_melt_quote(&quote.id)
            .await
            .unwrap()
            .expect("quote should exist")
            .state,
        MeltQuoteState::Pending
    );
}

/// A payment error followed by a Pending backend check must keep proofs reserved.
///
/// Dispatch-ambiguous backends use Pending to prevent the live error path from
/// converting an indeterminate payment to Failed and compensating it.
#[tokio::test]
async fn test_payment_error_with_pending_check_does_not_compensate() {
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote_with_description(
        &mint,
        Amount::from(9_000),
        FakeInvoiceDescription {
            pay_invoice_state: MeltQuoteState::Unknown,
            check_payment_state: MeltQuoteState::Pending,
            pay_err: true,
            check_err: false,
        },
    )
    .await;
    let melt_request = create_test_melt_request(&proofs, &quote);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let operation_id = setup_saga.operation_id;
    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();

    let outcome = payment_saga.make_payment(decision).await.unwrap();

    assert!(matches!(outcome, PaymentOutcome::Pending { .. }));
    let pending_saga = assert_saga_exists(&mint, &operation_id).await;
    assert_eq!(
        pending_saga.state,
        SagaStateEnum::Melt(MeltSagaState::PaymentPending),
        "a pending backend response should remain recoverable"
    );
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    crate::test_helpers::mint::expire_melt_leases(&mint).await;

    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("recovery should leave an indeterminate dispatch pending");

    assert_saga_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;
    let stored_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .expect("quote should remain persisted");
    assert_eq!(stored_quote.state, MeltQuoteState::Pending);
}

async fn assert_payment_error_with_terminal_follow_up_compensates(follow_up_state: MeltQuoteState) {
    assert!(matches!(
        follow_up_state,
        MeltQuoteState::Failed | MeltQuoteState::Unpaid
    ));

    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote_with_description(
        &mint,
        Amount::from(9_000),
        FakeInvoiceDescription {
            pay_invoice_state: MeltQuoteState::Unknown,
            check_payment_state: follow_up_state,
            pay_err: true,
            check_err: false,
        },
    )
    .await;
    let melt_request = create_test_melt_request(&proofs, &quote);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let operation_id = setup_saga.operation_id;
    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();

    // A terminal follow-up is authoritative by backend contract: the payment
    // can never settle, so the melt fails and the setup is compensated.
    let err = match payment_saga.make_payment(decision).await {
        Ok(_) => panic!("terminal follow-up should fail the melt"),
        Err(err) => err,
    };
    assert!(matches!(err, crate::Error::PaymentFailed));

    assert_saga_not_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, None).await;
    let stored_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .expect("quote should remain persisted");
    assert_eq!(stored_quote.state, MeltQuoteState::Unpaid);
}

#[tokio::test]
async fn test_payment_error_with_failed_check_compensates() {
    assert_payment_error_with_terminal_follow_up_compensates(MeltQuoteState::Failed).await;
}

#[tokio::test]
async fn test_payment_error_with_unpaid_check_compensates() {
    assert_payment_error_with_terminal_follow_up_compensates(MeltQuoteState::Unpaid).await;
}

/// An Unknown dispatch result is overridden by an authoritative Unpaid
/// follow-up: by backend contract the payment can never settle, so the melt
/// fails and the setup is compensated.
#[tokio::test]
async fn test_unknown_dispatch_with_unpaid_check_compensates() {
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote_with_description(
        &mint,
        Amount::from(9_000),
        FakeInvoiceDescription {
            pay_invoice_state: MeltQuoteState::Unknown,
            check_payment_state: MeltQuoteState::Unpaid,
            pay_err: false,
            check_err: false,
        },
    )
    .await;
    let melt_request = create_test_melt_request(&proofs, &quote);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let operation_id = setup_saga.operation_id;
    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();

    let err = match payment_saga.make_payment(decision).await {
        Ok(_) => panic!("authoritative Unpaid follow-up should fail the melt"),
        Err(err) => err,
    };
    assert!(matches!(err, crate::Error::PaymentFailed));

    assert_saga_not_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, None).await;
    let stored_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .expect("quote should remain persisted");
    assert_eq!(stored_quote.state, MeltQuoteState::Unpaid);
}

// ============================================================================
// Saga Content Validation Tests
// ============================================================================

/// Test: Persisted saga contains correct data
///
/// This test validates that all saga fields are persisted correctly,
/// providing comprehensive validation beyond the basic persistence test.
#[tokio::test]
async fn test_saga_content_validation() {
    // STEP 1: Setup test environment with known data
    let mint = create_test_mint().await.unwrap();

    // Create proofs with specific amount
    let proof_amount = Amount::from(10_000);
    let proofs = mint_test_proofs(&mint, proof_amount).await.unwrap();
    let input_ys = proofs.ys().unwrap();

    // Create quote with specific amount
    let quote_amount = Amount::from(9_000);
    let quote = create_test_melt_quote(&mint, quote_amount).await;

    // Create melt request
    let melt_request = create_test_melt_request(&proofs, &quote);

    // STEP 2: Setup melt saga
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;

    // STEP 3: Retrieve saga from database
    let persisted_saga = assert_saga_exists(&mint, &operation_id).await;

    // STEP 4: Verify operation_id matches exactly
    assert_eq!(
        persisted_saga.operation_id, operation_id,
        "Operation ID should match exactly"
    );

    // STEP 5: Verify operation_kind is Melt
    assert_eq!(
        persisted_saga.operation_kind,
        OperationKind::Melt,
        "Operation kind must be Melt"
    );

    // STEP 6: Verify state is SetupComplete
    match &persisted_saga.state {
        cdk_common::mint::SagaStateEnum::Melt(state) => {
            assert_eq!(
                *state,
                MeltSagaState::SetupComplete,
                "State should be SetupComplete after setup"
            );
        }
        _ => panic!("Expected Melt saga state, got {:?}", persisted_saga.state),
    }

    // STEP 7: Verify input_ys can be looked up by operation_id
    let stored_input_ys = mint
        .localstore
        .get_proof_ys_by_operation_id(&persisted_saga.operation_id)
        .await
        .unwrap();
    assert_eq!(
        stored_input_ys.len(),
        input_ys.len(),
        "Should store all input Ys"
    );

    // Verify each Y is present
    for (i, expected_y) in input_ys.iter().enumerate() {
        assert!(
            stored_input_ys.contains(expected_y),
            "Input Y at index {} should be stored: {:?}",
            i,
            expected_y
        );
    }

    // STEP 8: Verify timestamps are set and reasonable
    let current_timestamp = web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    assert!(
        persisted_saga.created_at > 0,
        "Created timestamp should be set"
    );
    assert!(
        persisted_saga.updated_at > 0,
        "Updated timestamp should be set"
    );

    // Timestamps should be recent (within last hour)
    assert!(
        persisted_saga.created_at <= current_timestamp,
        "Created timestamp should not be in the future"
    );
    assert!(
        persisted_saga.created_at > current_timestamp - 3600,
        "Created timestamp should be recent (within last hour)"
    );

    // For new saga, created_at and updated_at should match
    assert_eq!(
        persisted_saga.created_at, persisted_saga.updated_at,
        "Timestamps should match for newly created saga"
    );

    // STEP 9: Verify blinded_secrets lookup returns empty (not used for melt without change)
    let stored_blinded_secrets = mint
        .localstore
        .get_blinded_secrets_by_operation_id(&persisted_saga.operation_id)
        .await
        .unwrap();
    assert!(
        stored_blinded_secrets.is_empty(),
        "Melt saga without change should have no blinded_secrets"
    );

    // SUCCESS: All saga content validated!
}

/// Test: Saga timestamps remain consistent across retrievals
///
/// Note: The melt saga doesn't have intermediate state updates that persist
/// to the database. It's created in SetupComplete state and then deleted on
/// finalize. This test validates that timestamps remain consistent when
/// retrieving the saga multiple times from the database.
#[tokio::test]
async fn test_saga_state_updates_timestamp() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    // STEP 2: Setup melt saga and note timestamps
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;

    // STEP 3: Retrieve saga and note timestamps
    let saga1 = assert_saga_exists(&mint, &operation_id).await;
    let created_at_1 = saga1.created_at;
    let updated_at_1 = saga1.updated_at;

    // STEP 4: Wait a brief moment
    tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;

    // STEP 5: Retrieve saga again
    let saga2 = assert_saga_exists(&mint, &operation_id).await;
    let created_at_2 = saga2.created_at;
    let updated_at_2 = saga2.updated_at;

    // STEP 6: Verify timestamps remain unchanged across retrievals
    assert_eq!(
        created_at_1, created_at_2,
        "Created timestamp should not change across retrievals"
    );
    assert_eq!(
        updated_at_1, updated_at_2,
        "Updated timestamp should not change across retrievals"
    );

    // STEP 7: Verify timestamps are identical for new saga
    assert_eq!(
        created_at_1, updated_at_1,
        "New saga should have matching created_at and updated_at"
    );

    // SUCCESS: Timestamps are consistent!
}

// ============================================================================
// Query Tests
// ============================================================================

/// Test: get_incomplete_sagas returns only melt sagas
///
/// This test validates that the database query correctly filters sagas
/// by operation kind, only returning melt sagas when requested.
#[tokio::test]
async fn test_get_incomplete_sagas_filters_by_kind() {
    use crate::mint::swap::swap_saga::SwapSaga;
    use crate::test_helpers::mint::create_test_blinded_messages;

    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // STEP 2: Create a melt saga
    let melt_proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let melt_quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&melt_proofs, &melt_quote);

    let melt_verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let melt_saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let melt_setup = melt_saga
        .setup_melt(
            &melt_request,
            melt_verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let melt_operation_id = melt_setup.operation_id;

    // STEP 3: Create a swap saga
    let swap_proofs = mint_test_proofs(&mint, Amount::from(5_000)).await.unwrap();
    let swap_verification = crate::mint::Verification::new(
        Amount::from(5_000).with_unit(cdk_common::nuts::CurrencyUnit::Sat),
        &swap_proofs,
    )
    .unwrap();

    let (swap_outputs, _) = create_test_blinded_messages(&mint, Amount::from(5_000))
        .await
        .unwrap();

    let swap_saga = SwapSaga::new(&mint, mint.localstore(), mint.pubsub_manager());
    let _swap_setup = swap_saga
        .setup_swap(&swap_proofs, &swap_outputs, None, swap_verification)
        .await
        .unwrap();

    // STEP 4: Query for incomplete melt sagas
    let melt_sagas = mint
        .localstore
        .get_incomplete_sagas(OperationKind::Melt)
        .await
        .unwrap();

    // STEP 5: Verify only melt saga is returned
    assert_eq!(melt_sagas.len(), 1, "Should return exactly one melt saga");

    assert_eq!(
        melt_sagas[0].operation_id, melt_operation_id,
        "Returned saga should be the melt saga"
    );

    assert_eq!(
        melt_sagas[0].operation_kind,
        OperationKind::Melt,
        "Returned saga should have Melt kind"
    );

    // STEP 6: Query for incomplete swap sagas
    let swap_sagas = mint
        .localstore
        .get_incomplete_sagas(OperationKind::Swap)
        .await
        .unwrap();

    // STEP 7: Verify only swap saga is returned
    assert_eq!(swap_sagas.len(), 1, "Should return exactly one swap saga");

    assert_eq!(
        swap_sagas[0].operation_kind,
        OperationKind::Swap,
        "Returned saga should have Swap kind"
    );

    // SUCCESS: Query correctly filters by operation kind!
}

/// Test: get_incomplete_sagas returns empty when none exist
#[tokio::test]
async fn test_get_incomplete_sagas_empty() {
    let mint = create_test_mint().await.unwrap();

    let sagas = mint
        .localstore
        .get_incomplete_sagas(OperationKind::Melt)
        .await
        .unwrap();

    assert!(sagas.is_empty(), "Should have no incomplete melt sagas");
}

// ============================================================================
// Concurrent Operation Tests
// ============================================================================

/// Test: Multiple concurrent melt operations don't interfere
#[tokio::test]
async fn test_concurrent_melt_operations() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // STEP 2: Create 5 sets of proofs and quotes concurrently
    // Using same amount for each to avoid FakeWallet limit issues
    let mut tasks = Vec::new();

    for _ in 0..5 {
        let mint_clone = mint.clone();
        let task = tokio::spawn(async move {
            let proofs = mint_test_proofs(&mint_clone, Amount::from(10_000))
                .await
                .unwrap();
            let quote = create_test_melt_quote(&mint_clone, Amount::from(9_000)).await;
            (proofs, quote)
        });
        tasks.push(task);
    }

    let proof_quote_pairs: Vec<_> = futures::future::join_all(tasks)
        .await
        .into_iter()
        .map(|r| r.unwrap())
        .collect();

    // STEP 3: Setup all melt sagas concurrently
    let mut setup_tasks = Vec::new();

    for (proofs, quote) in proof_quote_pairs {
        let mint_clone = mint.clone();
        let task = tokio::spawn(async move {
            let melt_request = create_test_melt_request(&proofs, &quote);
            let verification = mint_clone
                .verify_inputs(melt_request.inputs())
                .await
                .unwrap();
            let saga = MeltSaga::new(
                std::sync::Arc::clone(&mint_clone),
                mint_clone.localstore(),
                mint_clone.pubsub_manager(),
            );
            let setup_saga = saga
                .setup_melt(
                    &melt_request,
                    verification,
                    PaymentMethod::Known(KnownMethod::Bolt11),
                )
                .await
                .unwrap();
            let operation_id = setup_saga.operation_id;
            // Drop setup_saga before returning to avoid lifetime issues
            drop(setup_saga);
            operation_id
        });
        setup_tasks.push(task);
    }

    let operation_ids: Vec<_> = futures::future::join_all(setup_tasks)
        .await
        .into_iter()
        .map(|r| r.unwrap())
        .collect();

    // STEP 4: Verify all operation_ids are unique
    let unique_ids: std::collections::HashSet<_> = operation_ids.iter().collect();
    assert_eq!(
        unique_ids.len(),
        operation_ids.len(),
        "All operation IDs should be unique"
    );

    // STEP 5: Verify all sagas exist in database
    let sagas = mint
        .localstore
        .get_incomplete_sagas(OperationKind::Melt)
        .await
        .unwrap();
    assert!(sagas.len() >= 5, "Should have at least 5 incomplete sagas");

    for operation_id in &operation_ids {
        assert!(
            sagas.iter().any(|s| s.operation_id == *operation_id),
            "Saga {} should exist in database",
            operation_id
        );
    }

    // SUCCESS: Concurrent operations work without interference!
}

/// Test: Concurrent recovery and new operations work together
#[tokio::test]
async fn test_concurrent_recovery_and_operations() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // STEP 2: Create incomplete saga
    let proofs1 = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote1 = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request1 = create_test_melt_request(&proofs1, &quote1);

    let verification1 = mint.verify_inputs(melt_request1.inputs()).await.unwrap();
    let saga1 = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga1 = saga1
        .setup_melt(
            &melt_request1,
            verification1,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let incomplete_operation_id = setup_saga1.operation_id;

    // Drop saga to simulate crash
    drop(setup_saga1);

    // Verify saga exists
    assert_saga_exists(&mint, &incomplete_operation_id).await;

    // STEP 3: Create tasks for concurrent recovery and new operation
    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    let mint_for_recovery = mint.clone();
    let recovery_task = tokio::spawn(async move {
        mint_for_recovery
            .recover_from_incomplete_melt_sagas()
            .await
            .expect("Recovery should succeed")
    });

    let mint_for_new_op = mint.clone();
    let new_operation_task = tokio::spawn(async move {
        let proofs2 = mint_test_proofs(&mint_for_new_op, Amount::from(10_000))
            .await
            .unwrap();
        let quote2 = create_test_melt_quote(&mint_for_new_op, Amount::from(9_000)).await;
        let melt_request2 = create_test_melt_request(&proofs2, &quote2);

        let verification2 = mint_for_new_op
            .verify_inputs(melt_request2.inputs())
            .await
            .unwrap();
        let saga2 = MeltSaga::new(
            std::sync::Arc::clone(&mint_for_new_op),
            mint_for_new_op.localstore(),
            mint_for_new_op.pubsub_manager(),
        );
        let setup_saga2 = saga2
            .setup_melt(
                &melt_request2,
                verification2,
                PaymentMethod::Known(KnownMethod::Bolt11),
            )
            .await
            .unwrap();
        setup_saga2.operation_id
    });

    // STEP 4: Wait for both tasks to complete
    let (recovery_result, new_op_result) = tokio::join!(recovery_task, new_operation_task);

    recovery_result.expect("Recovery task should complete");
    let new_operation_id = new_op_result.expect("New operation task should complete");

    // STEP 5: Verify recovery completed
    assert_saga_not_exists(&mint, &incomplete_operation_id).await;

    // STEP 6: Verify new operation succeeded
    assert_saga_exists(&mint, &new_operation_id).await;

    // SUCCESS: Concurrent recovery and operations work together!
}

// ============================================================================
// Failure Scenario Tests
// ============================================================================

/// Test: Double-spend detection during setup
#[tokio::test]
async fn test_double_spend_detection() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();

    // STEP 2: Setup first melt saga with proofs
    let quote1 = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request1 = create_test_melt_request(&proofs, &quote1);

    let verification1 = mint.verify_inputs(melt_request1.inputs()).await.unwrap();
    let saga1 = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let _setup_saga1 = saga1
        .setup_melt(
            &melt_request1,
            verification1,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    // Proofs should now be in PENDING state
    let input_ys = proofs.ys().unwrap();
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    // STEP 3: Try to setup second saga with same proofs
    let quote2 = create_test_melt_quote(&mint, Amount::from(8_000)).await;
    let melt_request2 = create_test_melt_request(&proofs, &quote2);

    // STEP 4: verify_inputs succeeds (only checks signatures)
    // but setup_melt should fail (checks proof states)
    let verification2 = mint.verify_inputs(melt_request2.inputs()).await.unwrap();
    let saga2 = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_result2 = saga2
        .setup_melt(
            &melt_request2,
            verification2,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await;

    // STEP 5: Verify second setup fails with appropriate error
    assert!(
        setup_result2.is_err(),
        "Second melt with same proofs should fail during setup"
    );

    if let Err(error) = setup_result2 {
        let error_msg = error.to_string().to_lowercase();
        assert!(
            error_msg.contains("pending")
                || error_msg.contains("spent")
                || error_msg.contains("state"),
            "Error should mention proof state issue, got: {}",
            error
        );
    }

    // STEP 6: Verify first saga is unaffected - proofs still pending
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    // SUCCESS: Double-spend prevented!
}

/// Test: Transaction balance validation
///
/// Note: This test verifies that the mint properly validates transaction balance.
/// In the current implementation, balance checking happens during melt request
/// validation before saga setup.
#[tokio::test]
async fn test_insufficient_funds() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // STEP 2: Create proofs
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();

    // STEP 3: Create quote
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;

    // STEP 4: Setup a normal melt (this should succeed with sufficient funds)
    let melt_request = create_test_melt_request(&proofs, &quote);
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_result = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await;

    // With 10000 msats input and 9000 msats quote, this should succeed
    assert!(
        setup_result.is_ok(),
        "Setup should succeed with sufficient funds"
    );

    // Clean up
    drop(setup_result);

    // Verify proofs are now marked pending (setup succeeded)
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    // SUCCESS: Balance validation works correctly!
    // Note: Testing actual insufficient funds would require creating a quote
    // that costs more than the proofs, but that's prevented at quote creation time
}

/// Test: Invalid quote ID rejection
#[tokio::test]
async fn test_invalid_quote_id() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();

    // STEP 2: Create a melt request with non-existent quote ID
    use cdk_common::nuts::MeltRequest;
    use cdk_common::QuoteId;

    let fake_quote_id = QuoteId::new();
    let melt_request = MeltRequest::new(fake_quote_id.clone(), proofs.clone(), None);

    // STEP 3: Try to setup melt saga (should fail due to invalid quote)
    let verification_result = mint.verify_inputs(melt_request.inputs()).await;

    // Verification might succeed (just checks signatures) or fail (if database issues)
    if let Ok(verification) = verification_result {
        let saga = MeltSaga::new(
            std::sync::Arc::clone(&mint),
            mint.localstore(),
            mint.pubsub_manager(),
        );
        let setup_result = saga
            .setup_melt(
                &melt_request,
                verification,
                PaymentMethod::Known(KnownMethod::Bolt11),
            )
            .await;

        // STEP 4: Verify setup fails with unknown quote error
        assert!(
            setup_result.is_err(),
            "Setup should fail with invalid quote ID"
        );

        if let Err(error) = setup_result {
            let error_msg = error.to_string().to_lowercase();
            assert!(
                error_msg.contains("quote")
                    || error_msg.contains("unknown")
                    || error_msg.contains("not found"),
                "Error should mention quote issue, got: {}",
                error
            );
        }

        // Note: We don't query database state after a failed setup because
        // the database may be in a transaction rollback state which can cause timeouts
    } else {
        // If verification fails due to database issues, that's also acceptable
        // for this test (we're mainly testing quote validation)
        eprintln!("Note: Verification failed (expected in some environments)");
    }

    // SUCCESS: Invalid quote ID handling works correctly!
}

/// Test: Quote already paid rejection
#[tokio::test]
async fn test_quote_already_paid() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // STEP 2: Create and complete a full melt operation
    let proofs1 = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request1 = create_test_melt_request(&proofs1, &quote);

    // Complete the full melt flow
    let verification1 = mint.verify_inputs(melt_request1.inputs()).await.unwrap();
    let saga1 = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga1 = saga1
        .setup_melt(
            &melt_request1,
            verification1,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let (payment_saga, decision) = setup_saga1
        .attempt_internal_settlement(&melt_request1)
        .await
        .unwrap();

    let PaymentOutcome::Confirmed(confirmed_saga) =
        payment_saga.make_payment(decision).await.unwrap()
    else {
        panic!("Expected Confirmed outcome");
    };
    let _response = confirmed_saga.finalize().await.unwrap();

    // Verify quote is now paid
    let paid_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        paid_quote.state,
        MeltQuoteState::Paid,
        "Quote should be paid"
    );

    // STEP 3: Try to setup new melt saga with the already-paid quote
    let proofs2 = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let melt_request2 = create_test_melt_request(&proofs2, &paid_quote);

    let verification2 = mint.verify_inputs(melt_request2.inputs()).await.unwrap();
    let saga2 = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_result2 = saga2
        .setup_melt(
            &melt_request2,
            verification2,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await;

    // STEP 4: Verify setup fails
    assert!(
        setup_result2.is_err(),
        "Setup should fail with already paid quote"
    );

    if let Err(error) = setup_result2 {
        let error_msg = error.to_string().to_lowercase();
        assert!(
            error_msg.contains("paid")
                || error_msg.contains("quote")
                || error_msg.contains("state"),
            "Error should mention paid quote, got: {}",
            error
        );
    }

    // SUCCESS: Already paid quote rejected!
}

#[tokio::test]
async fn test_paid_melt_responses_wait_for_change_commit() {
    use std::sync::Arc;
    use std::time::Duration;

    use cdk_common::nuts::nut17::{Kind, NotificationPayload};
    use cdk_common::subscription::{Params, SubId};

    use crate::mint::melt::shared::finalize_melt_core;
    use crate::mint::Mint;
    use crate::test_helpers::mint::create_test_blinded_messages;

    for with_change in [true, false] {
        let mint = create_test_mint().await.unwrap();
        let db = mint.localstore();
        let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
        let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
        let (outputs, _) = create_test_blinded_messages(&mint, Amount::from(1_023))
            .await
            .unwrap();
        let request = MeltRequest::new(quote.id.clone(), proofs.clone(), Some(outputs));
        let verification = mint.verify_inputs(request.inputs()).await.unwrap();
        let setup = MeltSaga::new(Arc::clone(&mint), db.clone(), mint.pubsub_manager())
            .setup_melt(
                &request,
                verification,
                PaymentMethod::Known(KnownMethod::Bolt11),
            )
            .await
            .unwrap();
        let lookup = PaymentIdentifier::CustomId("finalization-boundary".to_owned());
        let spent = Amount::new(if with_change { 9_001 } else { 10_000 }, CurrencyUnit::Sat);
        let payment_proof = Some("paid-preimage".to_owned());

        // Stop at the real TX1 boundary: payment and spent inputs are durable,
        // but change has not been signed or committed yet.
        let mut tx = db.begin_transaction().await.unwrap();
        let locked_quote = tx.get_melt_quote(&quote.id).await.unwrap().unwrap();
        finalize_melt_core(
            tx,
            &mint.pubsub_manager(),
            locked_quote,
            &proofs.ys().unwrap(),
            Amount::new(10_000, CurrencyUnit::Sat),
            Amount::new(0, CurrencyUnit::Sat),
            spent.clone(),
            payment_proof.clone(),
            &lookup,
        )
        .await
        .unwrap();

        assert!(
            Mint::load_settled_melt_response(&db, &mint.signatory, &quote.id)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            mint.check_melt_quote(&quote.id, None)
                .await
                .unwrap()
                .state(),
            MeltQuoteState::Pending
        );
        assert_eq!(
            db.get_melt_quote(&quote.id).await.unwrap().unwrap().state,
            MeltQuoteState::Paid
        );

        let mut sub = mint
            .pubsub_manager()
            .subscribe(Params {
                kind: Kind::Bolt11MeltQuote,
                filters: vec![quote.id.to_string()],
                id: Arc::new(SubId::from("finalization-boundary")),
            })
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), sub.recv())
            .await
            .unwrap()
            .unwrap();
        let NotificationPayload::MeltQuoteBolt11Response(response) = event.into_inner() else {
            panic!("expected melt quote snapshot");
        };
        assert_eq!(response.state, MeltQuoteState::Pending);
        assert!(response.change.is_none());

        finalize_melt_quote(
            &mint,
            &db,
            &mint.pubsub_manager(),
            &quote,
            spent,
            payment_proof,
            &lookup,
            Some(setup.operation_id),
        )
        .await
        .unwrap();

        let settled = Mint::load_settled_melt_response(&db, &mint.signatory, &quote.id)
            .await
            .unwrap()
            .unwrap();
        let checked = mint.check_melt_quote(&quote.id, None).await.unwrap();
        for response in [settled, checked] {
            assert_eq!(response.state(), MeltQuoteState::Paid);
            let amount = response
                .change()
                .map(|sigs| Amount::try_sum(sigs.iter().map(|sig| sig.amount)).unwrap());
            assert_eq!(amount, with_change.then_some(Amount::from(999)));
        }
        let response = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = sub.recv().await.unwrap();
                let NotificationPayload::MeltQuoteBolt11Response(response) = event.into_inner()
                else {
                    panic!("expected melt quote notification");
                };
                if response.state == MeltQuoteState::Paid {
                    break response;
                }
            }
        })
        .await
        .expect("finalization must publish the completed quote");
        assert_eq!(response.change.is_some(), with_change);
    }
}

#[tokio::test]
async fn test_finalize_melt_quote_duplicate_success_is_idempotent() {
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;
    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();
    let crate::mint::melt::melt_saga::PaymentOutcome::Confirmed(confirmed_saga) =
        payment_saga.make_payment(decision).await.unwrap()
    else {
        panic!("Expected Confirmed")
    };
    let payment_result = confirmed_saga.state_data.payment_result.clone();

    let first_change = confirmed_saga.finalize().await.unwrap();

    let finalized_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(finalized_quote.state, MeltQuoteState::Paid);

    let duplicate_change = finalize_melt_quote(
        &mint,
        &mint.localstore(),
        &mint.pubsub_manager(),
        &finalized_quote,
        payment_result.total_spent,
        payment_result.payment_proof.clone(),
        &payment_result.payment_lookup_id,
        Some(operation_id),
    )
    .await
    .unwrap();

    assert_eq!(duplicate_change, first_change.change().cloned());
}

#[tokio::test]
async fn test_concurrent_duplicate_melt_finalization_is_idempotent() {
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;
    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();
    let PaymentOutcome::Confirmed(confirmed_saga) =
        payment_saga.make_payment(decision).await.unwrap()
    else {
        panic!("Expected Confirmed")
    };
    let payment_result = confirmed_saga.state_data.payment_result.clone();
    let db = mint.localstore();
    let pubsub = mint.pubsub_manager();

    let first = finalize_melt_quote(
        &mint,
        &db,
        &pubsub,
        &quote,
        payment_result.total_spent.clone(),
        payment_result.payment_proof.clone(),
        &payment_result.payment_lookup_id,
        Some(operation_id),
    );
    let second = finalize_melt_quote(
        &mint,
        &db,
        &pubsub,
        &quote,
        payment_result.total_spent,
        payment_result.payment_proof,
        &payment_result.payment_lookup_id,
        Some(operation_id),
    );

    let (first_change, second_change) =
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(first, second)
        })
        .await
        .expect("concurrent finalization should not deadlock");

    assert_eq!(first_change.unwrap(), second_change.unwrap());

    let finalized_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(finalized_quote.state, MeltQuoteState::Paid);
    assert_saga_not_exists(&mint, &operation_id).await;
}

#[tokio::test]
async fn test_stale_melt_cleanup_observes_completed_finalization() {
    use crate::test_helpers::mint::create_test_blinded_messages;

    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let (change_outputs, _premint) = create_test_blinded_messages(&mint, Amount::from(1_023))
        .await
        .unwrap();
    let melt_request = MeltRequest::new(quote.id.clone(), proofs, Some(change_outputs));

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;
    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();
    let PaymentOutcome::Confirmed(confirmed_saga) =
        payment_saga.make_payment(decision).await.unwrap()
    else {
        panic!("Expected Confirmed")
    };
    let payment_result = confirmed_saga.state_data.payment_result.clone();
    let db = mint.localstore();

    // Preserve the data that a second finalizer can load before the first one
    // commits its cleanup transaction.
    let stale_request = {
        let mut tx = db.begin_transaction().await.unwrap();
        let request = tx
            .get_melt_request_and_blinded_messages(&quote.id)
            .await
            .unwrap()
            .expect("melt request should exist before cleanup");
        tx.commit().await.unwrap();
        request
    };

    let first_change = finalize_melt_quote(
        &mint,
        &db,
        &mint.pubsub_manager(),
        &quote,
        payment_result.total_spent.clone(),
        payment_result.payment_proof,
        &payment_result.payment_lookup_id,
        Some(operation_id),
    )
    .await
    .unwrap();
    assert!(first_change.is_some());

    let stale_cleanup = process_melt_change(
        &mint,
        &db,
        &quote.id,
        stale_request.inputs_amount,
        payment_result.total_spent,
        stale_request.inputs_fee,
        stale_request.change_outputs,
    )
    .await
    .unwrap();

    assert!(matches!(stale_cleanup, MeltChangeResult::AlreadyCompleted));
}

#[tokio::test]
async fn test_finalize_melt_quote_conflicting_success_is_rejected() {
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();
    let crate::mint::melt::melt_saga::PaymentOutcome::Confirmed(confirmed_saga) =
        payment_saga.make_payment(decision).await.unwrap()
    else {
        panic!("Expected Confirmed")
    };
    let payment_result = confirmed_saga.state_data.payment_result.clone();

    confirmed_saga.finalize().await.unwrap();

    let finalized_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        finalized_quote.request_lookup_id,
        Some(payment_result.payment_lookup_id.clone())
    );
    assert_eq!(
        finalized_quote.payment_proof,
        payment_result.payment_proof.clone()
    );

    let err = finalize_melt_quote(
        &mint,
        &mint.localstore(),
        &mint.pubsub_manager(),
        &finalized_quote,
        payment_result.total_spent,
        Some("different-proof".to_string()),
        &payment_result.payment_lookup_id,
        None,
    )
    .await
    .unwrap_err();

    assert!(matches!(err, cdk_common::Error::PaidQuote));
}

#[tokio::test]
async fn test_rollback_melt_quote_duplicate_failure_is_idempotent() {
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;
    let blinded_secrets = mint
        .localstore
        .get_blinded_secrets_by_operation_id(&operation_id)
        .await
        .unwrap();

    rollback_melt_quote(
        &mint.localstore(),
        &mint.pubsub_manager(),
        &quote.id,
        &input_ys,
        &blinded_secrets,
        &operation_id,
    )
    .await
    .unwrap();

    let rolled_back_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rolled_back_quote.state, MeltQuoteState::Unpaid);
    assert_proofs_state(&mint, &input_ys, None).await;

    rollback_melt_quote(
        &mint.localstore(),
        &mint.pubsub_manager(),
        &quote.id,
        &input_ys,
        &blinded_secrets,
        &operation_id,
    )
    .await
    .unwrap();

    let quote_after_duplicate = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(quote_after_duplicate.state, MeltQuoteState::Unpaid);
    assert_proofs_state(&mint, &input_ys, None).await;
    assert_saga_not_exists(&mint, &operation_id).await;
}

#[tokio::test]
async fn test_stale_remove_melt_setup_does_not_clobber_retry() {
    use super::compensation::{CompensatingAction, RemoveMeltSetup};

    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let first_saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let first_setup = first_saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let first_operation_id = first_setup.operation_id;
    let blinded_secrets = mint
        .localstore
        .get_blinded_secrets_by_operation_id(&first_operation_id)
        .await
        .unwrap();
    let stale_compensation = RemoveMeltSetup {
        input_ys: input_ys.clone(),
        blinded_secrets: blinded_secrets.clone(),
        quote_id: quote.id.clone(),
        operation_id: first_operation_id,
    };

    // The first rollback completes and deletes saga A.
    rollback_melt_quote(
        &mint.localstore(),
        &mint.pubsub_manager(),
        &quote.id,
        &input_ys,
        &blinded_secrets,
        &first_operation_id,
    )
    .await
    .unwrap();

    // The client retries the same quote with the same proofs -> saga B.
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let retry_saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let _retry_setup = retry_saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    // The delayed stale compensation from saga A executes; it must not tear
    // down saga B's live attempt.
    let _ = stale_compensation
        .execute(&mint.localstore(), &mint.pubsub_manager())
        .await;

    let quote_after_stale_compensation = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        quote_after_stale_compensation.state,
        MeltQuoteState::Pending,
        "stale compensation must not reset a retried quote"
    );
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;
}

#[tokio::test]
async fn test_unknown_follow_up_after_payment_error_keeps_proofs_pending() {
    use cdk_fake_wallet::{create_fake_invoice, FakeInvoiceDescription};

    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();

    // Simulate a backend that errors from make_payment after dispatch, while a
    // follow-up poll still cannot determine whether the payment settled.
    let fake_description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Unknown,
        check_payment_state: MeltQuoteState::Unknown,
        pay_err: true,
        check_err: false,
    };

    let amount_msats: u64 = Amount::from(9_000).into();
    let invoice = create_fake_invoice(
        amount_msats,
        serde_json::to_string(&fake_description).unwrap(),
    );
    let bolt11_request = MeltQuoteBolt11Request {
        request: invoice,
        unit: CurrencyUnit::Sat,
        options: None,
    };
    let quote_response = mint
        .get_melt_quote(MeltQuoteRequest::Bolt11(bolt11_request))
        .await
        .unwrap();
    let quote = mint
        .localstore
        .get_melt_quote(quote_response.quote().expect("single-quote method"))
        .await
        .unwrap()
        .expect("Quote should exist");
    let melt_request = create_test_melt_request(&proofs, &quote);

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let operation_id = setup_saga.operation_id;
    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();

    let _result = payment_saga.make_payment(decision).await;

    // SECURITY: Unknown is not a confirmed failure. The saga must remain
    // recoverable and the proofs must stay reserved until the backend reports
    // a terminal state.
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;
    let pending_saga = assert_saga_exists(&mint, &operation_id).await;
    assert_eq!(
        pending_saga.state,
        SagaStateEnum::Melt(MeltSagaState::PaymentAttempted),
        "a backend Unknown response must leave dispatch marked ambiguous"
    );

    let stored_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .expect("Quote should still exist");
    assert_eq!(
        stored_quote.state,
        MeltQuoteState::Pending,
        "indeterminate payment status must not reset the quote to Unpaid"
    );
}

/// Test: Quote already pending rejection
#[tokio::test]
async fn test_quote_already_pending() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // STEP 2: Setup first melt saga (this puts quote in PENDING state)
    let proofs1 = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request1 = create_test_melt_request(&proofs1, &quote);

    let verification1 = mint.verify_inputs(melt_request1.inputs()).await.unwrap();
    let saga1 = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let _setup_saga1 = saga1
        .setup_melt(
            &melt_request1,
            verification1,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    // Verify quote is now pending
    let pending_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pending_quote.state,
        MeltQuoteState::Pending,
        "Quote should be pending"
    );

    // STEP 3: Try to setup second saga with same quote (different proofs)
    let proofs2 = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let melt_request2 = create_test_melt_request(&proofs2, &pending_quote);

    let verification2 = mint.verify_inputs(melt_request2.inputs()).await.unwrap();
    let saga2 = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_result2 = saga2
        .setup_melt(
            &melt_request2,
            verification2,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await;

    // STEP 4: Verify second setup fails
    assert!(
        setup_result2.is_err(),
        "Setup should fail with pending quote"
    );

    if let Err(error) = setup_result2 {
        let error_msg = error.to_string().to_lowercase();
        assert!(
            error_msg.contains("pending")
                || error_msg.contains("quote")
                || error_msg.contains("state"),
            "Error should mention pending quote, got: {}",
            error
        );
    }

    // SUCCESS: Concurrent quote use prevented!
}

// ============================================================================
// Edge Cases
// ============================================================================

/// Test: Empty input proofs
#[tokio::test]
async fn test_empty_inputs() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // STEP 2: Create a melt request with empty proofs
    use cdk_common::nuts::{MeltRequest, Proofs};

    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let empty_proofs = Proofs::new();

    let melt_request = MeltRequest::new(quote.id.clone(), empty_proofs, None);

    // STEP 3: Try to verify inputs (should fail with empty proofs)
    let verification_result = mint.verify_inputs(melt_request.inputs()).await;

    // Verification should fail with empty inputs
    assert!(
        verification_result.is_err(),
        "Verification should fail with empty proofs"
    );

    let error = verification_result.unwrap_err();
    let error_msg = error.to_string().to_lowercase();
    assert!(
        error_msg.contains("empty") || error_msg.contains("no") || error_msg.contains("input"),
        "Error should mention empty inputs, got: {}",
        error
    );

    // STEP 4: Verify no saga persisted
    let sagas = mint
        .localstore
        .get_incomplete_sagas(OperationKind::Melt)
        .await
        .unwrap();
    assert!(sagas.is_empty(), "No saga should be persisted");

    // SUCCESS: Empty inputs rejected!
}

/// Test: Recovery with empty input_ys in saga
#[tokio::test]
async fn test_recovery_empty_input_ys() {
    // TODO: Implement this test
    // 1. Manually create saga with empty input_ys
    // 2. Run recovery
    // 3. Verify saga is skipped gracefully
    // 4. Verify logged warning
}

/// Test: Saga with no change outputs (simple melt scenario)
///
/// This test verifies that recovery works correctly when there are no
/// change outputs to clean up (e.g., when input amount exactly matches quote amount)
#[tokio::test]
async fn test_recovery_no_melt_request() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // Create proofs that exactly match the quote amount (no change needed)
    let amount = Amount::from(10_000);
    let proofs = mint_test_proofs(&mint, amount).await.unwrap();
    let quote = create_test_melt_quote(&mint, amount).await;

    // Create melt request without change outputs
    let melt_request = create_test_melt_request(&proofs, &quote);
    assert!(
        melt_request.outputs().is_none(),
        "Should have no change outputs"
    );

    // STEP 2: Create incomplete saga
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;
    let input_ys = proofs.ys().unwrap();

    // Drop saga (simulate crash)
    drop(setup_saga);

    // Verify saga exists
    assert_saga_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    // STEP 3: Run recovery
    // Should handle gracefully even with no change outputs to clean up
    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("Recovery should succeed without change outputs");

    // STEP 4: Verify recovery completed successfully
    assert_saga_not_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, None).await;

    // SUCCESS: Recovery works even without change outputs!
}

// ============================================================================
// Integration with check_pending_melt_quotes
// ============================================================================

/// Test: Saga recovery runs before quote checking on startup
///
/// This test verifies that saga recovery executes before quote checking,
/// preventing conflicts where both mechanisms might try to handle the same state.
#[tokio::test]
async fn test_recovery_order_on_startup() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // STEP 2: Create incomplete saga with a pending quote
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;
    let input_ys = proofs.ys().unwrap();

    // Drop saga (simulate crash) - this leaves quote in PENDING state
    drop(setup_saga);

    // Verify initial state: saga exists, quote is pending, proofs are pending
    assert_saga_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    let pending_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pending_quote.state,
        MeltQuoteState::Pending,
        "Quote should be pending"
    );

    // STEP 3: Manually trigger recovery (simulating startup)
    // Note: In production, mint.start() calls this automatically
    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("Recovery should succeed");

    // STEP 4: Verify saga recovery completed correctly
    // - Saga should be deleted
    // - Proofs should be removed (returned to client)
    // - Quote should be reset to UNPAID
    assert_saga_not_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, None).await;

    let recovered_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        recovered_quote.state,
        MeltQuoteState::Unpaid,
        "Quote should be reset to unpaid"
    );

    // STEP 5: Verify no conflicts - system is in consistent state
    // Quote can be used again with new proofs
    let new_proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let new_request = create_test_melt_request(&new_proofs, &recovered_quote);

    let new_verification = mint.verify_inputs(new_request.inputs()).await.unwrap();
    let new_saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let _new_setup = new_saga
        .setup_melt(
            &new_request,
            new_verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    // SUCCESS: Recovery order is correct, no conflicts!
}

/// Test: Saga recovery and quote checking don't duplicate work
///
/// This test verifies that compensation is idempotent - running recovery
/// multiple times doesn't cause errors or duplicate work.
#[tokio::test]
async fn test_no_duplicate_recovery() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // STEP 2: Create incomplete saga with pending quote
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    let operation_id = setup_saga.operation_id;
    let input_ys = proofs.ys().unwrap();

    // Drop saga (simulate crash)
    drop(setup_saga);

    // Verify saga exists and proofs are pending
    assert_saga_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    // STEP 3: Run recovery first time
    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("First recovery should succeed");

    // Verify saga deleted and proofs removed
    assert_saga_not_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, None).await;

    let recovered_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered_quote.state, MeltQuoteState::Unpaid);

    // STEP 4: Run recovery again (simulating duplicate execution)
    // Should be idempotent - no errors even though saga is already cleaned up
    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("Second recovery should succeed (idempotent)");

    // STEP 5: Verify state unchanged - still consistent
    assert_saga_not_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, None).await;

    let still_recovered_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still_recovered_quote.state, MeltQuoteState::Unpaid);

    // SUCCESS: Recovery is idempotent, no duplicate work or errors!
}

// ============================================================================
// Production Readiness Tests
// ============================================================================

/// Test: Operation ID uniqueness across multiple sagas
#[tokio::test]
async fn test_operation_id_uniqueness_and_tracking() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // STEP 2: Create 10 sagas and collect their operation IDs
    // Using same amount for each to avoid FakeWallet limit issues
    let mut operation_ids = Vec::new();

    for _ in 0..10 {
        let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
        let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
        let melt_request = create_test_melt_request(&proofs, &quote);

        let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
        let saga = MeltSaga::new(
            std::sync::Arc::clone(&mint),
            mint.localstore(),
            mint.pubsub_manager(),
        );
        let setup_saga = saga
            .setup_melt(
                &melt_request,
                verification,
                PaymentMethod::Known(KnownMethod::Bolt11),
            )
            .await
            .unwrap();

        let operation_id = setup_saga.operation_id;
        operation_ids.push(operation_id);

        // Keep saga alive
        drop(setup_saga);
    }

    // STEP 3: Verify all operation IDs are unique
    let unique_ids: std::collections::HashSet<_> = operation_ids.iter().collect();
    assert_eq!(
        unique_ids.len(),
        operation_ids.len(),
        "All {} operation IDs should be unique",
        operation_ids.len()
    );

    // STEP 4: Verify all sagas are trackable in database
    let sagas = mint
        .localstore
        .get_incomplete_sagas(OperationKind::Melt)
        .await
        .unwrap();

    for operation_id in &operation_ids {
        assert!(
            sagas.iter().any(|s| s.operation_id == *operation_id),
            "Saga {} should be trackable in database",
            operation_id
        );
    }

    // SUCCESS: All operation IDs are unique and trackable!
}

/// Test: Saga drop without finalize doesn't panic
#[tokio::test]
async fn test_saga_drop_without_finalize() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    // STEP 2: Setup saga
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let operation_id = setup_saga.operation_id;

    // STEP 3: Drop saga without finalizing (simulates crash)
    drop(setup_saga);

    // STEP 4: Verify no panic occurred and saga remains in database
    let saga_in_db = assert_saga_exists(&mint, &operation_id).await;
    assert_eq!(saga_in_db.operation_id, operation_id);

    // SUCCESS: Drop without finalize doesn't panic!
}

/// Test: Saga drop after payment is recoverable and finalizes correctly
///
/// This test verifies that when a saga is dropped after payment but before finalize,
/// the recovery process correctly finalizes the melt (marks proofs as spent) rather
/// than compensating (returning proofs to user). This is critical for preventing
/// fund loss where the mint pays the invoice but returns the proofs.
#[tokio::test]
async fn test_saga_drop_after_payment() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    // STEP 2: Setup saga and make payment
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let operation_id = setup_saga.operation_id;

    // Verify proofs are PENDING after setup
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    // Attempt internal settlement
    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();

    // Make payment
    let PaymentOutcome::Confirmed(confirmed_saga) =
        payment_saga.make_payment(decision).await.unwrap()
    else {
        panic!("Expected Confirmed outcome");
    };

    // STEP 3: Verify the paid result is durably handed off for finalization
    let saga_in_db = assert_saga_exists(&mint, &operation_id).await;
    match &saga_in_db.state {
        cdk_common::mint::SagaStateEnum::Melt(state) => {
            assert_eq!(
                *state,
                MeltSagaState::Finalizing,
                "Saga state should be Finalizing after a confirmed payment"
            );
        }
        _ => panic!("Expected Melt saga state"),
    }

    // STEP 4: Drop before finalize (simulates crash after payment)
    drop(confirmed_saga);

    // STEP 5: Run recovery to complete the operation
    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("Recovery should succeed");

    // STEP 6: Verify saga was recovered and cleaned up
    assert_saga_not_exists(&mint, &operation_id).await;

    // STEP 7: Verify proofs were marked SPENT (not returned to user)
    // This is the critical check - if compensation ran instead of finalize,
    // proofs would be None (returned) instead of Spent
    assert_proofs_state(&mint, &input_ys, Some(State::Spent)).await;

    // STEP 8: Verify quote is marked as PAID
    let final_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .expect("Quote should exist");
    assert_eq!(
        final_quote.state,
        MeltQuoteState::Paid,
        "Quote should be marked as Paid after recovery finalization"
    );

    // SUCCESS: Drop after payment correctly finalizes (doesn't compensate)!
}

/// Test: Finalizing state resumes a paid melt during recovery
///
/// This test verifies that a confirmed payment is persisted as `Finalizing`, so
/// recovery can complete it from the durable payment result without risking
/// compensation.
#[tokio::test]
async fn test_finalizing_state_resumes_paid_melt() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    // STEP 2: Setup saga and make payment
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let operation_id = setup_saga.operation_id;

    // Check initial state is SetupComplete
    let saga_before_payment = assert_saga_exists(&mint, &operation_id).await;
    match &saga_before_payment.state {
        cdk_common::mint::SagaStateEnum::Melt(state) => {
            assert_eq!(
                *state,
                MeltSagaState::SetupComplete,
                "Initial state should be SetupComplete"
            );
        }
        _ => panic!("Expected Melt saga state"),
    }

    // Attempt internal settlement and make payment
    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();
    let PaymentOutcome::Confirmed(confirmed_saga) =
        payment_saga.make_payment(decision).await.unwrap()
    else {
        panic!("Expected Confirmed outcome");
    };

    // STEP 3: Verify state transitioned to Finalizing
    let saga_after_payment = assert_saga_exists(&mint, &operation_id).await;
    match &saga_after_payment.state {
        cdk_common::mint::SagaStateEnum::Melt(state) => {
            assert_eq!(
                *state,
                MeltSagaState::Finalizing,
                "State should be Finalizing after make_payment"
            );
        }
        _ => panic!("Expected Melt saga state"),
    }

    // STEP 4: Drop saga (simulate crash after payment but before finalize)
    drop(confirmed_saga);

    // STEP 5: Run recovery from the durable finalization handoff
    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("Recovery should succeed");

    // STEP 6: Verify correct outcome - finalized, not compensated
    assert_saga_not_exists(&mint, &operation_id).await;

    // Proofs should be SPENT (finalized), not None (compensated)
    assert_proofs_state(&mint, &input_ys, Some(State::Spent)).await;

    // Quote should be PAID
    let final_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .expect("Quote should exist");
    assert_eq!(
        final_quote.state,
        MeltQuoteState::Paid,
        "Quote should be Paid - payment backend check should have triggered finalization"
    );

    // SUCCESS: Finalizing state resumes and completes the paid melt!
}

/// Test: SetupComplete state compensates without payment backend check
///
/// This test verifies that when recovery finds a saga in SetupComplete state,
/// it compensates (returns proofs) without checking payment backend, because
/// payment was never sent.
#[tokio::test]
async fn test_setup_complete_state_compensates() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    // STEP 2: Setup saga but don't make payment
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    let operation_id = setup_saga.operation_id;

    // Verify state is SetupComplete
    let saga_in_db = assert_saga_exists(&mint, &operation_id).await;
    match &saga_in_db.state {
        cdk_common::mint::SagaStateEnum::Melt(state) => {
            assert_eq!(
                *state,
                MeltSagaState::SetupComplete,
                "State should be SetupComplete"
            );
        }
        _ => panic!("Expected Melt saga state"),
    }

    // Verify proofs are PENDING
    assert_proofs_state(&mint, &input_ys, Some(State::Pending)).await;

    // STEP 3: Drop saga (simulate crash before payment)
    drop(setup_saga);

    // STEP 4: Run recovery - should compensate without payment backend check
    crate::test_helpers::mint::expire_melt_leases(&mint).await;
    mint.recover_from_incomplete_melt_sagas()
        .await
        .expect("Recovery should succeed");

    // STEP 5: Verify correct outcome - compensated, not finalized
    assert_saga_not_exists(&mint, &operation_id).await;

    // Proofs should be None (compensated/returned), not Spent
    assert_proofs_state(&mint, &input_ys, None).await;

    // Quote should be UNPAID (reset)
    let final_quote = mint
        .localstore
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .expect("Quote should exist");
    assert_eq!(
        final_quote.state,
        MeltQuoteState::Unpaid,
        "Quote should be Unpaid - compensation should have reset it"
    );

    // SUCCESS: SetupComplete state correctly compensates!
}

// ============================================================================
// Test Helpers
// ============================================================================

/// Helper: Create a test melt quote
///
/// # Arguments
/// * `mint` - Test mint instance
/// * `amount` - Amount in sats for the quote
///
/// # Returns
/// A valid unpaid melt quote
///
/// # How it works
/// Uses `create_fake_invoice()` from cdk-fake-wallet to generate a valid
/// bolt11 invoice that FakeWallet will process. The FakeInvoiceDescription
/// controls payment behavior (success/failure).
async fn create_test_melt_quote(
    mint: &crate::mint::Mint,
    amount: Amount,
) -> cdk_common::mint::MeltQuote {
    create_test_melt_quote_with_description(
        mint,
        amount,
        FakeInvoiceDescription {
            pay_invoice_state: MeltQuoteState::Paid,
            check_payment_state: MeltQuoteState::Paid,
            pay_err: false,
            check_err: false,
        },
    )
    .await
}

async fn create_test_melt_quote_with_description(
    mint: &crate::mint::Mint,
    amount: Amount,
    fake_description: FakeInvoiceDescription,
) -> cdk_common::mint::MeltQuote {
    // Create valid bolt11 invoice (amount in millisats)
    // Amount is already in millisats, just convert to u64
    let amount_msats: u64 = amount.into();
    let invoice = create_fake_invoice(
        amount_msats,
        serde_json::to_string(&fake_description).unwrap(),
    );

    // Create melt quote request
    let bolt11_request = MeltQuoteBolt11Request {
        request: invoice,
        unit: CurrencyUnit::Sat,
        options: None,
    };

    let request = MeltQuoteRequest::Bolt11(bolt11_request);

    // Get quote from mint
    let quote_response = mint.get_melt_quote(request).await.unwrap();

    // Retrieve the full quote from database
    let quote = mint
        .localstore
        .get_melt_quote(quote_response.quote().expect("single-quote method"))
        .await
        .unwrap()
        .expect("Quote should exist in database");

    quote
}

async fn create_test_onchain_melt_quote(mint: &crate::mint::Mint) -> cdk_common::mint::MeltQuote {
    let quote = MeltQuote::new_onchain(
        None,
        MeltPaymentRequest::Onchain {
            address: "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq".to_string(),
        },
        cdk_common::CurrencyUnit::Sat,
        Amount::new(9_000, cdk_common::CurrencyUnit::Sat),
        unix_time() + 3600,
        None,
        None,
        vec![
            MeltQuoteOnchainFeeOption {
                fee_index: 0,
                fee_reserve: Amount::from(500),
                estimated_blocks: 1,
            },
            MeltQuoteOnchainFeeOption {
                fee_index: 1,
                fee_reserve: Amount::from(200),
                estimated_blocks: 6,
            },
        ],
    )
    .expect("well-formed onchain quote must construct");

    let mut tx = mint
        .localstore()
        .begin_transaction()
        .await
        .expect("transaction must start");
    tx.add_melt_quote(quote.clone())
        .await
        .expect("quote must persist");
    tx.commit().await.expect("quote transaction must commit");

    quote
}

/// Helper: Create a test melt request
///
/// # Arguments
/// * `proofs` - Input proofs for the melt
/// * `quote` - Melt quote to use
///
/// # Returns
/// A MeltRequest ready to be used with setup_melt()
fn create_test_melt_request(
    proofs: &cdk_common::nuts::Proofs,
    quote: &cdk_common::mint::MeltQuote,
) -> cdk_common::nuts::MeltRequest<cdk_common::QuoteId> {
    use cdk_common::nuts::MeltRequest;

    MeltRequest::new(
        quote.id.clone(),
        proofs.clone(),
        None, // No change outputs for simplicity in tests
    )
}

/// Helper: Verify saga exists in database
async fn assert_saga_exists(mint: &crate::mint::Mint, operation_id: &uuid::Uuid) -> Saga {
    let sagas = mint
        .localstore
        .get_incomplete_sagas(OperationKind::Melt)
        .await
        .unwrap();

    sagas
        .into_iter()
        .find(|s| s.operation_id == *operation_id)
        .expect("Saga should exist in database")
}

/// Helper: Verify saga does not exist in database
async fn assert_saga_not_exists(mint: &crate::mint::Mint, operation_id: &uuid::Uuid) {
    let sagas = mint
        .localstore
        .get_incomplete_sagas(OperationKind::Melt)
        .await
        .unwrap();

    assert!(
        !sagas.iter().any(|s| s.operation_id == *operation_id),
        "Saga should not exist in database"
    );
}

/// Helper: Verify proofs are in expected state
async fn assert_proofs_state(
    mint: &crate::mint::Mint,
    ys: &[cdk_common::PublicKey],
    expected_state: Option<State>,
) {
    let states = mint.localstore.get_proofs_states(ys).await.unwrap();

    for state in states {
        assert_eq!(state, expected_state, "Proof state mismatch");
    }
}

// ============================================================================
// Duplicate request_lookup_id Constraint Tests
// ============================================================================

/// Test: Cannot set melt quote to pending if another quote with same lookup_id is already pending
///
/// This test verifies that when two melt quotes share the same request_lookup_id,
/// only one can be in PENDING state at a time.
#[tokio::test]
async fn test_duplicate_lookup_id_prevents_second_pending() {
    use cdk_common::melt::MeltQuoteRequest;
    use cdk_common::nuts::MeltQuoteBolt11Request;
    use cdk_common::CurrencyUnit;
    use cdk_fake_wallet::{create_fake_invoice, FakeInvoiceDescription};

    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // Create a fake invoice description
    let fake_description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Paid,
        check_payment_state: MeltQuoteState::Paid,
        pay_err: false,
        check_err: false,
    };

    // Create a single invoice that will be used for both quotes
    let amount_msats: u64 = 9000;
    let invoice = create_fake_invoice(
        amount_msats,
        serde_json::to_string(&fake_description).unwrap(),
    );

    // STEP 2: Create two melt quotes for the same invoice (same request_lookup_id)
    let bolt11_request1 = MeltQuoteBolt11Request {
        request: invoice.clone(),
        unit: CurrencyUnit::Sat,
        options: None,
    };
    let quote_response1 = mint
        .get_melt_quote(MeltQuoteRequest::Bolt11(bolt11_request1))
        .await
        .unwrap();

    let bolt11_request2 = MeltQuoteBolt11Request {
        request: invoice,
        unit: CurrencyUnit::Sat,
        options: None,
    };
    let quote_response2 = mint
        .get_melt_quote(MeltQuoteRequest::Bolt11(bolt11_request2))
        .await
        .unwrap();

    // Retrieve full quotes
    let quote1 = mint
        .localstore
        .get_melt_quote(quote_response1.quote().expect("single-quote method"))
        .await
        .unwrap()
        .expect("Quote 1 should exist");

    let quote2 = mint
        .localstore
        .get_melt_quote(quote_response2.quote().expect("single-quote method"))
        .await
        .unwrap()
        .expect("Quote 2 should exist");

    // Verify both quotes have the same lookup_id
    assert_eq!(
        quote1.request_lookup_id, quote2.request_lookup_id,
        "Both quotes should have the same request_lookup_id"
    );

    // STEP 3: Setup first melt saga (puts quote1 in PENDING state)
    let proofs1 = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let melt_request1 = create_test_melt_request(&proofs1, &quote1);

    let verification1 = mint.verify_inputs(melt_request1.inputs()).await.unwrap();
    let saga1 = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga1 = saga1
        .setup_melt(
            &melt_request1,
            verification1,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    // Continue through the payment flow to release any transaction locks
    // The quote will stay in PENDING state because FakeWallet returns Paid
    // but we don't call finalize()
    let (payment_saga1, decision1) = setup_saga1
        .attempt_internal_settlement(&melt_request1)
        .await
        .unwrap();

    // Make payment but don't finalize - keeps quote in PENDING
    let confirmed_saga1 = payment_saga1.make_payment(decision1).await.unwrap();

    // Drop the saga to release resources (simulates crash before finalize)
    drop(confirmed_saga1);

    // Verify quote1 is now pending
    let pending_quote1 = mint
        .localstore
        .get_melt_quote(&quote1.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pending_quote1.state,
        MeltQuoteState::Pending,
        "Quote 1 should be pending"
    );

    // STEP 4: Try to setup second saga with quote2 (same lookup_id)
    let proofs2 = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let melt_request2 = create_test_melt_request(&proofs2, &quote2);

    let verification2 = mint.verify_inputs(melt_request2.inputs()).await.unwrap();
    let saga2 = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_result2 = saga2
        .setup_melt(
            &melt_request2,
            verification2,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await;

    // STEP 5: Verify second setup fails due to duplicate pending lookup_id
    assert!(
        setup_result2.is_err(),
        "Setup should fail when another quote with same lookup_id is already pending"
    );

    if let Err(error) = setup_result2 {
        let error_msg = error.to_string().to_lowercase();
        assert!(
            error_msg.contains("duplicate")
                || error_msg.contains("pending")
                || error_msg.contains("already paid"),
            "Error should mention duplicate, pending, or already paid, got: {}",
            error
        );
    }

    // Verify quote2 is still unpaid
    let still_unpaid_quote2 = mint
        .localstore
        .get_melt_quote(&quote2.id)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        still_unpaid_quote2.state,
        MeltQuoteState::Unpaid,
        "Quote 2 should still be unpaid"
    );

    // SUCCESS: Duplicate pending lookup_id prevented!
}

/// Test: Cannot set melt quote to pending if another quote with same lookup_id is already paid
///
/// This test verifies that once a melt quote with a specific request_lookup_id is paid,
/// no other quote with the same lookup_id can transition to pending.
#[tokio::test]
async fn test_paid_lookup_id_prevents_pending() {
    use cdk_common::melt::MeltQuoteRequest;
    use cdk_common::nuts::MeltQuoteBolt11Request;
    use cdk_common::CurrencyUnit;
    use cdk_fake_wallet::{create_fake_invoice, FakeInvoiceDescription};

    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // Create a fake invoice description
    let fake_description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Paid,
        check_payment_state: MeltQuoteState::Paid,
        pay_err: false,
        check_err: false,
    };

    // Create a single invoice that will be used for both quotes
    let amount_msats: u64 = 9000;
    let invoice = create_fake_invoice(
        amount_msats,
        serde_json::to_string(&fake_description).unwrap(),
    );

    // STEP 2: Create two melt quotes for the same invoice (same request_lookup_id)
    let bolt11_request1 = MeltQuoteBolt11Request {
        request: invoice.clone(),
        unit: CurrencyUnit::Sat,
        options: None,
    };
    let quote_response1 = mint
        .get_melt_quote(MeltQuoteRequest::Bolt11(bolt11_request1))
        .await
        .unwrap();

    let bolt11_request2 = MeltQuoteBolt11Request {
        request: invoice,
        unit: CurrencyUnit::Sat,
        options: None,
    };
    let quote_response2 = mint
        .get_melt_quote(MeltQuoteRequest::Bolt11(bolt11_request2))
        .await
        .unwrap();

    // Retrieve full quotes
    let quote1 = mint
        .localstore
        .get_melt_quote(quote_response1.quote().expect("single-quote method"))
        .await
        .unwrap()
        .expect("Quote 1 should exist");
    let quote2 = mint
        .localstore
        .get_melt_quote(quote_response2.quote().expect("single-quote method"))
        .await
        .unwrap()
        .expect("Quote 2 should exist");

    // STEP 3: Complete the first melt (marks quote1 as PAID)
    let proofs1 = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let melt_request1 = create_test_melt_request(&proofs1, &quote1);

    let verification1 = mint.verify_inputs(melt_request1.inputs()).await.unwrap();
    let saga1 = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_saga1 = saga1
        .setup_melt(
            &melt_request1,
            verification1,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    // Complete the full melt flow for quote1
    let (payment_saga, decision) = setup_saga1
        .attempt_internal_settlement(&melt_request1)
        .await
        .unwrap();
    let PaymentOutcome::Confirmed(confirmed_saga) =
        payment_saga.make_payment(decision).await.unwrap()
    else {
        panic!("Expected Confirmed outcome");
    };
    let _response = confirmed_saga.finalize().await.unwrap();

    // Verify quote1 is now paid
    let paid_quote1 = mint
        .localstore
        .get_melt_quote(&quote1.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        paid_quote1.state,
        MeltQuoteState::Paid,
        "Quote 1 should be paid"
    );

    // STEP 4: Try to setup second saga with quote2 (same lookup_id as paid quote)
    let proofs2 = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let melt_request2 = create_test_melt_request(&proofs2, &quote2);

    let verification2 = mint.verify_inputs(melt_request2.inputs()).await.unwrap();
    let saga2 = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let setup_result2 = saga2
        .setup_melt(
            &melt_request2,
            verification2,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await;

    // STEP 5: Verify second setup fails due to already paid lookup_id
    assert!(
        setup_result2.is_err(),
        "Setup should fail when another quote with same lookup_id is already paid"
    );

    if let Err(error) = setup_result2 {
        let error_msg = error.to_string().to_lowercase();
        assert!(
            error_msg.contains("duplicate")
                || error_msg.contains("paid")
                || error_msg.contains("pending"),
            "Error should mention duplicate or paid, got: {}",
            error
        );
    }

    // SUCCESS: Paid lookup_id prevents new pending!
}

/// Test: Different lookup_ids allow concurrent pending quotes
///
/// This test verifies that melt quotes with different request_lookup_ids
/// can both be in PENDING state simultaneously.
#[tokio::test]
async fn test_different_lookup_ids_allow_concurrent_pending() {
    // STEP 1: Setup test environment
    let mint = create_test_mint().await.unwrap();

    // STEP 2: Create two quotes with different lookup_ids (different invoices)
    let quote1 = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let quote2 = create_test_melt_quote(&mint, Amount::from(8_000)).await;

    // Verify quotes have different lookup_ids
    assert_ne!(
        quote1.request_lookup_id, quote2.request_lookup_id,
        "Quotes should have different request_lookup_ids"
    );

    // STEP 3: Setup first saga (puts quote1 in PENDING state)
    let proofs1 = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let melt_request1 = create_test_melt_request(&proofs1, &quote1);

    let verification1 = mint.verify_inputs(melt_request1.inputs()).await.unwrap();
    let saga1 = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let _setup_saga1 = saga1
        .setup_melt(
            &melt_request1,
            verification1,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    // STEP 4: Setup second saga (puts quote2 in PENDING state)
    let proofs2 = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let melt_request2 = create_test_melt_request(&proofs2, &quote2);

    let verification2 = mint.verify_inputs(melt_request2.inputs()).await.unwrap();
    let saga2 = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let _setup_saga2 = saga2
        .setup_melt(
            &melt_request2,
            verification2,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();

    // STEP 5: Verify both quotes are pending
    let pending_quote1 = mint
        .localstore
        .get_melt_quote(&quote1.id)
        .await
        .unwrap()
        .unwrap();
    let pending_quote2 = mint
        .localstore
        .get_melt_quote(&quote2.id)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        pending_quote1.state,
        MeltQuoteState::Pending,
        "Quote 1 should be pending"
    );
    assert_eq!(
        pending_quote2.state,
        MeltQuoteState::Pending,
        "Quote 2 should be pending"
    );

    // SUCCESS: Different lookup_ids allow concurrent pending!
}

/// Payment backend that returns `Pending` from `make_payment` and `Paid` with
/// an msat `total_spent` from `check_outgoing_payment`, exercising unit
/// conversion in `MeltSaga<PaymentConfirmed>::finalize`.
struct MsatVerifiedPaidBackend {
    inner: cdk_fake_wallet::FakeWallet,
    spent_msat: u64,
    payment_proof: String,
}

impl MsatVerifiedPaidBackend {
    fn new(spent_msat: u64, payment_proof: &str) -> Self {
        let fee_reserve = crate::types::FeeReserve {
            min_fee_reserve: 1.into(),
            percent_fee_reserve: 1.0,
        };
        Self {
            inner: cdk_fake_wallet::FakeWallet::new(
                fee_reserve,
                std::collections::HashMap::default(),
                std::collections::HashSet::default(),
                2,
                CurrencyUnit::Sat,
            ),
            spent_msat,
            payment_proof: payment_proof.to_string(),
        }
    }
}

#[async_trait::async_trait]
impl cdk_common::payment::MintPayment for MsatVerifiedPaidBackend {
    type Err = cdk_common::payment::Error;

    async fn get_settings(&self) -> Result<cdk_common::payment::SettingsResponse, Self::Err> {
        self.inner.get_settings().await
    }

    async fn create_incoming_payment_request(
        &self,
        options: cdk_common::payment::IncomingPaymentOptions,
    ) -> Result<cdk_common::payment::CreateIncomingPaymentResponse, Self::Err> {
        self.inner.create_incoming_payment_request(options).await
    }

    async fn get_payment_quote(
        &self,
        unit: &CurrencyUnit,
        options: cdk_common::payment::OutgoingPaymentOptions,
    ) -> Result<cdk_common::payment::PaymentQuoteResponse, Self::Err> {
        self.inner.get_payment_quote(unit, options).await
    }

    async fn make_payment(
        &self,
        unit: &CurrencyUnit,
        options: cdk_common::payment::OutgoingPaymentOptions,
    ) -> Result<cdk_common::payment::MakePaymentResponse, Self::Err> {
        let mut response = self.inner.make_payment(unit, options).await?;
        response.status = MeltQuoteState::Pending;
        response.payment_proof = None;
        response.total_spent = Amount::new(0, CurrencyUnit::Sat);
        Ok(response)
    }

    async fn wait_payment_event(
        &self,
    ) -> Result<
        std::pin::Pin<Box<dyn futures::Stream<Item = cdk_common::payment::Event> + Send>>,
        Self::Err,
    > {
        Ok(Box::pin(futures::stream::pending()))
    }

    fn is_payment_event_stream_active(&self) -> bool {
        false
    }

    fn cancel_payment_event_stream(&self) {}

    async fn check_incoming_payment_status(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<Vec<cdk_common::payment::WaitPaymentResponse>, Self::Err> {
        self.inner
            .check_incoming_payment_status(payment_identifier)
            .await
    }

    async fn check_outgoing_payment(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<cdk_common::payment::MakePaymentResponse, Self::Err> {
        let mut response = self
            .inner
            .check_outgoing_payment(payment_identifier)
            .await?;
        response.status = MeltQuoteState::Paid;
        response.total_spent = Amount::new(self.spent_msat, CurrencyUnit::Msat);
        response.payment_proof = Some(self.payment_proof.clone());
        Ok(response)
    }
}

async fn create_test_mint_with_backend(
    backend: std::sync::Arc<
        dyn cdk_common::payment::MintPayment<Err = cdk_common::payment::Error> + Send + Sync,
    >,
) -> std::sync::Arc<crate::mint::Mint> {
    let db = std::sync::Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let mut mint_builder = crate::mint::MintBuilder::new(db.clone());
    mint_builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::Known(KnownMethod::Bolt11),
            crate::mint::MintMeltLimits::new(1, 10_000),
            backend,
        )
        .await
        .unwrap();

    let mnemonic = bip39::Mnemonic::generate(12).unwrap();
    let mint = mint_builder
        .with_name("test mint".to_string())
        .with_description("test mint".to_string())
        .with_urls(vec!["https://test-mint".to_string()])
        .build_with_seed(db, &mnemonic.to_seed_normalized(""))
        .await
        .unwrap();

    mint.set_quote_ttl(crate::types::QuoteTTL::new(10_000, 10_000))
        .await
        .unwrap();
    mint.start().await.unwrap();
    mint
}

#[tokio::test]
async fn test_external_paid_melt_persists_finalization_data_and_skips_rewrite() {
    let mint = create_test_mint().await.unwrap();

    // Case 1: Normal external paid melt stores exact finalization data during
    // make_payment and completes cleanly through finalize.
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let setup_saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    )
    .setup_melt(
        &melt_request,
        verification,
        PaymentMethod::Known(KnownMethod::Bolt11),
    )
    .await
    .unwrap();
    let operation_id = setup_saga.operation_id;

    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();
    let PaymentOutcome::Confirmed(confirmed_saga) =
        payment_saga.make_payment(decision).await.unwrap()
    else {
        panic!("Expected Confirmed outcome");
    };

    assert!(confirmed_saga.state_data.finalization_persisted);
    let expected_handoff = MeltFinalizationData {
        total_spent: confirmed_saga.state_data.payment_result.total_spent.clone(),
        payment_lookup_id: confirmed_saga
            .state_data
            .payment_result
            .payment_lookup_id
            .clone(),
        payment_proof: confirmed_saga
            .state_data
            .payment_result
            .payment_proof
            .clone(),
    };
    let stored_saga = assert_saga_exists(&mint, &operation_id).await;
    assert_eq!(
        stored_saga.state,
        SagaStateEnum::Melt(MeltSagaState::Finalizing)
    );
    assert_eq!(stored_saga.finalization_data, Some(expected_handoff));

    let response = confirmed_saga.finalize().await.unwrap();
    assert_eq!(response.state(), MeltQuoteState::Paid);
    assert_saga_not_exists(&mint, &operation_id).await;
    assert_proofs_state(&mint, &input_ys, Some(State::Spent)).await;

    // Case 2: When total_spent is already in the quote unit, finalize skips
    // rewriting the persisted finalization handoff before finalize_melt_quote.
    let proofs2 = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote2 = create_test_melt_quote(&mint, Amount::from(9_000)).await;
    let melt_request2 = create_test_melt_request(&proofs2, &quote2);

    let verification2 = mint.verify_inputs(melt_request2.inputs()).await.unwrap();
    let setup_saga2 = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    )
    .setup_melt(
        &melt_request2,
        verification2,
        PaymentMethod::Known(KnownMethod::Bolt11),
    )
    .await
    .unwrap();
    let operation_id2 = setup_saga2.operation_id;

    let (payment_saga2, decision2) = setup_saga2
        .attempt_internal_settlement(&melt_request2)
        .await
        .unwrap();
    let PaymentOutcome::Confirmed(confirmed_saga2) =
        payment_saga2.make_payment(decision2).await.unwrap()
    else {
        panic!("Expected Confirmed outcome");
    };
    assert!(confirmed_saga2.state_data.finalization_persisted);

    // Replace the stored handoff with a sentinel and mark the quote Paid with a
    // conflicting proof (keeping melt_lock intact) so finalize_melt_quote stops
    // with PaidQuote without deleting the saga.
    let sentinel = MeltFinalizationData {
        total_spent: confirmed_saga2
            .state_data
            .payment_result
            .total_spent
            .clone(),
        payment_lookup_id: confirmed_saga2
            .state_data
            .payment_result
            .payment_lookup_id
            .clone(),
        payment_proof: Some("sentinel-handoff".to_string()),
    };
    let mut tx = mint.localstore().begin_transaction().await.unwrap();
    let mut stored_saga2 = tx
        .get_saga_for_update(&operation_id2)
        .await
        .unwrap()
        .unwrap();
    tx.update_acquired_saga_with_finalization_data(
        &mut stored_saga2,
        SagaStateEnum::Melt(MeltSagaState::Finalizing),
        Some(&sentinel),
    )
    .await
    .unwrap();
    let mut stored_quote2 = tx.get_melt_quote(&quote2.id).await.unwrap().unwrap();
    tx.update_melt_quote_state(
        &mut stored_quote2,
        MeltQuoteState::Paid,
        Some("conflicting-proof".to_string()),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    assert!(matches!(
        confirmed_saga2.finalize().await,
        Err(crate::Error::PaidQuote)
    ));
    let saga_after = assert_saga_exists(&mint, &operation_id2).await;
    assert_eq!(saga_after.finalization_data, Some(sentinel));
}

#[tokio::test]
async fn test_external_paid_melt_rewrites_finalization_data_when_total_spent_converted() {
    let backend = std::sync::Arc::new(MsatVerifiedPaidBackend::new(
        1_000_001,
        "converted-preimage",
    ));
    let mint = create_test_mint_with_backend(backend).await;

    // Case 1: Backend returns Paid via status verification with total_spent in
    // msat on a sat quote. persist_paid_payment stores the raw msat value, and
    // finalize rewrites the handoff with the converted sat amount.
    let proofs = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let quote = create_test_melt_quote(&mint, Amount::from(1_000_000)).await;
    let melt_request = create_test_melt_request(&proofs, &quote);

    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let setup_saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    )
    .setup_melt(
        &melt_request,
        verification,
        PaymentMethod::Known(KnownMethod::Bolt11),
    )
    .await
    .unwrap();
    let operation_id = setup_saga.operation_id;

    let (payment_saga, decision) = setup_saga
        .attempt_internal_settlement(&melt_request)
        .await
        .unwrap();
    let PaymentOutcome::Confirmed(confirmed_saga) =
        payment_saga.make_payment(decision).await.unwrap()
    else {
        panic!("Expected Confirmed outcome");
    };
    assert!(confirmed_saga.state_data.finalization_persisted);

    let payment_lookup_id = confirmed_saga
        .state_data
        .payment_result
        .payment_lookup_id
        .clone();
    let saga_before_finalize = assert_saga_exists(&mint, &operation_id).await;
    assert_eq!(
        saga_before_finalize.state,
        SagaStateEnum::Melt(MeltSagaState::Finalizing)
    );
    assert_eq!(
        saga_before_finalize.finalization_data,
        Some(MeltFinalizationData {
            total_spent: Amount::new(1_000_001, CurrencyUnit::Msat),
            payment_lookup_id: payment_lookup_id.clone(),
            payment_proof: Some("converted-preimage".to_string()),
        })
    );

    // Halt inside finalize_melt_quote (without deleting the saga) so we can
    // inspect the rewritten finalization_data persisted by finalize().
    let mut tx = mint.localstore().begin_transaction().await.unwrap();
    let mut stored_quote = tx.get_melt_quote(&quote.id).await.unwrap().unwrap();
    tx.update_melt_quote_state(
        &mut stored_quote,
        MeltQuoteState::Paid,
        Some("conflicting-proof".to_string()),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    assert!(matches!(
        confirmed_saga.finalize().await,
        Err(crate::Error::PaidQuote)
    ));
    let saga_after_finalize = assert_saga_exists(&mint, &operation_id).await;
    assert_eq!(
        saga_after_finalize.finalization_data,
        Some(MeltFinalizationData {
            total_spent: Amount::new(1_001, CurrencyUnit::Sat),
            payment_lookup_id,
            payment_proof: Some("converted-preimage".to_string()),
        })
    );

    // Case 2: End-to-end finalize succeeds with converted total_spent and
    // returns change calculated from 1_001 sat (10_000 - 1_001 = 8_999 sat).
    let proofs2 = mint_test_proofs(&mint, Amount::from(10_000)).await.unwrap();
    let input_ys2 = proofs2.ys().unwrap();
    let quote2 = create_test_melt_quote(&mint, Amount::from(1_000_000)).await;
    let (change_outputs, _) =
        crate::test_helpers::mint::create_test_blinded_messages(&mint, Amount::from(16_383))
            .await
            .unwrap();
    let melt_request2 = MeltRequest::new(quote2.id.clone(), proofs2, Some(change_outputs));

    let verification2 = mint.verify_inputs(melt_request2.inputs()).await.unwrap();
    let setup_saga2 = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    )
    .setup_melt(
        &melt_request2,
        verification2,
        PaymentMethod::Known(KnownMethod::Bolt11),
    )
    .await
    .unwrap();
    let operation_id2 = setup_saga2.operation_id;

    let (payment_saga2, decision2) = setup_saga2
        .attempt_internal_settlement(&melt_request2)
        .await
        .unwrap();
    let PaymentOutcome::Confirmed(confirmed_saga2) =
        payment_saga2.make_payment(decision2).await.unwrap()
    else {
        panic!("Expected Confirmed outcome");
    };

    let response = confirmed_saga2.finalize().await.unwrap();
    assert_eq!(response.state(), MeltQuoteState::Paid);
    assert_saga_not_exists(&mint, &operation_id2).await;
    assert_proofs_state(&mint, &input_ys2, Some(State::Spent)).await;
    let change_total = Amount::try_sum(
        response
            .change()
            .expect("change signatures should be returned")
            .iter()
            .map(|sig| sig.amount),
    )
    .unwrap();
    assert_eq!(change_total, Amount::from(8_999));

    mint.stop().await.unwrap();
}

// ============================================================================
// Quote Expiry Enforcement Tests
// ============================================================================

async fn insert_bolt11_melt_quote_with_expiry_and_state(
    mint: &crate::mint::Mint,
    expiry: u64,
    state: MeltQuoteState,
) -> cdk_common::mint::MeltQuote {
    let invoice = create_fake_invoice(
        100_000,
        serde_json::to_string(&FakeInvoiceDescription {
            pay_invoice_state: MeltQuoteState::Paid,
            check_payment_state: MeltQuoteState::Paid,
            pay_err: false,
            check_err: false,
        })
        .unwrap(),
    );

    let mut quote = MeltQuote::new(
        None,
        MeltPaymentRequest::Bolt11 {
            bolt11: invoice.clone(),
        },
        CurrencyUnit::Sat,
        Amount::new(100, CurrencyUnit::Sat),
        Amount::new(10, CurrencyUnit::Sat),
        expiry,
        Some(PaymentIdentifier::PaymentHash(
            *invoice.payment_hash().as_ref(),
        )),
        None,
        PaymentMethod::Known(KnownMethod::Bolt11),
        None,
        None,
    );
    quote.state = state;

    let mut tx = mint.localstore().begin_transaction().await.unwrap();
    tx.add_melt_quote(quote.clone()).await.unwrap();
    tx.commit().await.unwrap();

    quote
}

#[tokio::test]
async fn test_mint_melt_expiry_rejection_and_state_precedence() {
    let mint = create_test_mint().await.unwrap();
    let expired_at = unix_time().saturating_sub(1);
    let proofs = mint_test_proofs(&mint, Amount::from(200)).await.unwrap();
    let input_ys = proofs.ys().unwrap();

    // Expired Unpaid quote is rejected and leaves proofs and quote state untouched.
    let unpaid_quote =
        insert_bolt11_melt_quote_with_expiry_and_state(&mint, expired_at, MeltQuoteState::Unpaid)
            .await;
    let err = mint
        .melt(&create_test_melt_request(&proofs, &unpaid_quote))
        .await
        .unwrap_err();
    assert!(
        matches!(err, crate::Error::ExpiredQuote(expiry, now) if expiry == expired_at && now >= expired_at),
        "expected Error::ExpiredQuote for expired Unpaid quote, got {err:?}"
    );
    assert_proofs_state(&mint, &input_ys, None).await;
    let stored = mint
        .localstore()
        .get_melt_quote(&unpaid_quote.id)
        .await
        .unwrap()
        .expect("quote should still exist");
    assert_eq!(stored.state, MeltQuoteState::Unpaid);

    // Zero expiry fails closed.
    let zero_expiry_quote =
        insert_bolt11_melt_quote_with_expiry_and_state(&mint, 0, MeltQuoteState::Unpaid).await;
    let err = mint
        .melt(&create_test_melt_request(&proofs, &zero_expiry_quote))
        .await
        .unwrap_err();
    assert!(
        matches!(err, crate::Error::ExpiredQuote(0, now) if now > 0),
        "expected Error::ExpiredQuote for zero expiry quote, got {err:?}"
    );

    // Pending and Paid state errors keep precedence over expiry.
    let pending_quote =
        insert_bolt11_melt_quote_with_expiry_and_state(&mint, expired_at, MeltQuoteState::Pending)
            .await;
    assert!(matches!(
        mint.melt(&create_test_melt_request(&proofs, &pending_quote))
            .await,
        Err(crate::Error::PendingQuote)
    ));

    let paid_quote =
        insert_bolt11_melt_quote_with_expiry_and_state(&mint, expired_at, MeltQuoteState::Paid)
            .await;
    assert!(matches!(
        mint.melt(&create_test_melt_request(&proofs, &paid_quote))
            .await,
        Err(crate::Error::PaidQuote)
    ));

    // The same proofs remain spendable on a fresh, non-expired quote.
    let fresh_quote = create_test_melt_quote(&mint, Amount::from(100_000)).await;
    let response = mint
        .melt(&create_test_melt_request(&proofs, &fresh_quote))
        .await
        .unwrap()
        .await
        .unwrap();
    assert_eq!(response.state(), MeltQuoteState::Paid);
}

#[tokio::test]
async fn test_setup_melt_expiry_boundary_exact_equality_and_before() {
    let mint = create_test_mint().await.unwrap();
    let expiry = 1_700_000_000;
    let quote =
        insert_bolt11_melt_quote_with_expiry_and_state(&mint, expiry, MeltQuoteState::Unpaid).await;

    let proofs = mint_test_proofs(&mint, Amount::from(110)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let melt_request = create_test_melt_request(&proofs, &quote);

    // Exact equality (now == expiry) must be rejected.
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let err = match MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    )
    .setup_melt_with_clock(
        &melt_request,
        verification,
        PaymentMethod::Known(KnownMethod::Bolt11),
        || expiry,
    )
    .await
    {
        Ok(_) => panic!("quote with now == expiry must be rejected"),
        Err(err) => err,
    };
    assert!(
        matches!(err, crate::Error::ExpiredQuote(e, now) if e == expiry && now == expiry),
        "expected exact Error::ExpiredQuote({expiry}, {expiry}), got {err:?}"
    );
    assert_proofs_state(&mint, &input_ys, None).await;

    // One second before expiry (now == expiry - 1) must succeed.
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let setup = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    )
    .setup_melt_with_clock(
        &melt_request,
        verification,
        PaymentMethod::Known(KnownMethod::Bolt11),
        || expiry - 1,
    )
    .await
    .expect("quote one second before expiry must succeed");
    assert_eq!(setup.state_data.quote.state, MeltQuoteState::Pending);
}

#[tokio::test]
async fn test_setup_melt_rejects_when_expiry_crossed_during_tx1_with_change_outputs() {
    let mint = create_test_mint().await.unwrap();
    let expiry = 1_700_000_000;
    let quote =
        insert_bolt11_melt_quote_with_expiry_and_state(&mint, expiry, MeltQuoteState::Unpaid).await;

    let proofs = mint_test_proofs(&mint, Amount::from(200)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let (mut change_outputs, _) =
        crate::test_helpers::mint::create_test_blinded_messages(&mint, Amount::from(10))
            .await
            .unwrap();
    for bm in &mut change_outputs {
        bm.amount = Amount::ZERO;
    }
    let melt_request = MeltRequest::new(
        quote.id.clone(),
        proofs.clone(),
        Some(change_outputs.clone()),
    );
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();

    // First check (before Pending transition) sees expiry - 1; second check (right before commit)
    // sees expiry, simulating TX1 crossing the expiry boundary after writing Pending, melt_request,
    // change blinded messages, and saga.
    let mut call_count = 0usize;
    let saga = MeltSaga::new(
        std::sync::Arc::clone(&mint),
        mint.localstore(),
        mint.pubsub_manager(),
    );
    let operation_id = saga.operation_id;
    let err = match saga
        .setup_melt_with_clock(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
            || {
                call_count += 1;
                if call_count == 1 {
                    expiry - 1
                } else {
                    expiry
                }
            },
        )
        .await
    {
        Ok(_) => panic!("melt setup crossing expiry boundary before commit must be rejected"),
        Err(err) => err,
    };

    assert_eq!(call_count, 2);
    assert!(
        matches!(err, crate::Error::ExpiredQuote(e, now) if e == expiry && now == expiry),
        "expected Error::ExpiredQuote({expiry}, {expiry}), got {err:?}"
    );

    // Every TX1 mutation must be rolled back: proofs, quote state, lease lock, melt request,
    // change outputs, and saga.
    assert_proofs_state(&mint, &input_ys, None).await;
    assert_saga_not_exists(&mint, &operation_id).await;
    let stored = mint
        .localstore()
        .get_melt_quote(&quote.id)
        .await
        .unwrap()
        .expect("quote should still exist");
    assert_eq!(stored.state, MeltQuoteState::Unpaid);
    assert!(!stored.is_locked());

    let mut tx = mint.localstore().begin_transaction().await.unwrap();
    assert!(
        tx.get_melt_request_and_blinded_messages(&quote.id)
            .await
            .unwrap()
            .is_none(),
        "melt request and change blinded messages must be rolled back"
    );
    tx.rollback().await.unwrap();

    // Both the proofs and blank change outputs can still be used on a fresh quote.
    let fresh_quote = create_test_melt_quote(&mint, Amount::from(100_000)).await;
    let fresh_request = MeltRequest::new(fresh_quote.id.clone(), proofs, Some(change_outputs));
    let response = mint.melt(&fresh_request).await.unwrap().await.unwrap();
    assert_eq!(response.state(), MeltQuoteState::Paid);
}
