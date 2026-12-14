use cdk_common::database::mint::{FederationIndexRange, FederationSignatureShareKey};

use super::*;

#[tokio::test]
async fn apply_federation_swap_spends_old_proofs_and_signs_rotated_outputs() {
    let runtime_config = runtime_config_with_inactive_rotation_keyset();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let old_keyset = runtime_config
        .public_config()
        .keysets
        .iter()
        .find(|keyset| keyset.active)
        .expect("old active keyset")
        .clone();
    let mut next_keyset = runtime_config
        .public_config()
        .keysets
        .iter()
        .find(|keyset| !keyset.active)
        .expect("inactive rotation keyset")
        .clone();
    next_keyset.active = true;
    let rotation_entry = appended_entry(
        &mut journal,
        runtime_config.operation_envelope(FederationOperation::KeysetRotation(
            FederationKeysetRotationOperation {
                keyset: next_keyset.clone(),
            },
        )),
    );
    persist_and_apply_entry(&mint, &rotation_entry).await;

    let input = proof_for_keyset(&old_keyset, 2, "rotated swap input");
    let output = output_for_keyset(&next_keyset, b"rotated swap output");
    let swap = SwapRequest::new(vec![input.clone()], vec![output.clone()]);
    let effective = mint
        .effective_federation_config()
        .await
        .expect("effective config")
        .expect("federation config");
    let swap_entry = appended_entry(
        &mut journal,
        effective.swap_operation(swap).expect("swap operation"),
    );
    persist_and_apply_entry(&mint, &swap_entry).await;

    let signatures = localstore
        .get_blind_signatures(&[output.blinded_secret])
        .await
        .expect("stored signatures");
    let signature = signatures
        .first()
        .and_then(Option::as_ref)
        .expect("rotated swap blind signature");
    assert_eq!(signature.keyset_id, next_keyset.id);

    let share_records = localstore
        .get_federation_signature_shares(FederationSignatureShareKey::Output {
            operation_id: swap_entry.operation_id,
            output_index: 0,
        })
        .await
        .expect("stored federation swap signature shares");
    assert_eq!(share_records.len(), 1);
    assert_eq!(share_records[0].operation_id, swap_entry.operation_id);
    assert_eq!(share_records[0].output_index, 0);
    assert_eq!(share_records[0].member_id, effective.member_id());
    assert_eq!(share_records[0].keyset_id, next_keyset.id);
    assert_eq!(share_records[0].amount, Amount::from(1));
    assert_eq!(share_records[0].blinded_secret, output.blinded_secret);
    assert_eq!(
        share_records[0].accepted_operation_index,
        Some(swap_entry.index)
    );
    assert_eq!(
        share_records[0].consensus_evidence,
        swap_entry.consensus_evidence
    );

    let input_states = mint
        .check_state(&cdk_common::CheckStateRequest {
            ys: vec![input.y().expect("input y")],
        })
        .await
        .expect("input states");
    assert_eq!(input_states.states[0].state, State::Spent);
}

#[tokio::test]
async fn apply_federation_swap_rejects_duplicate_inputs_before_state_changes() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let input = proof_for_runtime(&runtime_config, "duplicate swap input");
    let input_y = input.y().expect("duplicate swap input y");
    let output = output_for_runtime(&runtime_config, b"duplicate input swap output");
    let swap_entry = appended_entry(
        &mut journal,
        runtime_config.operation_envelope(FederationOperation::Swap(FederationSwapOperation::new(
            SwapRequest::new(vec![input.clone(), input], vec![output.clone()]),
        ))),
    );
    persist_journal_entry(&localstore, &swap_entry).await;

    assert!(matches!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&swap_entry))
            .await,
        Err(Error::DuplicateInputs)
    ));

    assert_rejected_swap_left_no_materialization(
        &localstore,
        swap_entry.operation_id,
        &[input_y],
        std::slice::from_ref(&output),
        "duplicate inputs",
    )
    .await;
}

#[tokio::test]
async fn apply_federation_swap_rejects_duplicate_outputs_before_state_changes() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let first_input = proof_for_runtime(&runtime_config, "duplicate-output swap first input");
    let second_input = proof_for_runtime(&runtime_config, "duplicate-output swap second input");
    let input_ys = [
        first_input.y().expect("duplicate-output first input y"),
        second_input.y().expect("duplicate-output second input y"),
    ];
    let output = output_for_runtime(&runtime_config, b"duplicate swap output");
    let outputs = vec![output.clone(), output.clone()];
    let swap_entry = appended_entry(
        &mut journal,
        runtime_config.operation_envelope(FederationOperation::Swap(FederationSwapOperation::new(
            SwapRequest::new(vec![first_input, second_input], outputs.clone()),
        ))),
    );
    persist_journal_entry(&localstore, &swap_entry).await;

    assert!(matches!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&swap_entry))
            .await,
        Err(Error::DuplicateOutputs)
    ));

    assert_rejected_swap_left_no_materialization(
        &localstore,
        swap_entry.operation_id,
        &input_ys,
        &outputs,
        "duplicate outputs",
    )
    .await;
}

#[tokio::test]
async fn apply_federation_swap_rejects_oversized_proof_before_state_changes() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let oversized_secret =
        Secret::new("s".repeat(crate::mint::verification::MAX_PROOF_CONTENT_LEN + 1));
    let input = proof_for_secret(
        &runtime_config.public_config().keysets[0],
        2,
        oversized_secret,
    );
    let input_y = input.y().expect("oversized proof input y");
    let output = output_for_runtime(&runtime_config, b"oversized proof swap output");
    let swap_entry = appended_entry(
        &mut journal,
        runtime_config.operation_envelope(FederationOperation::Swap(FederationSwapOperation::new(
            SwapRequest::new(vec![input], vec![output.clone()]),
        ))),
    );
    persist_journal_entry(&localstore, &swap_entry).await;

    assert!(matches!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&swap_entry))
            .await,
        Err(Error::ProofContentTooLarge {
            actual,
            max: crate::mint::verification::MAX_PROOF_CONTENT_LEN,
        }) if actual == crate::mint::verification::MAX_PROOF_CONTENT_LEN + 1
    ));

    assert_rejected_swap_left_no_materialization(
        &localstore,
        swap_entry.operation_id,
        &[input_y],
        std::slice::from_ref(&output),
        "oversized proof",
    )
    .await;
}

#[tokio::test]
async fn apply_federation_swap_rejects_bad_proof_signature_before_state_changes() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let mut input = proof_for_runtime(&runtime_config, "bad swap proof signature");
    let input_y = input.y().expect("bad proof signature input y");
    input.c = PublicKey::from(BlsG1PublicKey::hash_to_curve(
        b"invalid federation swap proof signature",
    ));
    let output = output_for_runtime(&runtime_config, b"bad proof signature swap output");
    let swap_entry = appended_entry(
        &mut journal,
        runtime_config.operation_envelope(FederationOperation::Swap(FederationSwapOperation::new(
            SwapRequest::new(vec![input], vec![output.clone()]),
        ))),
    );
    persist_journal_entry(&localstore, &swap_entry).await;

    assert!(matches!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&swap_entry))
            .await,
        Err(Error::DHKE(cdk_common::dhke::Error::TokenNotVerified))
    ));

    assert_rejected_swap_left_no_materialization(
        &localstore,
        swap_entry.operation_id,
        &[input_y],
        std::slice::from_ref(&output),
        "bad proof signature",
    )
    .await;
}

#[tokio::test]
async fn apply_federation_swap_rejects_p2pk_missing_witness_before_state_changes() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (input, _signing_key) = p2pk_locked_proof_for_runtime(&runtime_config, SigFlag::SigInputs);
    let input_y = input.y().expect("p2pk missing witness input y");
    let output = output_for_runtime(&runtime_config, b"p2pk missing witness swap output");
    let swap_entry = appended_entry(
        &mut journal,
        runtime_config.operation_envelope(FederationOperation::Swap(FederationSwapOperation::new(
            SwapRequest::new(vec![input], vec![output.clone()]),
        ))),
    );
    persist_journal_entry(&localstore, &swap_entry).await;

    assert!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&swap_entry))
            .await
            .is_err(),
        "P2PK input without a witness must be rejected"
    );

    assert_rejected_swap_left_no_materialization(
        &localstore,
        swap_entry.operation_id,
        &[input_y],
        std::slice::from_ref(&output),
        "p2pk missing witness",
    )
    .await;
}

#[tokio::test]
async fn apply_federation_swap_rejects_unbalanced_outputs_before_state_changes() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let inputs = vec![
        proof_for_runtime(&runtime_config, "unbalanced swap first input"),
        proof_for_runtime(&runtime_config, "unbalanced swap second input"),
    ];
    let input_ys = inputs.ys().expect("unbalanced swap input ys");
    let output = output_for_runtime(&runtime_config, b"unbalanced swap output");
    let swap_entry = appended_entry(
        &mut journal,
        runtime_config.operation_envelope(FederationOperation::Swap(FederationSwapOperation::new(
            SwapRequest::new(inputs, vec![output.clone()]),
        ))),
    );
    persist_journal_entry(&localstore, &swap_entry).await;

    assert!(matches!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&swap_entry))
            .await,
        Err(Error::TransactionUnbalanced(2, 1, 0))
    ));

    assert_rejected_swap_left_no_materialization(
        &localstore,
        swap_entry.operation_id,
        &input_ys,
        std::slice::from_ref(&output),
        "unbalanced outputs",
    )
    .await;
}

#[tokio::test]
async fn apply_federation_swap_persists_accepted_materialization_rows() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let input = proof_for_runtime(&runtime_config, "accepted materialized swap input");
    let input_y = input.y().expect("swap input y");
    let output = output_for_runtime(&runtime_config, b"accepted materialized swap output");
    let swap_entry = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(vec![input.clone()], vec![output.clone()]))
            .expect("accepted materialization swap operation"),
    );
    persist_and_apply_entry(&mint, &swap_entry).await;

    let operation_uuid = super::super::federation_operation_uuid(swap_entry.operation_id);
    let completed_operation = localstore
        .get_completed_operation(&operation_uuid)
        .await
        .expect("completed operation lookup")
        .expect("completed operation");
    assert_eq!(
        completed_operation.kind(),
        cdk_common::mint::OperationKind::Swap
    );
    assert_eq!(completed_operation.total_issued(), Amount::from(1));
    assert_eq!(completed_operation.total_redeemed(), Amount::from(1));
    assert_eq!(completed_operation.fee_collected(), Amount::ZERO);
    assert_eq!(completed_operation.completed_at(), &Some(0));
    assert_eq!(completed_operation.payment_method(), None);

    assert_eq!(
        localstore
            .get_proofs_states(&[input_y])
            .await
            .expect("proof state"),
        vec![Some(State::Spent)]
    );
    assert_eq!(
        localstore
            .get_proof_ys_by_operation_id(&operation_uuid)
            .await
            .expect("proof ys by operation id"),
        vec![input_y]
    );
    assert_eq!(
        localstore
            .get_blinded_secrets_by_operation_id(&operation_uuid)
            .await
            .expect("blinded secrets by operation id"),
        vec![output.blinded_secret]
    );

    let signatures = localstore
        .get_blind_signatures(&[output.blinded_secret])
        .await
        .expect("stored swap blind signature");
    let signature = signatures[0].as_ref().expect("accepted swap signature");
    assert_eq!(signature.amount, Amount::from(1));
    assert_eq!(signature.keyset_id, output.keyset_id);

    let share_records = localstore
        .get_federation_signature_shares(FederationSignatureShareKey::Output {
            operation_id: swap_entry.operation_id,
            output_index: 0,
        })
        .await
        .expect("stored federation swap signature share");
    assert_eq!(share_records.len(), 1);
    assert_eq!(share_records[0].operation_id, swap_entry.operation_id);
    assert_eq!(share_records[0].output_index, 0);
    assert_eq!(share_records[0].member_id, runtime_config.member_id());
    assert_eq!(share_records[0].keyset_id, output.keyset_id);
    assert_eq!(share_records[0].amount, Amount::from(1));
    assert_eq!(share_records[0].blinded_secret, output.blinded_secret);
    assert_eq!(
        share_records[0].accepted_operation_index,
        Some(swap_entry.index)
    );
    assert_eq!(
        share_records[0].consensus_evidence,
        swap_entry.consensus_evidence
    );

    let stored_entries = localstore
        .get_federation_journal_entries(FederationIndexRange::ALL)
        .await
        .expect("journal lookup");
    let stored_swap_entry = stored_entries
        .iter()
        .find(|entry| entry.operation_id == swap_entry.operation_id)
        .expect("stored swap entry");
    assert_eq!(
        stored_swap_entry.status(),
        FederationOperationStatus::Applied
    );
}

#[tokio::test]
async fn apply_federation_swap_rolls_back_late_failure_and_replays() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let input = proof_for_runtime(&runtime_config, "late failure swap input");
    let input_y = input.y().expect("swap input y");
    let output = output_for_runtime(&runtime_config, b"late failure swap output");
    let swap_entry = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(vec![input], vec![output.clone()]))
            .expect("late failure swap operation"),
    );
    persist_journal_entry(&localstore, &swap_entry).await;

    crate::test_helpers::mint::set_fail_for("FEDERATION_SWAP_APPLY_BEFORE_STATUS");
    let result = mint
        .apply_federation_journal_entries(std::slice::from_ref(&swap_entry))
        .await;
    crate::test_helpers::mint::clear_fail_for("FEDERATION_SWAP_APPLY_BEFORE_STATUS");
    assert!(matches!(result, Err(Error::Internal)));

    assert_eq!(
        localstore
            .get_proofs_states(&[input_y])
            .await
            .expect("proof state after rollback"),
        vec![None]
    );
    assert_eq!(
        localstore
            .get_blind_signatures(&[output.blinded_secret])
            .await
            .expect("signature lookup after rollback"),
        vec![None]
    );
    assert!(localstore
        .get_federation_signature_shares(FederationSignatureShareKey::Output {
            operation_id: swap_entry.operation_id,
            output_index: 0
        })
        .await
        .expect("share lookup after rollback")
        .is_empty());
    let operation_uuid = super::super::federation_operation_uuid(swap_entry.operation_id);
    assert!(localstore
        .get_completed_operation(&operation_uuid)
        .await
        .expect("completed operation lookup after rollback")
        .is_none());
    assert!(localstore
        .get_proof_ys_by_operation_id(&operation_uuid)
        .await
        .expect("proof operation lookup after rollback")
        .is_empty());
    assert!(localstore
        .get_blinded_secrets_by_operation_id(&operation_uuid)
        .await
        .expect("blinded-message lookup after rollback")
        .is_empty());
    let stored_entries = localstore
        .get_federation_journal_entries(FederationIndexRange::ALL)
        .await
        .expect("journal lookup after rollback");
    assert_eq!(
        stored_entries
            .iter()
            .find(|entry| entry.operation_id == swap_entry.operation_id)
            .expect("swap entry after rollback")
            .status(),
        FederationOperationStatus::Accepted
    );

    assert_eq!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&swap_entry))
            .await
            .expect("replay swap after rollback"),
        vec![swap_entry.operation_id]
    );
    assert_eq!(
        localstore
            .get_proofs_states(&[input_y])
            .await
            .expect("proof state after replay"),
        vec![Some(State::Spent)]
    );
    assert!(localstore
        .get_blind_signatures(&[output.blinded_secret])
        .await
        .expect("signature lookup after replay")[0]
        .is_some());
    assert_eq!(
        localstore
            .get_federation_signature_shares(FederationSignatureShareKey::Output {
                operation_id: swap_entry.operation_id,
                output_index: 0
            })
            .await
            .expect("share lookup after replay")
            .len(),
        1
    );
    assert!(localstore
        .get_completed_operation(&operation_uuid)
        .await
        .expect("completed operation lookup after replay")
        .is_some());
}

#[tokio::test]
async fn apply_federation_swap_accepts_p2pk_locked_input() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (mut input, signing_key) =
        p2pk_locked_proof_for_runtime(&runtime_config, SigFlag::SigInputs);
    input.sign_p2pk(signing_key).expect("p2pk input witness");
    let output = output_for_runtime(&runtime_config, b"p2pk federated swap output");

    let entry = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(vec![input.clone()], vec![output.clone()]))
            .expect("p2pk swap operation"),
    );
    persist_and_apply_entry(&mint, &entry).await;

    let signatures = localstore
        .get_blind_signatures(&[output.blinded_secret])
        .await
        .expect("stored p2pk swap signatures");
    assert!(
        signatures[0].is_some(),
        "valid P2PK-locked federated swap output must receive a member share"
    );

    let input_states = mint
        .check_state(&cdk_common::CheckStateRequest {
            ys: vec![input.y().expect("input y")],
        })
        .await
        .expect("input states");
    assert_eq!(input_states.states[0].state, State::Spent);
}

#[tokio::test]
async fn apply_federation_swap_accepts_htlc_locked_input() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let signing_key = SecretKey::generate();
    let preimage = crate::util::hex::encode([42; 32]);
    let mut input =
        htlc_locked_proof_for_runtime(&runtime_config, &preimage, &signing_key, SigFlag::SigInputs);
    input.add_preimage(preimage);
    input.sign_p2pk(signing_key).expect("htlc input witness");
    let output = output_for_runtime(&runtime_config, b"htlc federated swap output");

    let entry = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(vec![input.clone()], vec![output.clone()]))
            .expect("htlc swap operation"),
    );
    persist_and_apply_entry(&mint, &entry).await;

    let signatures = localstore
        .get_blind_signatures(&[output.blinded_secret])
        .await
        .expect("stored htlc swap signatures");
    assert!(
        signatures[0].is_some(),
        "valid HTLC-locked federated swap output must receive a member share"
    );

    let input_states = mint
        .check_state(&cdk_common::CheckStateRequest {
            ys: vec![input.y().expect("input y")],
        })
        .await
        .expect("input states");
    assert_eq!(input_states.states[0].state, State::Spent);
}

#[tokio::test]
async fn apply_federation_swap_rejects_sig_all_output_mutation_before_signing() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (input, signing_key) = p2pk_locked_proof_for_runtime(&runtime_config, SigFlag::SigAll);
    let signed_output = output_for_runtime(&runtime_config, b"sig-all signed swap output");
    let mutated_output = output_for_runtime(&runtime_config, b"sig-all mutated swap output");
    let mut swap = SwapRequest::new(vec![input], vec![signed_output.clone()]);
    swap.sign_sig_all(signing_key).expect("sig_all witness");
    *swap.outputs_mut() = vec![mutated_output.clone()];

    assert!(
        runtime_config
            .validate_federated_swap_submission(&swap)
            .is_err(),
        "SIG_ALL output mutation must be rejected before consensus admission"
    );

    let entry = appended_entry(
        &mut journal,
        runtime_config.operation_envelope(FederationOperation::Swap(FederationSwapOperation::new(
            swap,
        ))),
    );
    let mut tx = localstore.begin_transaction().await.expect("begin");
    tx.add_federation_journal_entry(&entry)
        .await
        .expect("persist mutated sig_all swap");
    tx.commit().await.expect("commit mutated sig_all swap");

    assert!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&entry))
            .await
            .is_err(),
        "SIG_ALL witness signed for a different output set must be rejected"
    );

    let signatures = localstore
        .get_blind_signatures(&[signed_output.blinded_secret, mutated_output.blinded_secret])
        .await
        .expect("sig_all output signatures");
    assert_eq!(
        signatures,
        vec![None, None],
        "SIG_ALL output mutation must fail before any federation share is stored"
    );
}

#[tokio::test]
async fn apply_federation_swap_rejects_signed_output_reuse_before_spending_fresh_input() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let first_input = proof_for_runtime(&runtime_config, "signed-output first swap input");
    let reused_output =
        output_for_runtime(&runtime_config, b"signed output reused by another swap");
    let first_entry = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(
                vec![first_input],
                vec![reused_output.clone()],
            ))
            .expect("first swap operation"),
    );
    persist_and_apply_entry(&mint, &first_entry).await;

    let fresh_input = proof_for_runtime(&runtime_config, "signed-output fresh swap input");
    let fresh_input_y = fresh_input.y().expect("fresh input y");
    let second_entry = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(
                vec![fresh_input],
                vec![reused_output.clone()],
            ))
            .expect("second swap operation"),
    );
    assert_ne!(first_entry.operation_id, second_entry.operation_id);
    persist_journal_entry(&localstore, &second_entry).await;

    assert!(matches!(
        mint.apply_federation_journal_entries(std::slice::from_ref(&second_entry))
            .await,
        Err(Error::BlindedMessageAlreadySigned)
    ));
    assert_eq!(
        localstore
            .get_proofs_states(&[fresh_input_y])
            .await
            .expect("fresh input state"),
        vec![None]
    );
    assert!(localstore
        .get_federation_signature_shares(FederationSignatureShareKey::Output {
            operation_id: second_entry.operation_id,
            output_index: 0
        })
        .await
        .expect("second operation share lookup")
        .is_empty());
    assert_eq!(
        localstore
            .get_federation_signature_shares(FederationSignatureShareKey::Output {
                operation_id: first_entry.operation_id,
                output_index: 0
            })
            .await
            .expect("first operation share lookup")
            .len(),
        1
    );
}

#[tokio::test]
async fn apply_federation_swap_rejects_sliding_window_input_reuse_attack() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let inputs = vec![
        proof_for_runtime(&runtime_config, "sliding-swap-input-a"),
        proof_for_runtime(&runtime_config, "sliding-swap-input-b"),
        proof_for_runtime(&runtime_config, "sliding-swap-input-c"),
    ];
    let input_ys = inputs.ys().expect("input ys");
    let output_a = output_for_runtime(&runtime_config, b"sliding-swap-output-a");
    let output_b = output_for_runtime(&runtime_config, b"sliding-swap-output-b");
    let output_c = output_for_runtime(&runtime_config, b"sliding-swap-output-c");
    let output_d = output_for_runtime(&runtime_config, b"sliding-swap-output-d");
    let output_e = output_for_runtime(&runtime_config, b"sliding-swap-output-e");
    let output_f = output_for_runtime(&runtime_config, b"sliding-swap-output-f");

    let first_entry = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(
                inputs.clone(),
                vec![output_a.clone(), output_b.clone(), output_c.clone()],
            ))
            .expect("first swap operation"),
    );
    persist_and_apply_entry(&mint, &first_entry).await;

    mint.apply_federation_journal_entries(std::slice::from_ref(&first_entry))
        .await
        .expect("same swap replay remains idempotent");

    let signed_outputs = localstore
        .get_blind_signatures(&[
            output_a.blinded_secret,
            output_b.blinded_secret,
            output_c.blinded_secret,
        ])
        .await
        .expect("accepted swap signatures");
    assert_eq!(signed_outputs.iter().filter(|sig| sig.is_some()).count(), 3);

    for outputs in [
        vec![output_d.clone(), output_e.clone(), output_f.clone()],
        vec![output_b.clone(), output_c.clone(), output_d.clone()],
        vec![output_c.clone(), output_d.clone(), output_a.clone()],
        vec![output_d.clone(), output_a.clone(), output_b.clone()],
    ] {
        let entry = appended_entry(
            &mut journal,
            runtime_config
                .swap_operation(SwapRequest::new(inputs.clone(), outputs))
                .expect("conflicting swap operation"),
        );
        let mut tx = localstore.begin_transaction().await.expect("begin");
        tx.add_federation_journal_entry(&entry)
            .await
            .expect("persist conflicting swap");
        tx.commit().await.expect("commit conflicting swap");

        assert!(matches!(
            mint.apply_federation_journal_entries(std::slice::from_ref(&entry))
                .await,
            Err(cdk_common::Error::TokenAlreadySpent)
        ));
    }

    let unsigned_outputs = localstore
        .get_blind_signatures(&[
            output_d.blinded_secret,
            output_e.blinded_secret,
            output_f.blinded_secret,
        ])
        .await
        .expect("unsigned conflicting swap outputs");
    assert_eq!(
        unsigned_outputs,
        vec![None, None, None],
        "conflicting swap outputs must not receive member shares"
    );
    assert_eq!(
        localstore
            .get_proofs_states(&input_ys)
            .await
            .expect("input states"),
        vec![Some(State::Spent), Some(State::Spent), Some(State::Spent)]
    );
}

#[tokio::test]
async fn batch_apply_mixed_valid_and_deterministically_rejected_swaps_in_one_unit() {
    use cdk_common::database::mint::FederationJournalDatabase;

    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();

    let inputs_a = vec![
        proof_for_runtime(&runtime_config, "batch-swap-a-1"),
        proof_for_runtime(&runtime_config, "batch-swap-a-2"),
    ];
    let outputs_a = vec![
        output_for_runtime(&runtime_config, b"batch-swap-out-a-1"),
        output_for_runtime(&runtime_config, b"batch-swap-out-a-2"),
    ];
    let swap_req_a = SwapRequest::new(inputs_a.clone(), outputs_a.clone());

    let outputs_conflict = vec![
        output_for_runtime(&runtime_config, b"batch-swap-out-conflict-1"),
        output_for_runtime(&runtime_config, b"batch-swap-out-conflict-2"),
    ];
    let swap_req_conflict = SwapRequest::new(inputs_a.clone(), outputs_conflict.clone());

    let inputs_c = vec![
        proof_for_runtime(&runtime_config, "batch-swap-c-1"),
        proof_for_runtime(&runtime_config, "batch-swap-c-2"),
    ];
    let outputs_c = vec![
        output_for_runtime(&runtime_config, b"batch-swap-out-c-1"),
        output_for_runtime(&runtime_config, b"batch-swap-out-c-2"),
    ];
    let swap_req_c = SwapRequest::new(inputs_c.clone(), outputs_c.clone());

    let entry_a = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(swap_req_a.clone())
            .expect("swap a operation"),
    );
    let entry_conflict = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(swap_req_conflict)
            .expect("conflicting swap operation"),
    );
    let entry_c = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(swap_req_c.clone())
            .expect("swap c operation"),
    );

    let batch_entries = vec![entry_a.clone(), entry_conflict.clone(), entry_c.clone()];
    let mut tx = localstore.begin_transaction().await.expect("begin batch");
    tx.add_federation_journal_entries(&batch_entries)
        .await
        .expect("persist journal batch");
    tx.commit().await.expect("commit journal batch");

    // Verify batch pre-finalization lookup returns deduplicated entries in order.
    let conflict_keys = entry_a.conflict_keys.clone();
    let looked_up = localstore
        .get_federation_journal_entries_by_keys(
            &[entry_c.operation_id, entry_a.operation_id],
            &conflict_keys,
            None,
        )
        .await
        .expect("batch lookup by keys");
    let looked_up_ids = looked_up
        .iter()
        .map(|entry| entry.operation_id)
        .collect::<Vec<_>>();
    assert!(looked_up_ids.contains(&entry_a.operation_id));
    assert!(looked_up_ids.contains(&entry_c.operation_id));
    assert!(looked_up
        .windows(2)
        .all(|pair| pair[0].index < pair[1].index));

    // Apply all three in a single batched unit call with deterministic rejection isolation.
    let outcomes = mint
        .apply_federation_journal_entries_batch(&batch_entries, true)
        .await
        .expect("batch apply mixed unit");
    assert_eq!(outcomes.len(), 3);
    assert_eq!(
        outcomes[0],
        (
            entry_a.operation_id,
            true,
            FederationApplicationState::Applied {}
        )
    );
    assert_eq!(outcomes[1].0, entry_conflict.operation_id);
    assert!(!outcomes[1].1);
    assert_eq!(outcomes[1].2.status(), FederationOperationStatus::Rejected);
    assert_eq!(
        outcomes[2],
        (
            entry_c.operation_id,
            true,
            FederationApplicationState::Applied {}
        )
    );

    // Durable checkpoint frontier must have advanced past all 3 terminal operations.
    let frontier = localstore
        .get_federation_checkpoint_frontier()
        .await
        .expect("checkpoint frontier");
    assert_eq!(frontier.journal_next_index, 3);
    assert_eq!(frontier.application_next_index, 3);

    // Lightweight batch application-state lookup must match without loading envelopes.
    let states = localstore
        .get_federation_journal_application_states(&[
            entry_a.operation_id,
            entry_conflict.operation_id,
            entry_c.operation_id,
        ])
        .await
        .expect("batch application states");
    assert_eq!(
        states
            .get(&entry_a.operation_id)
            .map(|(_, state)| state.status()),
        Some(FederationOperationStatus::Applied)
    );
    assert_eq!(
        states
            .get(&entry_conflict.operation_id)
            .map(|(_, state)| state.status()),
        Some(FederationOperationStatus::Rejected)
    );
    assert_eq!(
        states
            .get(&entry_c.operation_id)
            .map(|(_, state)| state.status()),
        Some(FederationOperationStatus::Applied)
    );

    // Savepoint rollback must have prevented any signatures for the conflicting swap
    // while keeping both valid swaps fully materialized.
    let conflict_sigs = localstore
        .get_blind_signatures(&[
            outputs_conflict[0].blinded_secret,
            outputs_conflict[1].blinded_secret,
        ])
        .await
        .expect("conflict signatures");
    assert_eq!(conflict_sigs, vec![None, None]);

    let valid_a_ys = inputs_a.ys().expect("inputs_a ys");
    let valid_c_ys = inputs_c.ys().expect("inputs_c ys");
    assert_eq!(
        localstore
            .get_proofs_states(&valid_a_ys)
            .await
            .expect("a states"),
        vec![Some(State::Spent), Some(State::Spent)]
    );
    assert_eq!(
        localstore
            .get_proofs_states(&valid_c_ys)
            .await
            .expect("c states"),
        vec![Some(State::Spent), Some(State::Spent)]
    );

    // Batch signature share fetching by operation_id returns all outputs in order.
    let shares_a = localstore
        .get_federation_signature_shares(FederationSignatureShareKey::Operation(
            entry_a.operation_id,
        ))
        .await
        .expect("operation signature shares");
    assert_eq!(shares_a.len(), 2);
    assert_eq!(shares_a[0].output_index, 0);
    assert_eq!(shares_a[1].output_index, 1);

    // Both cached and DB-backed share responses match the persisted shares.
    let response_a = mint
        .persisted_swap_share_response(entry_a.operation_id, &swap_req_a)
        .await
        .expect("swap a share response");
    assert_eq!(response_a.signatures.len(), 2);
    let response_c = mint
        .persisted_swap_share_response(entry_c.operation_id, &swap_req_c)
        .await
        .expect("swap c share response");
    assert_eq!(response_c.signatures.len(), 2);

    // Replaying the same batch is idempotent and reports newly_applied = false for all entries.
    let replay = mint
        .apply_federation_journal_entries_batch(&batch_entries, true)
        .await
        .expect("idempotent batch replay");
    assert_eq!(replay.len(), 3);
    assert!(replay.iter().all(|(_, newly_applied, _)| !newly_applied));
    assert_eq!(replay[0].2.status(), FederationOperationStatus::Applied);
    assert_eq!(replay[1].2.status(), FederationOperationStatus::Rejected);
    assert_eq!(replay[2].2.status(), FederationOperationStatus::Applied);
}

#[tokio::test]
async fn apply_federation_swap_and_mint_deterministically_reject_mixed_inputs_and_reused_outputs() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();

    // 1. Seed one spent proof (p_spent) and one signed output (out_signed).
    let p_spent = proof_for_runtime(&runtime_config, "p2-01 spent input");
    let out_signed = output_for_runtime(&runtime_config, b"p2-01 already signed output");
    let seed_swap = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(
                vec![p_spent.clone()],
                vec![out_signed.clone()],
            ))
            .expect("seed swap"),
    );
    persist_and_apply_entry(&mint, &seed_swap).await;

    // 2. Seed one pending proof (p_pending) and one pending blinded change output via a pending melt.
    let melt_quote_id = QuoteId::new();
    let melt_quote_entry = appended_entry(
        &mut journal,
        melt_quote_op(
            &runtime_config,
            melt_quote_id.clone(),
            pending_melt_quote_request(1_000),
        ),
    );
    persist_and_apply_entry(&mint, &melt_quote_entry).await;

    let p_pending = proof_for_runtime(&runtime_config, "p2-01 pending melt input");
    let p_pending_2 = proof_for_runtime(&runtime_config, "p2-01 pending melt input 2");
    let out_pending_change = output_for_runtime(&runtime_config, b"p2-01 pending melt change");
    let melt_entry = appended_entry(
        &mut journal,
        runtime_config
            .melt_operation(MeltRequest::new(
                melt_quote_id,
                vec![p_pending.clone(), p_pending_2],
                Some(vec![out_pending_change.clone()]),
            ))
            .expect("pending melt operation"),
    );
    persist_and_apply_entry(&mint, &melt_entry).await;

    // 3. Adversarial swaps that must deterministically reject (never halt / Failed):
    let p_fresh_1 = proof_for_runtime(&runtime_config, "p2-01 fresh 1");
    let p_fresh_2 = proof_for_runtime(&runtime_config, "p2-01 fresh 2");
    let p_fresh_3 = proof_for_runtime(&runtime_config, "p2-01 fresh 3");
    let p_fresh_4 = proof_for_runtime(&runtime_config, "p2-01 fresh 4");
    let p_fresh_5 = proof_for_runtime(&runtime_config, "p2-01 fresh 5");
    let p_fresh_6 = proof_for_runtime(&runtime_config, "p2-01 fresh 6");

    // Case A: [spent, fresh]
    let swap_spent_fresh = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(
                vec![p_spent.clone(), p_fresh_1.clone()],
                vec![
                    output_for_runtime(&runtime_config, b"p2-01 case a out 1"),
                    output_for_runtime(&runtime_config, b"p2-01 case a out 2"),
                ],
            ))
            .expect("swap spent+fresh"),
    );
    // Case B: [spent, pending]
    let swap_spent_pending = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(
                vec![p_spent.clone(), p_pending.clone()],
                vec![
                    output_for_runtime(&runtime_config, b"p2-01 case b out 1"),
                    output_for_runtime(&runtime_config, b"p2-01 case b out 2"),
                ],
            ))
            .expect("swap spent+pending"),
    );
    // Case C: [pending, fresh]
    let swap_pending_fresh = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(
                vec![p_pending.clone(), p_fresh_2.clone()],
                vec![
                    output_for_runtime(&runtime_config, b"p2-01 case c out 1"),
                    output_for_runtime(&runtime_config, b"p2-01 case c out 2"),
                ],
            ))
            .expect("swap pending+fresh"),
    );
    // Case D: [fresh] -> [already_signed]
    let swap_reused_output = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(
                vec![p_fresh_3.clone()],
                vec![out_signed.clone()],
            ))
            .expect("swap reused output"),
    );
    // Case E: [fresh, fresh] -> [already_signed, fresh_out]
    let swap_partial_reused_output = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(
                vec![p_fresh_4.clone(), p_fresh_5.clone()],
                vec![
                    out_signed.clone(),
                    output_for_runtime(&runtime_config, b"p2-01 case e out 2"),
                ],
            ))
            .expect("swap partial reused output"),
    );
    // Case F: [fresh] -> [pending_melt_change]
    let swap_pending_change_output = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(
                vec![p_fresh_6.clone()],
                vec![out_pending_change.clone()],
            ))
            .expect("swap pending change output"),
    );
    // Follow-up valid swap to prove application continues cleanly and fresh proofs were not burned.
    let followup_out = output_for_runtime(&runtime_config, b"p2-01 followup out");
    let followup_swap = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(vec![p_fresh_1], vec![followup_out]))
            .expect("followup swap"),
    );

    let batch = vec![
        swap_spent_fresh,
        swap_spent_pending,
        swap_pending_fresh,
        swap_reused_output,
        swap_partial_reused_output,
        swap_pending_change_output,
        followup_swap,
    ];
    for entry in &batch {
        persist_journal_entry(&localstore, entry).await;
    }

    let outcomes = mint
        .apply_federation_journal_entries_batch(&batch, true)
        .await
        .expect("adversarial batch must not halt consensus");
    assert_eq!(outcomes.len(), batch.len());
    for (idx, (_, newly_applied, state)) in outcomes[..6].iter().enumerate() {
        assert!(!newly_applied, "adversarial case {idx} must not apply");
        assert_eq!(
            state.status(),
            FederationOperationStatus::Rejected,
            "adversarial case {idx} must record Rejected, got {state:?}"
        );
    }
    assert_eq!(outcomes[6].2.status(), FederationOperationStatus::Applied);
    assert!(outcomes[6].1);

    let frontier = localstore
        .get_federation_checkpoint_frontier()
        .await
        .expect("checkpoint frontier");
    assert_eq!(frontier.application_next_index, frontier.journal_next_index);

    // Also test single-op fallback path directly for mixed inputs and partial output reuse.
    let single_spent_fresh = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(
                vec![p_spent, p_fresh_2.clone()],
                vec![
                    output_for_runtime(&runtime_config, b"p2-01 single a out 1"),
                    output_for_runtime(&runtime_config, b"p2-01 single a out 2"),
                ],
            ))
            .expect("single swap spent+fresh"),
    );
    let single_partial_out = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(
                vec![p_fresh_2, p_fresh_3],
                vec![
                    out_signed,
                    output_for_runtime(&runtime_config, b"p2-01 single b out 2"),
                ],
            ))
            .expect("single swap partial out"),
    );
    let single_pending_out = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(vec![p_fresh_4], vec![out_pending_change]))
            .expect("single swap pending out"),
    );
    for entry in [
        &single_spent_fresh,
        &single_partial_out,
        &single_pending_out,
    ] {
        persist_journal_entry(&localstore, entry).await;
        let err = mint
            .apply_accepted_federation_operation(entry)
            .await
            .expect_err("single-op adversarial swap must return Err");
        assert!(
            crate::mint::federation::is_definitive_federation_apply_rejection(&err),
            "single-op error must be definitive apply rejection, got {err:?}"
        );
    }
}

#[tokio::test]
async fn apply_federation_swap_locktime_evaluation_is_deterministic_across_wall_clock_advance() {
    let runtime_config = runtime_config();
    let (mint_a, store_a) = federated_test_mint(runtime_config.clone()).await;
    let (mint_b, store_b) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();

    let primary_key = SecretKey::generate();
    let refund_key = SecretKey::generate();
    let locktime = crate::util::unix_time() + 1;
    let conditions = cdk_common::Conditions::new(
        Some(locktime),
        None,
        Some(vec![refund_key.public_key()]),
        None,
        Some(SigFlag::SigInputs),
        None,
    )
    .expect("p2pk locktime conditions");
    let spending_conditions =
        cdk_common::SpendingConditions::new_p2pk(primary_key.public_key(), Some(conditions));
    let mut input = proof_for_secret(
        &runtime_config.public_config().keysets[0],
        2,
        spending_conditions.try_into().expect("p2pk locked secret"),
    );
    input
        .sign_p2pk(refund_key)
        .expect("refund witness signature");
    let output = output_for_runtime(&runtime_config, b"locktime replay swap output");
    let entry = appended_entry(
        &mut journal,
        runtime_config.operation_envelope(FederationOperation::Swap(FederationSwapOperation::new(
            SwapRequest::new(vec![input], vec![output]),
        ))),
    );

    persist_journal_entry(&store_a, &entry).await;
    let outcomes_a = mint_a
        .apply_federation_journal_entries_batch(std::slice::from_ref(&entry), true)
        .await
        .expect("member A apply before locktime");
    assert_eq!(outcomes_a.len(), 1);
    assert_eq!(
        outcomes_a[0].2.status(),
        FederationOperationStatus::Rejected,
        "member A rejects refund spend before locktime"
    );

    while crate::util::unix_time() <= locktime {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    persist_journal_entry(&store_b, &entry).await;
    let outcomes_b = mint_b
        .apply_federation_journal_entries_batch(std::slice::from_ref(&entry), true)
        .await
        .expect("member B replay after locktime");
    assert_eq!(outcomes_b.len(), 1);
    assert_eq!(
        outcomes_b[0].2.status(),
        outcomes_a[0].2.status(),
        "replaying the exact same locktimed Swap after wall-clock advances must not fork!"
    );
    assert_eq!(
        mint_a
            .federation_materialized_state_snapshot()
            .await
            .expect("snapshot a")
            .digest()
            .expect("digest a"),
        mint_b
            .federation_materialized_state_snapshot()
            .await
            .expect("snapshot b")
            .digest()
            .expect("digest b"),
    );

    // After locktime passes, building via swap_operation_with_time_attestations
    // captures a quorum-attested evaluation_time so both members apply
    // identically, whereas an unattested or future-forged evaluation_time is
    // rejected deterministically at authorization/finalization and admission.
    let future_forged = FederationSwapOperation {
        request: SwapRequest::new(
            vec![entry_input_clone(&entry)],
            vec![output_for_runtime(&runtime_config, b"future-forged-out")],
        ),
        evaluation_time: Some(u64::MAX),
        evaluation_time_attestations: Vec::new(),
    };
    assert!(
        runtime_config
            .validate_federated_swap_operation_submission(&future_forged)
            .is_err(),
        "peer admission must reject unattested or far-future evaluation_time"
    );
    let forged_env = runtime_config.operation_envelope(FederationOperation::Swap(future_forged));
    assert!(
        forged_env
            .verify_authorization(runtime_config.public_config())
            .is_err(),
        "authorization/finalization must deterministically reject unattested evaluation_time"
    );

    let peer_configs = runtime_configs();
    let now = crate::util::unix_time();
    let peer_attestations = peer_configs
        .iter()
        .map(|cfg| cfg.sign_time_attestation(now).expect("time attestation"))
        .collect::<Vec<_>>();
    let after_output = output_for_runtime(&runtime_config, b"locktime-after-out");
    let after_env = runtime_config
        .swap_operation_with_time_attestations(
            SwapRequest::new(vec![entry_input_clone(&entry)], vec![after_output]),
            peer_attestations,
        )
        .expect("refund swap after locktime succeeds with quorum time attestations");
    match &after_env.operation {
        FederationOperation::Swap(op) => assert!(
            op.evaluation_time.is_some(),
            "refund-path swap must record deterministic evaluation_time"
        ),
        _ => panic!("expected Swap operation"),
    }
    let after_entry = appended_entry(&mut journal, after_env);
    persist_journal_entry(&store_a, &after_entry).await;
    persist_journal_entry(&store_b, &after_entry).await;
    let applied_a = mint_a
        .apply_federation_journal_entries_batch(std::slice::from_ref(&after_entry), true)
        .await
        .expect("member A applies post-locktime refund");
    let applied_b = mint_b
        .apply_federation_journal_entries_batch(std::slice::from_ref(&after_entry), true)
        .await
        .expect("member B applies post-locktime refund");
    assert_eq!(applied_a[0].2.status(), FederationOperationStatus::Applied);
    assert_eq!(applied_b[0].2.status(), FederationOperationStatus::Applied);
    assert_eq!(
        mint_a
            .federation_materialized_state_snapshot()
            .await
            .expect("snapshot a after")
            .digest()
            .expect("digest a after"),
        mint_b
            .federation_materialized_state_snapshot()
            .await
            .expect("snapshot b after")
            .digest()
            .expect("digest b after"),
    );
}

fn entry_input_clone(entry: &FederationJournalEntry) -> Proof {
    match &entry.envelope.operation {
        FederationOperation::Swap(swap) => swap.request.inputs()[0].clone(),
        _ => panic!("expected Swap operation"),
    }
}

#[tokio::test]
async fn apply_federation_swap_ignores_node_local_max_inputs_and_max_outputs_differences() {
    let runtime_config = runtime_config();
    let (mut mint_a, store_a) = federated_test_mint(runtime_config.clone()).await;
    let (mut mint_b, store_b) = federated_test_mint(runtime_config.clone()).await;
    mint_a.max_inputs = 2;
    mint_a.max_outputs = 2;
    mint_b.max_inputs = 10;
    mint_b.max_outputs = 10;

    let mut journal = InMemoryFederationJournal::new();
    let inputs = vec![
        proof_for_runtime(&runtime_config, "r2-2-06-in-1"),
        proof_for_runtime(&runtime_config, "r2-2-06-in-2"),
        proof_for_runtime(&runtime_config, "r2-2-06-in-3"),
        proof_for_runtime(&runtime_config, "r2-2-06-in-4"),
    ];
    let outputs = vec![
        output_for_runtime(&runtime_config, b"r2-2-06-out-1"),
        output_for_runtime(&runtime_config, b"r2-2-06-out-2"),
        output_for_runtime(&runtime_config, b"r2-2-06-out-3"),
        output_for_runtime(&runtime_config, b"r2-2-06-out-4"),
    ];
    let entry = appended_entry(
        &mut journal,
        runtime_config
            .swap_operation(SwapRequest::new(inputs, outputs))
            .expect("4-in 4-out swap operation"),
    );

    persist_journal_entry(&store_a, &entry).await;
    persist_journal_entry(&store_b, &entry).await;
    let outcomes_a = mint_a
        .apply_federation_journal_entries_batch(std::slice::from_ref(&entry), true)
        .await
        .expect("member A apply");
    let outcomes_b = mint_b
        .apply_federation_journal_entries_batch(std::slice::from_ref(&entry), true)
        .await
        .expect("member B apply");

    assert_eq!(
        outcomes_a[0].2.status(),
        FederationOperationStatus::Applied,
        "node-local max_inputs/max_outputs must not cause member A to reject an ordered Swap"
    );
    assert_eq!(outcomes_b[0].2.status(), FederationOperationStatus::Applied);
    assert_eq!(
        mint_a
            .federation_materialized_state_snapshot()
            .await
            .expect("snapshot a")
            .digest()
            .expect("digest a"),
        mint_b
            .federation_materialized_state_snapshot()
            .await
            .expect("snapshot b")
            .digest()
            .expect("digest b"),
    );
}
