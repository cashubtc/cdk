//! Operations re-ordered after their validity window.
//!
//! Duplicate and conflict detection only consults operations ordered in the
//! last `FEDERATION_OPERATION_VALIDITY_SESSIONS` sessions, on every member. An
//! operation older than that, freshly stamped by a member allowed to stamp it,
//! is therefore appended as a new accepted entry with its old operation id.
//! These tests apply such a replay after the original and check that the
//! mint's own state rejects it deterministically or treats it as already
//! applied, and that the materialized state does not change.

use bitcoin::hashes::Hash;
use bitcoin::{Amount as BitcoinAmount, BlockHash, OutPoint, Txid};
use cdk_common::database::mint::{FederationJournalEntryKey, FederationSignatureShareKey};
use cdk_common::federation::{
    FederationAcceptedTransactionState, FederationAddressAllocation,
    FederationAddressAllocationScope, FederationAddressKeychain, FederationChainObservation,
    FederationChainObservationState, FederationChainSourceDescriptor, FederationChainSourceScope,
    FederationDepositConfirmation, FederationDepositReorgObservation, FederationFrostApplicationId,
    FederationSignedTransaction, FederationTransactionBroadcastIntent,
    FederationTransactionBroadcastObservation, FederationTransactionBroadcastResult,
    FederationTransactionInput, FederationTransactionProposalId, FederationTransactionState,
    FederationWalletUtxo, FederationWalletUtxoState, MemberConfigPrivate,
    FEDERATION_OPERATION_VALIDITY_SESSIONS,
};

#[cfg(feature = "federation-bark")]
use super::address_allocation::attach_address_application;
use super::address_allocation::{
    runtime_with_address_application, second_member_runtime_with_address_application,
};
use super::chain_observation::confirmed_observation;
use super::transaction_policy::{
    build_proposal, intents, replacement_proposal, spendable_input, structurally_signed,
    ProposalOptions,
};
use super::transaction_signing::{persist_transaction_state, signed_fixture};
use super::*;
use crate::mint::is_definitive_federation_apply_rejection;

/// First session in which nothing ordered in session zero guards any more.
const REPLAY_SESSION: u64 = FEDERATION_OPERATION_VALIDITY_SESSIONS + 1;

/// What the mint does with an operation re-ordered after its window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WindowReplay {
    /// The apply path recognised the operation's effect and changed nothing.
    AlreadyApplied,
    /// The apply path returned a deterministic rejection.
    Rejected,
}

/// Build the journal entry a member appends for `envelope` re-stamped by
/// `author` in [`REPLAY_SESSION`], after the entries of `journal`.
pub(super) fn window_replay_entry(
    journal: &InMemoryFederationJournal,
    envelope: &FederationOperationEnvelope,
    author: &MemberConfigPrivate,
) -> FederationJournalEntry {
    window_replay_entry_at(
        journal.next_index(),
        journal.latest_order_digest(),
        envelope,
        author,
    )
}

/// Like [`window_replay_entry`], directly after `previous`.
pub(super) fn window_replay_entry_after(
    previous: &FederationJournalEntry,
    envelope: &FederationOperationEnvelope,
    author: &MemberConfigPrivate,
) -> FederationJournalEntry {
    window_replay_entry_at(previous.index + 1, previous.order_digest, envelope, author)
}

fn window_replay_entry_at(
    index: u64,
    previous_order_digest: FederationJournalDigest,
    envelope: &FederationOperationEnvelope,
    author: &MemberConfigPrivate,
) -> FederationJournalEntry {
    let restamped = envelope
        .clone()
        .for_session(REPLAY_SESSION, author)
        .expect("re-stamp operation");
    let operation_id = restamped.operation_id().expect("operation id");
    assert_eq!(
        operation_id,
        envelope.operation_id().expect("original operation id"),
        "a fresh stamp keeps the operation id"
    );
    let mut entry = accepted_entry_without_journal(index, restamped);
    entry.previous_order_digest = previous_order_digest;
    entry.consensus_evidence = Some(FederationJournalConsensusEvidence::new(
        REPLAY_SESSION,
        index,
        0,
        author.member_id,
        0,
    ));
    entry
}

/// Persist and apply a re-ordered operation and classify the result.
///
/// The replay must leave the materialized-state digest unchanged and must
/// never end in a retryable failure, which would stall application.
pub(super) async fn apply_window_replay(
    mint: &Mint,
    localstore: &Arc<MintSqliteDatabase>,
    entry: &FederationJournalEntry,
) -> WindowReplay {
    let before = mint
        .federation_state_snapshot_rows()
        .await
        .expect("materialized state before replay");
    persist_journal_entry(localstore, entry).await;
    let outcome = match mint.apply_accepted_federation_operation(entry).await {
        Ok(_) => {
            let stored = localstore
                .get_federation_journal_entry(
                    FederationJournalEntryKey::Operation(entry.operation_id),
                    None,
                )
                .await
                .expect("replayed entry lookup")
                .expect("replayed entry");
            assert_eq!(stored.index, entry.index, "lookups return the latest entry");
            assert_eq!(stored.status(), FederationOperationStatus::Applied);
            WindowReplay::AlreadyApplied
        }
        Err(error) => {
            assert!(
                is_definitive_federation_apply_rejection(&error),
                "a replay must be rejected deterministically, not fail: {error}"
            );
            WindowReplay::Rejected
        }
    };
    let after = mint
        .federation_state_snapshot_rows()
        .await
        .expect("materialized state after replay");
    let changed = after
        .iter()
        .filter(|row| !before.contains(row))
        .map(|row| format!("{:?}", row.row))
        .collect::<Vec<_>>();
    assert!(
        changed.is_empty() && before.len() == after.len(),
        "a replay must not change materialized state ({outcome:?}): {changed:#?}"
    );
    outcome
}

#[tokio::test]
async fn mint_quote_replayed_after_its_window_is_already_applied_by_the_quote_row() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let quote = QuoteId::new();
    let envelope = runtime_config.mint_quote_operation(
        quote.clone(),
        bolt11_quote_request(5),
        bolt11_quote_response(&quote, 5),
    );
    let entry = appended_entry(&mut journal, envelope.clone());
    persist_and_apply_entry(&mint, &entry).await;

    let replay = window_replay_entry(&journal, &envelope, runtime_config.private_config());
    assert_eq!(
        apply_window_replay(&mint, &localstore, &replay).await,
        WindowReplay::AlreadyApplied
    );
}

#[tokio::test]
async fn mint_quote_payment_replayed_after_its_window_does_not_pay_twice() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let quote = QuoteId::new();
    let quote_entry = appended_entry(
        &mut journal,
        runtime_config.mint_quote_operation(
            quote.clone(),
            bolt11_quote_request(5),
            bolt11_quote_response(&quote, 5),
        ),
    );
    persist_and_apply_entry(&mint, &quote_entry).await;
    let observation = runtime_config.mint_quote_payment_observation(
        quote.clone(),
        PaymentMethod::Known(KnownMethod::Bolt11),
        MintQuoteState::Paid,
        Amount::from(5),
        Amount::ZERO,
        Some("window-replay-payment".to_string()),
    );
    let observation_entry = appended_entry(&mut journal, observation.clone());
    persist_and_apply_entry(&mint, &observation_entry).await;

    let replay = window_replay_entry(&journal, &observation, runtime_config.private_config());
    let outcome = apply_window_replay(&mint, &localstore, &replay).await;
    let stored = localstore
        .get_mint_quote(&quote)
        .await
        .expect("quote lookup")
        .expect("quote");
    assert_eq!(stored.amount_paid(), Amount::new(5, CurrencyUnit::Sat));
    assert_eq!(outcome, WindowReplay::AlreadyApplied);
}

#[tokio::test]
async fn mint_replayed_after_its_window_is_rejected_by_the_issued_quote() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let quote = QuoteId::new();
    for envelope in [
        runtime_config.mint_quote_operation(
            quote.clone(),
            bolt11_quote_request(1),
            bolt11_quote_response(&quote, 1),
        ),
        runtime_config.mint_quote_payment_observation(
            quote.clone(),
            PaymentMethod::Known(KnownMethod::Bolt11),
            MintQuoteState::Paid,
            Amount::from(1),
            Amount::ZERO,
            Some("window-replay-mint-payment".to_string()),
        ),
    ] {
        let entry = appended_entry(&mut journal, envelope);
        persist_and_apply_entry(&mint, &entry).await;
    }
    let output = output_for_runtime(&runtime_config, b"window replay mint output");
    let envelope = runtime_config
        .mint_operation(MintInput::Single(MintRequest {
            quote: quote.clone(),
            outputs: vec![output.clone()],
            signature: None,
        }))
        .expect("mint operation");
    let entry = appended_entry(&mut journal, envelope.clone());
    persist_and_apply_entry(&mint, &entry).await;

    let replay = window_replay_entry(&journal, &envelope, runtime_config.private_config());
    assert_eq!(
        apply_window_replay(&mint, &localstore, &replay).await,
        WindowReplay::Rejected
    );
    let stored = localstore
        .get_mint_quote(&quote)
        .await
        .expect("quote lookup")
        .expect("quote");
    assert_eq!(stored.amount_issued(), Amount::new(1, CurrencyUnit::Sat));
}

#[tokio::test]
async fn swap_replayed_after_its_window_is_already_applied_by_its_spent_proofs() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let input = proof_for_runtime(&runtime_config, "window replay swap input");
    let output = output_for_runtime(&runtime_config, b"window replay swap output");
    let envelope = runtime_config
        .swap_operation(SwapRequest::new(vec![input], vec![output.clone()]))
        .expect("swap operation");
    let entry = appended_entry(&mut journal, envelope.clone());
    persist_and_apply_entry(&mint, &entry).await;

    let replay = window_replay_entry(&journal, &envelope, runtime_config.private_config());
    assert_eq!(
        apply_window_replay(&mint, &localstore, &replay).await,
        WindowReplay::AlreadyApplied
    );
    let shares = localstore
        .get_federation_signature_shares(FederationSignatureShareKey::Output {
            operation_id: entry.operation_id,
            output_index: 0,
        })
        .await
        .expect("swap shares");
    assert_eq!(shares.len(), 1);
    assert_eq!(shares[0].accepted_operation_index, Some(entry.index));
}

#[tokio::test]
async fn keyset_rotation_replayed_after_its_window_changes_nothing() {
    let runtime_config = runtime_config_with_inactive_rotation_keyset();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let mut next_keyset = runtime_config
        .public_config()
        .keysets
        .iter()
        .find(|keyset| !keyset.active)
        .expect("inactive rotation keyset")
        .clone();
    next_keyset.active = true;
    let envelope = runtime_config.operation_envelope(FederationOperation::KeysetRotation(
        FederationKeysetRotationOperation {
            keyset: next_keyset,
        },
    ));
    let entry = appended_entry(&mut journal, envelope.clone());
    persist_and_apply_entry(&mint, &entry).await;

    let replay = window_replay_entry(&journal, &envelope, runtime_config.private_config());
    assert_eq!(
        apply_window_replay(&mint, &localstore, &replay).await,
        WindowReplay::AlreadyApplied
    );
}

#[tokio::test]
async fn melt_quote_replayed_after_its_window_is_already_applied_by_the_quote_row() {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let envelope = melt_quote_op(
        &runtime_config,
        QuoteId::new(),
        pending_melt_quote_request(1_000),
    );
    let entry = appended_entry(&mut journal, envelope.clone());
    persist_and_apply_entry(&mint, &entry).await;

    let replay = window_replay_entry(&journal, &envelope, runtime_config.private_config());
    assert_eq!(
        apply_window_replay(&mint, &localstore, &replay).await,
        WindowReplay::AlreadyApplied
    );
}

#[tokio::test]
async fn melt_and_its_payment_evidence_replayed_after_their_window_change_nothing() {
    let configs = runtime_configs();
    let runtime_config = configs[0].clone();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let quote = QuoteId::new();
    let quote_entry = appended_entry(
        &mut journal,
        melt_quote_op(
            &runtime_config,
            quote.clone(),
            pending_melt_quote_request(1_000),
        ),
    );
    persist_and_apply_entry(&mint, &quote_entry).await;
    let proofs = vec![
        proof_for_runtime(&runtime_config, "window replay melt input one"),
        proof_for_runtime(&runtime_config, "window replay melt input two"),
    ];
    let melt = runtime_config
        .melt_operation(MeltRequest::new(quote.clone(), proofs, None))
        .expect("melt operation");
    let melt_entry = appended_entry(&mut journal, melt.clone());
    persist_and_apply_entry(&mint, &melt_entry).await;
    let observations = [1, 2].map(|observer| {
        melt_payment_observation_envelope(
            &runtime_config,
            &quote,
            MeltPaymentObservationFixture {
                observer,
                state: MeltQuoteState::Paid,
                amount: Amount::from(1),
                fee_reserve: Amount::from(1),
                payment_id: None,
                payment_proof: Some("window replay melt"),
            },
        )
    });
    for observation in &observations {
        let entry = appended_entry(&mut journal, observation.clone());
        persist_and_apply_entry(&mint, &entry).await;
    }
    let paid = localstore
        .get_melt_quote(&quote)
        .await
        .expect("melt quote lookup")
        .expect("melt quote");
    assert_eq!(paid.state, MeltQuoteState::Paid);

    let melt_replay = window_replay_entry(&journal, &melt, runtime_config.private_config());
    assert_eq!(
        apply_window_replay(&mint, &localstore, &melt_replay).await,
        WindowReplay::AlreadyApplied
    );
    let observation_replay =
        window_replay_entry_after(&melt_replay, &observations[1], configs[1].private_config());
    assert_eq!(
        apply_window_replay(&mint, &localstore, &observation_replay).await,
        WindowReplay::AlreadyApplied
    );
    let paid = localstore
        .get_melt_quote(&quote)
        .await
        .expect("melt quote lookup")
        .expect("melt quote");
    assert_eq!(paid.state, MeltQuoteState::Paid);
}

/// History entry ordered directly after `previous`, outside the in-memory
/// journal, for history that continues after a replay was persisted.
fn entry_after(
    previous: &FederationJournalEntry,
    envelope: FederationOperationEnvelope,
) -> FederationJournalEntry {
    accepted_entry_without_journal(previous.index + 1, envelope)
}

/// Two members of an on-chain federation whose deposits need both observers.
fn quorum_onchain_members() -> (
    FederationRuntimeConfig,
    FederationRuntimeConfig,
    FederationFrostApplicationId,
) {
    let (mut first, application_id) = runtime_with_address_application();
    let mut second = second_member_runtime_with_address_application();
    for member in [&mut first, &mut second] {
        member.public_config_mut().payment_observation_policy =
            FederationPaymentObservationPolicy::member_quorum(2);
    }
    (first, second, application_id)
}

const DEPOSIT_QUOTE: &str = "window-replay-deposit";

fn deposit_outpoint() -> OutPoint {
    OutPoint::new(Txid::from_byte_array([41; 32]), 1)
}

/// Allocate an address and make one deposit to it spendable with both
/// members' confirmed observations. Returns the allocation and the
/// observation envelopes, first member first.
async fn spendable_deposit(
    members: [&FederationRuntimeConfig; 2],
    application_id: FederationFrostApplicationId,
    mint: &Mint,
    journal: &mut InMemoryFederationJournal,
    value_sat: u64,
) -> (
    FederationAddressAllocation,
    Vec<FederationOperationEnvelope>,
) {
    let allocation_entry = appended_entry(
        journal,
        members[0]
            .address_allocation_operation(
                DEPOSIT_QUOTE,
                application_id,
                3,
                FederationAddressKeychain::External,
            )
            .expect("allocation operation"),
    );
    persist_and_apply_entry(mint, &allocation_entry).await;
    let allocation = mint
        .federation_address_allocation(
            FederationAddressAllocationScope {
                application_id,
                application_key_epoch: 3,
            },
            DEPOSIT_QUOTE,
        )
        .await
        .expect("allocation lookup")
        .expect("allocation");
    let mut deposits = Vec::new();
    for (member, depth) in [(members[0], 2), (members[1], 3)] {
        let mut observation = confirmed_observation(
            member,
            application_id,
            &allocation,
            member.member_id(),
            depth,
        );
        let FederationChainObservation::Deposit(deposit) = &mut observation else {
            panic!("deposit observation");
        };
        deposit.txout.value = BitcoinAmount::from_sat(value_sat);
        let envelope = member
            .chain_observation_operation(observation)
            .expect("deposit observation");
        let entry = appended_entry(journal, envelope.clone());
        persist_and_apply_entry(mint, &entry).await;
        deposits.push(envelope);
    }
    assert_eq!(
        deposit_utxo(mint).await.state,
        FederationWalletUtxoState::Spendable
    );
    (allocation, deposits)
}

async fn deposit_utxo(mint: &Mint) -> FederationWalletUtxo {
    mint.federation_chain_observation_state()
        .await
        .expect("chain state")
        .utxo(deposit_outpoint())
        .expect("deposit UTXO")
        .clone()
}

#[tokio::test]
async fn address_allocation_replayed_after_its_window_is_already_applied_by_the_quote_mapping() {
    let (runtime, application_id) = runtime_with_address_application();
    let second = second_member_runtime_with_address_application();
    let (mint, localstore) = federated_test_mint(runtime.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let envelope = runtime
        .address_allocation_operation(
            "window-replay-allocation",
            application_id,
            3,
            FederationAddressKeychain::External,
        )
        .expect("allocation operation");
    let entry = appended_entry(&mut journal, envelope.clone());
    persist_and_apply_entry(&mint, &entry).await;
    let later = appended_entry(
        &mut journal,
        runtime
            .address_allocation_operation(
                "window-replay-later-allocation",
                application_id,
                3,
                FederationAddressKeychain::External,
            )
            .expect("later allocation operation"),
    );
    persist_and_apply_entry(&mint, &later).await;

    let replay = window_replay_entry(&journal, &envelope, second.private_config());
    assert_eq!(
        apply_window_replay(&mint, &localstore, &replay).await,
        WindowReplay::AlreadyApplied
    );
    let allocation = mint
        .federation_address_allocation(
            FederationAddressAllocationScope {
                application_id,
                application_key_epoch: 3,
            },
            "window-replay-allocation",
        )
        .await
        .expect("allocation lookup")
        .expect("allocation");
    assert_eq!(allocation.derivation_index, 0);
    assert_eq!(allocation.operation_index, entry.index);
}

#[tokio::test]
async fn deposit_observation_replayed_after_its_window_changes_nothing_even_once_reserved() {
    let (runtime, second, application_id) = quorum_onchain_members();
    let (mint, localstore) = federated_test_mint(runtime.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (_, deposits) = spendable_deposit(
        [&runtime, &second],
        application_id,
        &mint,
        &mut journal,
        40_000,
    )
    .await;

    let replay = window_replay_entry(&journal, &deposits[0], runtime.private_config());
    assert_eq!(
        apply_window_replay(&mint, &localstore, &replay).await,
        WindowReplay::AlreadyApplied
    );

    // Spend the deposit: an accepted transaction proposal reserves it.
    let (batch, records) = intents(&runtime);
    let mut transaction_state = FederationTransactionState::new();
    for record in records.values().cloned() {
        transaction_state
            .add_pending_intent(record)
            .expect("pending intent");
    }
    persist_transaction_state(&localstore, &transaction_state).await;
    let utxo = deposit_utxo(&mint).await;
    let proposal = build_proposal(
        &runtime,
        &batch,
        vec![FederationTransactionInput {
            outpoint: utxo.outpoint,
            previous_output: utxo.txout.clone(),
            allocation: utxo.allocation.clone(),
        }],
        ProposalOptions::default(),
    );
    super::transaction_policy::seed_change_allocation_for_proposal(&localstore, &proposal).await;
    let proposal_entry = entry_after(
        &replay,
        runtime
            .transaction_proposal_operation(proposal)
            .expect("proposal operation"),
    );
    persist_and_apply_entry(&mint, &proposal_entry).await;
    let reserved = deposit_utxo(&mint).await;
    assert_eq!(reserved.state, FederationWalletUtxoState::Reserved);

    let first_replay =
        window_replay_entry_after(&proposal_entry, &deposits[0], runtime.private_config());
    assert_eq!(
        apply_window_replay(&mint, &localstore, &first_replay).await,
        WindowReplay::AlreadyApplied
    );
    let second_replay =
        window_replay_entry_after(&first_replay, &deposits[1], second.private_config());
    assert_eq!(
        apply_window_replay(&mint, &localstore, &second_replay).await,
        WindowReplay::AlreadyApplied
    );
    assert_eq!(deposit_utxo(&mint).await, reserved);
}

#[tokio::test]
async fn reorg_observation_replayed_after_its_window_changes_nothing_even_after_reconfirmation() {
    let (runtime, second, application_id) = quorum_onchain_members();
    let (mint, localstore) = federated_test_mint(runtime.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let (allocation, deposits) = spendable_deposit(
        [&runtime, &second],
        application_id,
        &mint,
        &mut journal,
        25_000,
    )
    .await;
    let mut reorgs = Vec::new();
    for member in [&runtime, &second] {
        let envelope = member
            .chain_observation_operation(FederationChainObservation::Reorg(
                FederationDepositReorgObservation {
                    outpoint: deposit_outpoint(),
                    disconnected_block_hash: BlockHash::from_byte_array([42; 32]),
                    disconnected_block_height: 200,
                    observation_epoch: 0,
                    observer: member.member_id(),
                    source: FederationChainSourceDescriptor::new(
                        FederationChainSourceScope::Shared,
                        "shared-regtest-source",
                    )
                    .expect("source"),
                },
            ))
            .expect("reorg operation");
        let entry = appended_entry(&mut journal, envelope.clone());
        persist_and_apply_entry(&mint, &entry).await;
        reorgs.push(envelope);
    }
    assert_eq!(
        deposit_utxo(&mint).await.state,
        FederationWalletUtxoState::Reorged
    );

    let replay = window_replay_entry(&journal, &reorgs[0], runtime.private_config());
    assert_eq!(
        apply_window_replay(&mint, &localstore, &replay).await,
        WindowReplay::AlreadyApplied
    );

    // Both members see the deposit again, in a different block.
    let mut previous = replay;
    for (member, depth) in [(&runtime, 2), (&second, 3)] {
        let mut observation = confirmed_observation(
            member,
            application_id,
            &allocation,
            member.member_id(),
            depth,
        );
        let FederationChainObservation::Deposit(deposit) = &mut observation else {
            panic!("deposit observation");
        };
        deposit.observation_epoch = 1;
        deposit.confirmation = Some(FederationDepositConfirmation {
            block_hash: BlockHash::from_byte_array([44; 32]),
            block_height: 201,
            confirmation_depth: depth,
        });
        let entry = entry_after(
            &previous,
            member
                .chain_observation_operation(observation)
                .expect("reconfirmation"),
        );
        persist_and_apply_entry(&mint, &entry).await;
        previous = entry;
    }
    let reconfirmed = deposit_utxo(&mint).await;
    assert_eq!(reconfirmed.state, FederationWalletUtxoState::Spendable);
    assert_eq!(reconfirmed.observation_epoch, 1);
    assert_eq!(
        reconfirmed.block,
        Some((BlockHash::from_byte_array([44; 32]), 201))
    );

    for (envelope, author) in [
        (&reorgs[0], runtime.private_config()),
        (&reorgs[1], second.private_config()),
        (&deposits[0], runtime.private_config()),
    ] {
        let replay = window_replay_entry_after(&previous, envelope, author);
        assert_eq!(
            apply_window_replay(&mint, &localstore, &replay).await,
            WindowReplay::AlreadyApplied
        );
        previous = replay;
    }
    assert_eq!(deposit_utxo(&mint).await, reconfirmed);
}

/// Persist a structurally signed transaction for an accepted proposal
/// directly, as a signing round would before it submits `TransactionSigned`.
async fn sign_accepted_transaction(
    mint: &Mint,
    localstore: &Arc<MintSqliteDatabase>,
    proposal_id: FederationTransactionProposalId,
) -> FederationSignedTransaction {
    let mut state = mint
        .federation_transaction_state()
        .await
        .expect("transaction state");
    let accepted = state
        .accepted_transaction(proposal_id)
        .expect("accepted transaction")
        .clone();
    let signed = structurally_signed(accepted.proposal, accepted.policy_audit)
        .signed
        .expect("structurally signed transaction");
    state
        .mark_transaction_signed(proposal_id, signed.clone())
        .expect("signed transaction");
    persist_transaction_state(localstore, &state).await;
    signed
}

async fn accepted_transaction_state(
    mint: &Mint,
    proposal_id: FederationTransactionProposalId,
) -> FederationAcceptedTransactionState {
    mint.federation_transaction_state()
        .await
        .expect("transaction state")
        .accepted_transaction(proposal_id)
        .expect("accepted transaction")
        .state
}

#[tokio::test]
async fn transaction_lineage_replayed_after_its_window_changes_nothing_once_replaced_and_confirmed()
{
    let (runtime, _) = runtime_with_address_application();
    let second = second_member_runtime_with_address_application();
    let (mint, localstore) = federated_test_mint(runtime.clone()).await;
    let mut chain_state = FederationChainObservationState::new();
    let input = spendable_input(&runtime, &mut chain_state, 21, 40_000);
    let (batch, records) = intents(&runtime);
    let mut transaction_state = FederationTransactionState::new();
    for record in records.values().cloned() {
        transaction_state
            .add_pending_intent(record)
            .expect("pending intent");
    }
    let mut setup = localstore.begin_transaction().await.expect("begin setup");
    cdk_common::federation::write_federation_state(&mut setup, chain_state)
        .await
        .expect("write chain state");
    cdk_common::federation::write_federation_state(&mut setup, transaction_state)
        .await
        .expect("write transaction state");
    setup.commit().await.expect("commit setup");

    let original = build_proposal(&runtime, &batch, vec![input], ProposalOptions::default());
    super::transaction_policy::seed_change_allocation_for_proposal(&localstore, &original).await;
    let original_id = original.proposal_id().expect("original id");
    let original_proposal = runtime
        .transaction_proposal_operation(original.clone())
        .expect("original proposal operation");
    let original_entry = accepted_entry_without_journal(1, original_proposal.clone());
    persist_and_apply_entry(&mint, &original_entry).await;

    let replay = window_replay_entry_after(
        &original_entry,
        &original_proposal,
        runtime.private_config(),
    );
    assert_eq!(
        apply_window_replay(&mint, &localstore, &replay).await,
        WindowReplay::AlreadyApplied
    );

    let original_signed = sign_accepted_transaction(&mint, &localstore, original_id).await;
    let settlement_policy = runtime
        .onchain_transaction_settlement_policy(original.scope)
        .expect("settlement policy");
    let original_intent =
        second.transaction_broadcast_intent_operation(FederationTransactionBroadcastIntent {
            proposal_id: original_id,
            txid: original_signed.txid,
            settlement_policy,
        });
    let intent_entry = entry_after(&replay, original_intent.clone());
    persist_and_apply_entry(&mint, &intent_entry).await;
    let original_observation = runtime
        .transaction_broadcast_observation_operation(FederationTransactionBroadcastObservation {
            proposal_id: original_id,
            txid: original_signed.txid,
            observer: runtime.member_id(),
            attempt: 1,
            result: FederationTransactionBroadcastResult::Unknown,
            detail: None,
        })
        .expect("original observation");
    let observation_entry = entry_after(&intent_entry, original_observation.clone());
    persist_and_apply_entry(&mint, &observation_entry).await;
    assert_eq!(
        accepted_transaction_state(&mint, original_id).await,
        FederationAcceptedTransactionState::BroadcastPending
    );

    let replacement = replacement_proposal(&runtime, &batch, &original, 500);
    let replacement_id = replacement.proposal_id().expect("replacement id");
    let replacement_proposal_envelope = runtime
        .transaction_proposal_operation(replacement)
        .expect("replacement operation");
    let replacement_entry = entry_after(&observation_entry, replacement_proposal_envelope.clone());
    persist_and_apply_entry(&mint, &replacement_entry).await;
    assert_eq!(
        accepted_transaction_state(&mint, original_id).await,
        FederationAcceptedTransactionState::Replaced { by: replacement_id }
    );

    let mut previous = replacement_entry;
    for (envelope, author) in [
        (&original_proposal, runtime.private_config()),
        (&original_intent, runtime.private_config()),
        (&original_observation, runtime.private_config()),
    ] {
        let replay = window_replay_entry_after(&previous, envelope, author);
        assert_eq!(
            apply_window_replay(&mint, &localstore, &replay).await,
            WindowReplay::AlreadyApplied,
            "{} replayed after replacement",
            envelope.operation.kind()
        );
        previous = replay;
    }

    // The replacement is broadcast and confirms; the original is abandoned.
    let replacement_signed = sign_accepted_transaction(&mint, &localstore, replacement_id).await;
    let replacement_intent =
        runtime.transaction_broadcast_intent_operation(FederationTransactionBroadcastIntent {
            proposal_id: replacement_id,
            txid: replacement_signed.txid,
            settlement_policy,
        });
    let entry = entry_after(&previous, replacement_intent.clone());
    persist_and_apply_entry(&mint, &entry).await;
    previous = entry;
    let mut confirmations = Vec::new();
    for member in [&runtime, &second] {
        let envelope = member
            .transaction_broadcast_observation_operation(
                FederationTransactionBroadcastObservation {
                    proposal_id: replacement_id,
                    txid: replacement_signed.txid,
                    observer: member.member_id(),
                    attempt: 2,
                    result: FederationTransactionBroadcastResult::Confirmed {
                        block_hash: BlockHash::from_byte_array([61; 32]),
                        block_height: 300,
                        confirmation_depth: settlement_policy.minimum_confirmations,
                    },
                    detail: None,
                },
            )
            .expect("confirmation");
        let entry = entry_after(&previous, envelope.clone());
        persist_and_apply_entry(&mint, &entry).await;
        previous = entry;
        confirmations.push((envelope, member.private_config()));
    }
    assert_eq!(
        accepted_transaction_state(&mint, replacement_id).await,
        FederationAcceptedTransactionState::Confirmed
    );
    assert_eq!(
        accepted_transaction_state(&mint, original_id).await,
        FederationAcceptedTransactionState::Abandoned
    );

    for (envelope, author) in [
        (&original_proposal, runtime.private_config()),
        (&original_intent, second.private_config()),
        (&original_observation, runtime.private_config()),
        (&replacement_proposal_envelope, runtime.private_config()),
        (&replacement_intent, second.private_config()),
        (&confirmations[0].0, confirmations[0].1),
        (&confirmations[1].0, confirmations[1].1),
    ] {
        let replay = window_replay_entry_after(&previous, envelope, author);
        assert_eq!(
            apply_window_replay(&mint, &localstore, &replay).await,
            WindowReplay::AlreadyApplied,
            "{} replayed after confirmation",
            envelope.operation.kind()
        );
        previous = replay;
    }
}

#[tokio::test]
async fn signed_transaction_and_broadcast_replayed_after_their_window_change_nothing() {
    let (runtime, application_id) = runtime_with_address_application();
    let second = second_member_runtime_with_address_application();
    let (initial_state, signed) = signed_fixture(application_id);
    let scope = initial_state
        .accepted_transaction(signed.proposal_id)
        .expect("accepted transaction")
        .proposal
        .scope;
    let (mint, localstore) = federated_test_mint(runtime.clone()).await;
    persist_transaction_state(&localstore, &initial_state).await;
    let settlement_policy = runtime
        .onchain_transaction_settlement_policy(scope)
        .expect("settlement policy");

    let signed_envelope = runtime.transaction_signed_operation(signed.clone());
    let intent_envelope =
        second.transaction_broadcast_intent_operation(FederationTransactionBroadcastIntent {
            proposal_id: signed.proposal_id,
            txid: signed.txid,
            settlement_policy,
        });
    let observation = |member: &FederationRuntimeConfig,
                       attempt: u32,
                       result: FederationTransactionBroadcastResult| {
        member
            .transaction_broadcast_observation_operation(
                FederationTransactionBroadcastObservation {
                    proposal_id: signed.proposal_id,
                    txid: signed.txid,
                    observer: member.member_id(),
                    attempt,
                    result,
                    detail: None,
                },
            )
            .expect("broadcast observation")
    };
    let confirmed = FederationTransactionBroadcastResult::Confirmed {
        block_hash: BlockHash::from_byte_array([62; 32]),
        block_height: 400,
        confirmation_depth: settlement_policy.minimum_confirmations,
    };
    let unknown = observation(&runtime, 1, FederationTransactionBroadcastResult::Unknown);
    let already_known = observation(
        &runtime,
        2,
        FederationTransactionBroadcastResult::AlreadyKnown,
    );
    let first_confirmed = observation(&runtime, 3, confirmed);
    let second_confirmed = observation(&second, 1, confirmed);
    let mut history = Vec::<FederationJournalEntry>::new();
    for envelope in [
        &signed_envelope,
        &intent_envelope,
        &unknown,
        &already_known,
        &first_confirmed,
        &second_confirmed,
    ] {
        let entry = match history.last() {
            Some(previous) => entry_after(previous, envelope.clone()),
            None => accepted_entry_without_journal(20, envelope.clone()),
        };
        persist_and_apply_entry(&mint, &entry).await;
        history.push(entry);
    }
    assert_eq!(
        accepted_transaction_state(&mint, signed.proposal_id).await,
        FederationAcceptedTransactionState::Confirmed
    );

    let mut previous = history.pop().expect("history");
    for (envelope, author, expected) in [
        (
            &signed_envelope,
            second.private_config(),
            WindowReplay::AlreadyApplied,
        ),
        (
            &intent_envelope,
            runtime.private_config(),
            WindowReplay::AlreadyApplied,
        ),
        // Superseded attempts of the same observer are stale.
        (&unknown, runtime.private_config(), WindowReplay::Rejected),
        (
            &already_known,
            runtime.private_config(),
            WindowReplay::Rejected,
        ),
        (
            &first_confirmed,
            runtime.private_config(),
            WindowReplay::AlreadyApplied,
        ),
        (
            &second_confirmed,
            second.private_config(),
            WindowReplay::AlreadyApplied,
        ),
    ] {
        let replay = window_replay_entry_after(&previous, envelope, author);
        assert_eq!(
            apply_window_replay(&mint, &localstore, &replay).await,
            expected,
            "{} replayed after confirmation",
            envelope.operation.kind()
        );
        previous = replay;
    }
}

/// Members of a federation with an accepted Bark application.
#[cfg(feature = "federation-bark")]
fn runtimes_with_bark_application() -> Vec<FederationRuntimeConfig> {
    use cdk_common::bitcoin::secp256k1::Secp256k1;
    use cdk_federation_bark::{
        federation_bark_frost_applications, FederationBarkFrostApplicationConfig,
        FederationBarkPolicyConfig, FederationBarkReceiveAntiDosPolicy,
        FederationBarkRecoveryApplicationConfig, FederationBarkRecoverySetupConfig,
    };

    runtime_configs_with_signature_threshold(2)
        .into_iter()
        .map(|mut runtime| {
            attach_address_application(&mut runtime);
            let public = runtime.public_config().clone();
            let wallet = public.frost_wallet.clone().expect("wallet config");
            let ark_server = cdk_common::bitcoin::secp256k1::SecretKey::from_slice(&[72; 32])
                .expect("Ark server key")
                .public_key(&Secp256k1::new());
            let bark = FederationBarkFrostApplicationConfig::new(
                &public,
                &wallet.root,
                1,
                cdk_common::bitcoin::Network::Regtest,
                ark_server,
                FederationBarkPolicyConfig::new(
                    0,
                    0,
                    10,
                    5_000,
                    18,
                    18,
                    144,
                    18,
                    30,
                    FederationBarkReceiveAntiDosPolicy::NoProof,
                )
                .expect("Bark policy"),
            )
            .expect("Bark application");
            let recovery = FederationBarkRecoveryApplicationConfig::new(
                &public,
                &wallet.root,
                FederationBarkRecoverySetupConfig {
                    application_key_epoch: 1,
                    network: cdk_common::bitcoin::Network::Regtest,
                    minimum_confirmations: 2,
                    fee_policy_version: 1,
                },
            )
            .expect("Bark recovery application");
            let applications =
                federation_bark_frost_applications(&public, &wallet.root, bark, recovery)
                    .expect("Bark applications");
            runtime.public_config_mut().frost_wallet = Some(
                cdk_common::federation::FederationFrostWalletConfig::new(
                    &public,
                    wallet.root,
                    wallet.cdk_onchain_application,
                    applications,
                )
                .expect("wallet config with Bark"),
            );
            runtime
        })
        .collect()
}

#[cfg(feature = "federation-bark")]
#[tokio::test]
async fn bark_intent_and_observation_replayed_after_their_window_are_already_applied() {
    use cdk_federation_bark::{
        ark_server_commitment, federation_bark_application, federation_bark_application_operation,
        federation_bark_description_hash, federation_bark_mailbox_scope, FederationBarkActionId,
        FederationBarkDigest, FederationBarkMemberObservation, FederationBarkObservationStatus,
        FederationBarkOperation, FederationBarkReceiveIntent, FederationBarkReceiveProof,
        FederationBarkReceiveSecretAcknowledgement, FederationBarkReceiveSecretBinding,
        FederationBarkUnit, FederationBarkVtxoLocator, FEDERATION_BARK_OPERATION_VERSION,
    };

    let members = runtimes_with_bark_application();
    let actor = &members[0];
    let public = actor.public_config();
    let application = federation_bark_application(public)
        .expect("Bark application")
        .expect("accepted Bark application");
    let digest = |seed: u8| FederationBarkDigest::from_bytes([seed; 32]).expect("Bark digest");
    let mailbox_id = [
        0x02, 0x79, 0xbe, 0x66, 0x7e, 0xf9, 0xdc, 0xbb, 0xac, 0x55, 0xa0, 0x62, 0x95, 0xce, 0x87,
        0x0b, 0x07, 0x02, 0x9b, 0xfc, 0xdb, 0x2d, 0xce, 0x28, 0xd9, 0x59, 0xf2, 0x81, 0x5b, 0x16,
        0xf8, 0x17, 0x98,
    ];
    let mut intent = FederationBarkReceiveIntent {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id: FederationBarkActionId::from_bytes([1; 32]).expect("action ID"),
        quote: "window-replay-bark-quote".to_string(),
        actor: actor.member_id(),
        cashu_amount: Amount::from(100),
        gross_amount: Amount::from(100),
        receive_fee: Amount::ZERO,
        minimum_net_amount: Amount::from(100),
        unit: FederationBarkUnit::Sat,
        description_hash: federation_bark_description_hash(None).expect("description hash"),
        description: None,
        payment_hash: digest(2),
        preimage_commitment: digest(3),
        secret_acknowledgements: Vec::new(),
        destination: FederationBarkVtxoLocator::vtxo_custody(7),
        mailbox_scope: federation_bark_mailbox_scope(&mailbox_id).expect("mailbox scope"),
        mailbox_id,
        ark_server: ark_server_commitment(&application.ark_server_public_key)
            .expect("Ark server commitment"),
        network: application.network,
        minimum_cltv_delta: application.policy.minimum_incoming_cltv_delta,
        fee_policy_version: 1,
        anti_dos_policy_version: 1,
        receive_proof: FederationBarkReceiveProof::NoProof,
        expires_at: 1_900_000_000,
    };
    let binding = FederationBarkReceiveSecretBinding::from_intent(public.federation_id, &intent);
    intent.secret_acknowledgements = members
        .iter()
        .map(|member| {
            FederationBarkReceiveSecretAcknowledgement::new_signed(
                &binding,
                member.private_config(),
            )
            .expect("receive-secret acknowledgement")
        })
        .collect();
    let observer = &members[1];
    let observation = observer.operation_envelope(
        federation_bark_application_operation(FederationBarkOperation::MemberObservation(
            FederationBarkMemberObservation {
                version: FEDERATION_BARK_OPERATION_VERSION,
                action_id: intent.action_id,
                quote: Some(intent.quote.clone()),
                observer: observer.member_id(),
                observation_epoch: 1,
                source_scope: intent.ark_server,
                payment_hash: Some(intent.payment_hash),
                status: FederationBarkObservationStatus::Pending,
                amount: Amount::ZERO,
                fee: Amount::ZERO,
                result_hash: digest(6),
            },
        ))
        .expect("Bark observation operation"),
    );
    let intent = actor.operation_envelope(
        federation_bark_application_operation(FederationBarkOperation::ReceiveIntent(intent))
            .expect("Bark application operation"),
    );

    let (mint, localstore) = federated_test_mint(actor.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    for envelope in [&intent, &observation] {
        let entry = appended_entry(&mut journal, envelope.clone());
        persist_and_apply_entry(&mint, &entry).await;
    }

    let intent_replay = window_replay_entry(&journal, &intent, actor.private_config());
    assert_eq!(
        apply_window_replay(&mint, &localstore, &intent_replay).await,
        WindowReplay::AlreadyApplied
    );
    let observation_replay =
        window_replay_entry_after(&intent_replay, &observation, observer.private_config());
    assert_eq!(
        apply_window_replay(&mint, &localstore, &observation_replay).await,
        WindowReplay::AlreadyApplied
    );
}

#[cfg(feature = "federation-bark")]
#[tokio::test]
async fn bark_payment_succeeded_rejects_forged_evidence_certificate_during_consensus_apply() {
    use cdk_common::bitcoin::hashes::{sha256, Hash};
    use cdk_common::federation::FederationOperationSignature;
    use cdk_common::nuts::{MeltQuoteState, PaymentMethod};
    use cdk_federation_bark::{
        ark_server_commitment, federation_bark_application, federation_bark_application_operation,
        FederationBarkActionId, FederationBarkActionKind, FederationBarkActionPlan,
        FederationBarkActionTransition, FederationBarkArtifact, FederationBarkArtifactKind,
        FederationBarkDigest, FederationBarkEvidenceAttestation, FederationBarkEvidenceBinding,
        FederationBarkEvidenceCertificate, FederationBarkEvidencePhase, FederationBarkExternalId,
        FederationBarkObservationStatus, FederationBarkOperation, FederationBarkSemanticPhase,
        FederationBarkVtxoId, FederationBarkVtxoInput, FederationBarkVtxoLocator,
        FederationBarkVtxoOutput, FederationBarkVtxoState, FederationBarkVtxoTransition,
        FEDERATION_BARK_OPERATION_VERSION,
    };

    let members = runtimes_with_bark_application();
    let actor = &members[0];
    let public = actor.public_config();
    let application = federation_bark_application(public)
        .expect("Bark application")
        .expect("accepted Bark application");
    let source_scope =
        ark_server_commitment(&application.ark_server_public_key).expect("source scope");

    let (mint, localstore) = federated_test_mint(actor.clone()).await;
    let mut journal = InMemoryFederationJournal::new();

    // 1. Seed a pending melt quote and an accepted Bark LightningSend in SendHtlcsCosigned state.
    let quote_id = QuoteId::new();
    let preimage = [0x42_u8; 32];
    let payment_hash =
        FederationBarkDigest::from_bytes(sha256::Hash::hash(&preimage).to_byte_array())
            .expect("payment hash");
    let invoice = {
        let invoice_sk =
            cdk_common::bitcoin::secp256k1::SecretKey::from_slice(&[0x51; 32]).expect("invoice sk");
        let secp = cdk_common::bitcoin::secp256k1::Secp256k1::new();
        lightning_invoice::InvoiceBuilder::new(lightning_invoice::Currency::Regtest)
            .description("bark-forged-cert".to_string())
            .payment_hash(sha256::Hash::hash(&preimage))
            .payment_secret(lightning_invoice::PaymentSecret([42u8; 32]))
            .amount_milli_satoshis(100_000)
            .current_timestamp()
            .min_final_cltv_expiry_delta(144)
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &invoice_sk))
            .expect("signed invoice")
    };
    let mut melt_quote = cdk_common::mint::MeltQuote::new(
        Some(quote_id.clone()),
        cdk_common::mint::MeltPaymentRequest::Bolt11 {
            bolt11: invoice.clone(),
        },
        CurrencyUnit::Sat,
        cdk_common::Amount::new(100, CurrencyUnit::Sat),
        cdk_common::Amount::new(10, CurrencyUnit::Sat),
        4_000_000_000,
        Some(cdk_common::payment::PaymentIdentifier::PaymentHash(
            payment_hash.to_bytes(),
        )),
        None,
        PaymentMethod::Known(KnownMethod::Bolt11),
        None,
        None,
    );
    melt_quote.state = MeltQuoteState::Pending;
    let melt_env = actor
        .melt_operation(cdk_common::nuts::MeltRequest::new(
            quote_id.clone(),
            Vec::new(),
            None,
        ))
        .expect("melt env");
    let mut melt_entry = appended_entry(&mut journal, melt_env);
    melt_entry.application = FederationApplicationState::Applied {};
    let saga_id = uuid::Uuid::new_v4();
    {
        let mut tx = localstore.begin_transaction().await.expect("begin tx");
        tx.add_melt_quote(melt_quote).await.expect("add melt quote");
        tx.add_melt_request(
            &quote_id,
            cdk_common::Amount::new(110, CurrencyUnit::Sat),
            cdk_common::Amount::new(0, CurrencyUnit::Sat),
        )
        .await
        .expect("add melt request");
        tx.add_federation_journal_entry(&melt_entry)
            .await
            .expect("add melt entry");
        let mut saga = cdk_common::mint::Saga::new_melt(
            saga_id,
            cdk_common::mint::MeltSagaState::PaymentAttempted,
            quote_id.to_string(),
        );
        saga.federation_operation_id = Some(melt_entry.operation_id.to_string());
        tx.add_saga(&saga).await.expect("add melt saga");
        tx.commit().await.expect("commit melt quote");
    }

    let action_id = FederationBarkActionId::from_bytes([0x11; 32]).expect("action id");
    let pred_op_id = melt_entry.operation_id;
    let input_vtxo_id = FederationBarkVtxoId::from_bytes([0x21; 36]).expect("input vtxo id");
    let htlc_vtxo_id = FederationBarkVtxoId::from_bytes([0x22; 36]).expect("htlc vtxo id");
    let vtxo_bytes = vec![0xaa; 32];
    let vtxo_hash =
        FederationBarkDigest::from_bytes(sha256::Hash::hash(&vtxo_bytes).to_byte_array())
            .expect("vtxo hash");
    let htlc_bytes = vec![0xbb; 32];
    let htlc_hash =
        FederationBarkDigest::from_bytes(sha256::Hash::hash(&htlc_bytes).to_byte_array())
            .expect("htlc hash");
    let mut send_plan = FederationBarkActionPlan {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id,
        quote: Some(quote_id.to_string()),
        kind: FederationBarkActionKind::LightningSend,
        actor: actor.member_id(),
        predecessor_operation_id: pred_op_id,
        payment_hash: Some(payment_hash),
        inputs: vec![FederationBarkVtxoInput {
            vtxo_id: input_vtxo_id,
            locator: FederationBarkVtxoLocator::vtxo_custody(0),
            amount: Amount::from(110),
        }],
        outputs: vec![FederationBarkVtxoOutput {
            locator: FederationBarkVtxoLocator::vtxo_custody(1),
            amount: Amount::ZERO,
            artifact_hash: vtxo_hash,
        }],
        revocation_locator: Some(FederationBarkVtxoLocator::vtxo_custody(2)),
        external_amount: Amount::from(100),
        fee_amount: Amount::from(10),
        fee_bound: Amount::from(10),
        certified_receive_htlcs: None,
        artifacts: Vec::new(),
        external_id: FederationBarkExternalId::derive_lightning_send(action_id, pred_op_id, 1)
            .expect("ext id"),
        signer_set: vec![members[0].member_id(), members[1].member_id()],
        attempt: 1,
        expires_at: 2_000,
    };
    send_plan
        .bind_lightning_send_artifacts(&invoice)
        .expect("bind send artifacts");
    let send_plan_op = FederationBarkOperation::ActionPlan(send_plan.clone());
    let send_plan_commitment = send_plan_op.commitment().expect("plan commitment");
    let send_plan_app = federation_bark_application_operation(send_plan_op).expect("plan app op");
    let send_plan_env = actor.operation_envelope(send_plan_app.clone());
    let send_plan_op_id = send_plan_env.operation_id().expect("send plan op id");

    let ark_result_bytes = b"ark-htlc-cosign-result".to_vec();
    let htlc_result_hash =
        FederationBarkDigest::from_bytes(sha256::Hash::hash(&ark_result_bytes).to_byte_array())
            .expect("htlc result");
    let mut cosigned_artifacts = vec![
        FederationBarkArtifact {
            kind: FederationBarkArtifactKind::Vtxo,
            hash: vtxo_hash,
            bytes: vtxo_bytes.clone(),
        },
        FederationBarkArtifact {
            kind: FederationBarkArtifactKind::Vtxo,
            hash: htlc_hash,
            bytes: htlc_bytes.clone(),
        },
        FederationBarkArtifact {
            kind: FederationBarkArtifactKind::ArkResult,
            hash: htlc_result_hash,
            bytes: ark_result_bytes,
        },
    ];
    cosigned_artifacts.sort();
    let mut cosigned_transitions = vec![
        FederationBarkVtxoTransition {
            vtxo_id: input_vtxo_id,
            locator: FederationBarkVtxoLocator::vtxo_custody(0),
            amount: Amount::from(110),
            expiry_height: 2_000,
            previous_state: Some(FederationBarkVtxoState::Reserved),
            new_state: FederationBarkVtxoState::Spent,
            artifact_hash: vtxo_hash,
        },
        FederationBarkVtxoTransition {
            vtxo_id: htlc_vtxo_id,
            locator: FederationBarkVtxoLocator::vtxo_custody(1),
            amount: Amount::from(110),
            expiry_height: 2_000,
            previous_state: None,
            new_state: FederationBarkVtxoState::PendingSpend,
            artifact_hash: htlc_hash,
        },
    ];
    cosigned_transitions.sort();
    let cosigned = FederationBarkActionTransition {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id,
        quote: Some(quote_id.to_string()),
        phase: FederationBarkSemanticPhase::SendHtlcsCosigned,
        actor: actor.member_id(),
        plan_operation_id: send_plan_op_id,
        predecessor_operation_id: send_plan_op_id,
        payment_hash: Some(payment_hash),
        attempt: 1,
        signer_set: send_plan.signer_set.clone(),
        request_hash: send_plan_commitment,
        result_hash: htlc_result_hash,
        evidence_certificate: None,
        resumed_round_attempt: None,
        external_id: send_plan.external_id,
        artifacts: cosigned_artifacts,
        vtxo_transitions: cosigned_transitions,
    };
    let cosigned_op = FederationBarkOperation::ActionTransition(cosigned);
    let cosigned_app = federation_bark_application_operation(cosigned_op).expect("cosigned app");
    let cosigned_env = actor.operation_envelope(cosigned_app.clone());
    // Seed a spendable input VTXO in the Bark projection via the normal receive lifecycle
    // (ClaimPlanned with certified HTLC -> ReceivePreimageDisclosed -> ReceiveClaimed).
    let seed_action_id = FederationBarkActionId::from_bytes([0x09; 32]).expect("seed action id");
    let seed_htlc_vtxo_id = FederationBarkVtxoId::from_bytes([0x08; 36]).expect("seed htlc id");
    let seed_htlc_bytes = vec![0x99; 32];
    let seed_htlc_hash =
        FederationBarkDigest::from_bytes(sha256::Hash::hash(&seed_htlc_bytes).to_byte_array())
            .expect("seed htlc hash");
    let seed_preimage = [0x91_u8; 32];
    let seed_payment_hash =
        FederationBarkDigest::from_bytes(sha256::Hash::hash(&seed_preimage).to_byte_array())
            .expect("seed ph");
    let seed_invoice = {
        let invoice_sk = cdk_common::bitcoin::secp256k1::SecretKey::from_slice(&[0x52; 32])
            .expect("seed invoice sk");
        let secp = cdk_common::bitcoin::secp256k1::Secp256k1::new();
        lightning_invoice::InvoiceBuilder::new(lightning_invoice::Currency::Regtest)
            .description(String::new())
            .payment_hash(sha256::Hash::hash(&seed_preimage))
            .payment_secret(lightning_invoice::PaymentSecret([43u8; 32]))
            .amount_milli_satoshis(110_000)
            .current_timestamp()
            .min_final_cltv_expiry_delta(u64::from(application.policy.minimum_incoming_cltv_delta))
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &invoice_sk))
            .expect("seed invoice")
    };
    let seed_expires_at = seed_invoice.expires_at().expect("seed expiry").as_secs();
    let seed_mailbox_id = [
        0x02, 0x79, 0xbe, 0x66, 0x7e, 0xf9, 0xdc, 0xbb, 0xac, 0x55, 0xa0, 0x62, 0x95, 0xce, 0x87,
        0x0b, 0x07, 0x02, 0x9b, 0xfc, 0xdb, 0x2d, 0xce, 0x28, 0xd9, 0x59, 0xf2, 0x81, 0x5b, 0x16,
        0xf8, 0x17, 0x98,
    ];
    let mut seed_intent = cdk_federation_bark::FederationBarkReceiveIntent {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id: seed_action_id,
        quote: "seed-bark-receive".to_string(),
        actor: actor.member_id(),
        cashu_amount: Amount::from(110),
        gross_amount: Amount::from(110),
        receive_fee: Amount::ZERO,
        minimum_net_amount: Amount::from(110),
        unit: cdk_federation_bark::FederationBarkUnit::Sat,
        description_hash: cdk_federation_bark::federation_bark_description_hash(None)
            .expect("desc hash"),
        description: None,
        payment_hash: seed_payment_hash,
        preimage_commitment: FederationBarkDigest::from_bytes([0x03; 32]).expect("preimage comm"),
        secret_acknowledgements: Vec::new(),
        destination: FederationBarkVtxoLocator::vtxo_custody(9),
        mailbox_scope: cdk_federation_bark::federation_bark_mailbox_scope(&seed_mailbox_id)
            .expect("mailbox scope"),
        mailbox_id: seed_mailbox_id,
        ark_server: source_scope,
        network: application.network,
        minimum_cltv_delta: application.policy.minimum_incoming_cltv_delta,
        fee_policy_version: 1,
        anti_dos_policy_version: 1,
        receive_proof: cdk_federation_bark::FederationBarkReceiveProof::NoProof,
        expires_at: seed_expires_at,
    };
    let seed_secret_binding = cdk_federation_bark::FederationBarkReceiveSecretBinding::from_intent(
        public.federation_id,
        &seed_intent,
    );
    seed_intent.secret_acknowledgements = members
        .iter()
        .map(|member| {
            cdk_federation_bark::FederationBarkReceiveSecretAcknowledgement::new_signed(
                &seed_secret_binding,
                member.private_config(),
            )
            .expect("ack")
        })
        .collect();
    let seed_intent_app = federation_bark_application_operation(
        FederationBarkOperation::ReceiveIntent(seed_intent.clone()),
    )
    .expect("seed intent app");
    let mut seed_intent_entry = appended_entry(
        &mut journal,
        actor.operation_envelope(seed_intent_app.clone()),
    );
    seed_intent_entry.application = FederationApplicationState::Applied {};
    let seed_prepared = cdk_federation_bark::FederationBarkReceivePrepared::from_invoice(
        actor.member_id(),
        seed_intent_entry.operation_id,
        &seed_intent,
        seed_invoice,
    )
    .expect("seed prepared");
    let seed_prepared_app = federation_bark_application_operation(
        FederationBarkOperation::ReceivePrepared(seed_prepared),
    )
    .expect("seed prepared app");
    let mut seed_prepared_entry = appended_entry(
        &mut journal,
        actor.operation_envelope(seed_prepared_app.clone()),
    );
    seed_prepared_entry.application = FederationApplicationState::Applied {};
    let seed_pred_op_id = seed_prepared_entry.operation_id;
    let seed_req_hash = FederationBarkDigest::from_bytes([0x0c; 32]).expect("seed req");
    let seed_obs_transitions = vec![FederationBarkVtxoTransition {
        vtxo_id: seed_htlc_vtxo_id,
        locator: FederationBarkVtxoLocator::vtxo_custody(9),
        amount: Amount::from(110),
        expiry_height: 2_000,
        previous_state: None,
        new_state: FederationBarkVtxoState::Observed,
        artifact_hash: seed_htlc_hash,
    }];
    let seed_plan_artifacts = vec![FederationBarkArtifact {
        kind: FederationBarkArtifactKind::Vtxo,
        hash: seed_htlc_hash,
        bytes: seed_htlc_bytes.clone(),
    }];
    let seed_pkg_hash = cdk_federation_bark::federation_bark_receive_htlc_package_hash(
        2_000,
        seed_req_hash,
        &seed_obs_transitions,
        &seed_plan_artifacts,
    )
    .expect("seed pkg hash");
    let seed_ready_binding = FederationBarkEvidenceBinding {
        version: cdk_federation_bark::FEDERATION_BARK_EVIDENCE_CERTIFICATE_VERSION,
        federation_id: public.federation_id,
        config_digest: public.config_digest().expect("config digest"),
        application_key_epoch: application.application_key_epoch,
        phase: FederationBarkEvidencePhase::ReceiveHtlcsReady,
        action_id: seed_action_id,
        quote: "seed-bark-receive".to_string(),
        evidence_operation_id: seed_pred_op_id,
        payment_hash: seed_payment_hash,
        source_scope,
        status: FederationBarkObservationStatus::Accepted,
        amount: Amount::from(110),
        fee: Amount::ZERO,
        evidence_digest: seed_pkg_hash,
        attempt: 1,
    };
    let seed_ready_cert = FederationBarkEvidenceCertificate {
        attestations: vec![
            FederationBarkEvidenceAttestation::new_signed(
                &seed_ready_binding,
                public,
                members[0].private_config(),
            )
            .expect("sign 0"),
            FederationBarkEvidenceAttestation::new_signed(
                &seed_ready_binding,
                public,
                members[1].private_config(),
            )
            .expect("sign 1"),
        ],
        binding: seed_ready_binding,
    };
    let seed_claim_plan = FederationBarkActionPlan {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id: seed_action_id,
        quote: Some("seed-bark-receive".to_string()),
        kind: FederationBarkActionKind::IncomingClaim,
        actor: actor.member_id(),
        predecessor_operation_id: seed_pred_op_id,
        payment_hash: Some(seed_payment_hash),
        inputs: vec![FederationBarkVtxoInput {
            vtxo_id: seed_htlc_vtxo_id,
            locator: FederationBarkVtxoLocator::vtxo_custody(9),
            amount: Amount::from(110),
        }],
        outputs: vec![FederationBarkVtxoOutput {
            locator: FederationBarkVtxoLocator::vtxo_custody(0),
            amount: Amount::from(110),
            artifact_hash: seed_htlc_hash,
        }],
        revocation_locator: None,
        external_amount: Amount::ZERO,
        fee_amount: Amount::ZERO,
        fee_bound: Amount::ZERO,
        certified_receive_htlcs: Some(Box::new(
            cdk_federation_bark::FederationBarkCertifiedReceiveHtlcs {
                version: FEDERATION_BARK_OPERATION_VERSION,
                minimum_expiry: 2_000,
                request_hash: seed_req_hash,
                vtxo_transitions: seed_obs_transitions,
                certificate: seed_ready_cert,
            },
        )),
        artifacts: seed_plan_artifacts,
        external_id: FederationBarkExternalId::from_bytes([0x0e; 32]).expect("seed ext"),
        signer_set: send_plan.signer_set.clone(),
        attempt: 1,
        expires_at: 2_000,
    };
    let seed_claim_plan_app =
        federation_bark_application_operation(FederationBarkOperation::ActionPlan(seed_claim_plan))
            .expect("seed claim plan app");
    let mut seed_claim_plan_entry = appended_entry(
        &mut journal,
        actor.operation_envelope(seed_claim_plan_app.clone()),
    );
    seed_claim_plan_entry.application = FederationApplicationState::Applied {};

    let seed_disclose = FederationBarkActionTransition {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id: seed_action_id,
        quote: Some("seed-bark-receive".to_string()),
        phase: FederationBarkSemanticPhase::ReceivePreimageDisclosed,
        actor: actor.member_id(),
        plan_operation_id: seed_claim_plan_entry.operation_id,
        predecessor_operation_id: seed_claim_plan_entry.operation_id,
        payment_hash: Some(seed_payment_hash),
        attempt: 1,
        signer_set: send_plan.signer_set.clone(),
        request_hash: seed_req_hash,
        result_hash: FederationBarkDigest::from_bytes([0x0f; 32]).expect("seed disc"),
        evidence_certificate: None,
        resumed_round_attempt: None,
        external_id: FederationBarkExternalId::from_bytes([0x0e; 32]).expect("seed ext"),
        artifacts: vec![FederationBarkArtifact {
            kind: FederationBarkArtifactKind::Vtxo,
            hash: seed_htlc_hash,
            bytes: seed_htlc_bytes.clone(),
        }],
        vtxo_transitions: vec![FederationBarkVtxoTransition {
            vtxo_id: seed_htlc_vtxo_id,
            locator: FederationBarkVtxoLocator::vtxo_custody(9),
            amount: Amount::from(110),
            expiry_height: 2_000,
            previous_state: Some(FederationBarkVtxoState::Reserved),
            new_state: FederationBarkVtxoState::PendingSpend,
            artifact_hash: seed_htlc_hash,
        }],
    };
    let seed_disclose_app = federation_bark_application_operation(
        FederationBarkOperation::ActionTransition(seed_disclose),
    )
    .expect("seed disclose app");
    let mut seed_disclose_entry = appended_entry(
        &mut journal,
        actor.operation_envelope(seed_disclose_app.clone()),
    );
    seed_disclose_entry.application = FederationApplicationState::Applied {};

    let mut seed_claim_artifacts = vec![
        FederationBarkArtifact {
            kind: FederationBarkArtifactKind::Vtxo,
            hash: seed_htlc_hash,
            bytes: seed_htlc_bytes,
        },
        FederationBarkArtifact {
            kind: FederationBarkArtifactKind::Vtxo,
            hash: vtxo_hash,
            bytes: vtxo_bytes.clone(),
        },
    ];
    seed_claim_artifacts.sort();
    let mut seed_claim_transitions = vec![
        FederationBarkVtxoTransition {
            vtxo_id: seed_htlc_vtxo_id,
            locator: FederationBarkVtxoLocator::vtxo_custody(9),
            amount: Amount::from(110),
            expiry_height: 2_000,
            previous_state: Some(FederationBarkVtxoState::PendingSpend),
            new_state: FederationBarkVtxoState::Spent,
            artifact_hash: seed_htlc_hash,
        },
        FederationBarkVtxoTransition {
            vtxo_id: input_vtxo_id,
            locator: FederationBarkVtxoLocator::vtxo_custody(0),
            amount: Amount::from(110),
            expiry_height: 2_000,
            previous_state: None,
            new_state: FederationBarkVtxoState::Spendable,
            artifact_hash: vtxo_hash,
        },
    ];
    seed_claim_transitions.sort();
    let seed_claim = FederationBarkActionTransition {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id: seed_action_id,
        quote: Some("seed-bark-receive".to_string()),
        phase: FederationBarkSemanticPhase::ReceiveClaimed,
        actor: actor.member_id(),
        plan_operation_id: seed_claim_plan_entry.operation_id,
        predecessor_operation_id: seed_disclose_entry.operation_id,
        payment_hash: Some(seed_payment_hash),
        attempt: 1,
        signer_set: send_plan.signer_set.clone(),
        request_hash: FederationBarkDigest::from_bytes([0x0f; 32]).expect("seed disc"),
        result_hash: FederationBarkDigest::from_bytes([0x10; 32]).expect("seed claimed"),
        evidence_certificate: None,
        resumed_round_attempt: None,
        external_id: FederationBarkExternalId::from_bytes([0x0e; 32]).expect("seed ext"),
        artifacts: seed_claim_artifacts,
        vtxo_transitions: seed_claim_transitions,
    };
    let seed_claim_app = federation_bark_application_operation(
        FederationBarkOperation::ActionTransition(seed_claim),
    )
    .expect("seed claim app");
    let mut applied_seed_entry = appended_entry(
        &mut journal,
        actor.operation_envelope(seed_claim_app.clone()),
    );
    applied_seed_entry.application = FederationApplicationState::Applied {};

    let send_plan_entry = appended_entry(&mut journal, send_plan_env);
    let cosigned_entry = appended_entry(&mut journal, cosigned_env);
    let mut applied_plan_entry = send_plan_entry.clone();
    applied_plan_entry.application = FederationApplicationState::Applied {};
    let mut applied_cosigned_entry = cosigned_entry.clone();
    applied_cosigned_entry.application = FederationApplicationState::Applied {};
    {
        let mut tx = localstore.begin_transaction().await.expect("begin tx");
        for (entry, app_op) in [
            (&seed_intent_entry, &seed_intent_app),
            (&seed_prepared_entry, &seed_prepared_app),
            (&seed_claim_plan_entry, &seed_claim_plan_app),
            (&seed_disclose_entry, &seed_disclose_app),
            (&applied_seed_entry, &seed_claim_app),
            (&applied_plan_entry, &send_plan_app),
            (&applied_cosigned_entry, &cosigned_app),
        ] {
            tx.add_federation_journal_entry(entry)
                .await
                .expect("add setup entry");
            tx.apply_federation_application_operation(
                entry,
                match app_op {
                    FederationOperation::Application(app) => app,
                    _ => panic!("expected application"),
                },
            )
            .await
            .expect("apply setup projection");
        }
        tx.commit().await.expect("commit setup");
    }

    // 2. Construct a PaymentSucceeded transition carrying a FORGED EvidenceCertificate
    //    (matching every binding field, but with forged invalid signatures `[1; 64]`).
    let mut result_bytes = b"cdk/bark/send-payment-succeeded/v1".to_vec();
    result_bytes.extend_from_slice(&action_id.to_bytes());
    result_bytes.extend_from_slice(&htlc_result_hash.to_bytes());
    result_bytes.extend_from_slice(&preimage);
    let result_hash =
        FederationBarkDigest::from_bytes(sha256::Hash::hash(&result_bytes).to_byte_array())
            .expect("result hash");
    let proof_hash =
        FederationBarkDigest::from_bytes(sha256::Hash::hash(&preimage).to_byte_array())
            .expect("proof hash");
    let binding = FederationBarkEvidenceBinding {
        version: cdk_federation_bark::FEDERATION_BARK_EVIDENCE_CERTIFICATE_VERSION,
        federation_id: public.federation_id,
        config_digest: public.config_digest().expect("config digest"),
        application_key_epoch: application.application_key_epoch,
        phase: FederationBarkEvidencePhase::SendSucceeded,
        action_id,
        quote: quote_id.to_string(),
        evidence_operation_id: cosigned_entry.operation_id,
        payment_hash,
        source_scope,
        status: FederationBarkObservationStatus::Succeeded,
        amount: send_plan.external_amount,
        fee: send_plan.fee_amount,
        evidence_digest: result_hash,
        attempt: 1,
    };
    let forged_cert = FederationBarkEvidenceCertificate {
        binding: binding.clone(),
        attestations: vec![
            FederationBarkEvidenceAttestation {
                signer: members[0].member_id(),
                signature: FederationOperationSignature::from_bytes([1; 64]),
            },
            FederationBarkEvidenceAttestation {
                signer: members[1].member_id(),
                signature: FederationOperationSignature::from_bytes([2; 64]),
            },
        ],
    };
    let mut forged_artifacts = vec![
        FederationBarkArtifact {
            kind: FederationBarkArtifactKind::Proof,
            hash: proof_hash,
            bytes: preimage.to_vec(),
        },
        FederationBarkArtifact {
            kind: FederationBarkArtifactKind::Vtxo,
            hash: htlc_hash,
            bytes: htlc_bytes,
        },
    ];
    forged_artifacts.sort();
    let base_succeeded = FederationBarkActionTransition {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id,
        quote: Some(quote_id.to_string()),
        phase: FederationBarkSemanticPhase::PaymentSucceeded,
        actor: actor.member_id(),
        plan_operation_id: send_plan_entry.operation_id,
        predecessor_operation_id: cosigned_entry.operation_id,
        payment_hash: Some(payment_hash),
        attempt: 1,
        signer_set: send_plan.signer_set.clone(),
        request_hash: htlc_result_hash,
        result_hash,
        evidence_certificate: None,
        resumed_round_attempt: None,
        external_id: send_plan.external_id,
        artifacts: forged_artifacts,
        vtxo_transitions: vec![FederationBarkVtxoTransition {
            vtxo_id: htlc_vtxo_id,
            locator: FederationBarkVtxoLocator::vtxo_custody(1),
            amount: Amount::from(110),
            expiry_height: 2_000,
            previous_state: Some(FederationBarkVtxoState::PendingSpend),
            new_state: FederationBarkVtxoState::Spent,
            artifact_hash: htlc_hash,
        }],
    };
    let make_next_entry = |prev: &FederationJournalEntry,
                           transition: FederationBarkActionTransition|
     -> FederationJournalEntry {
        let env = actor.operation_envelope(
            federation_bark_application_operation(FederationBarkOperation::ActionTransition(
                transition,
            ))
            .expect("transition app op"),
        );
        let operation_id = env.operation_id().expect("op id");
        let index = prev.index + 1;
        let order_digest = FederationJournalDigest::from_bytes([index as u8; 32]);
        FederationJournalEntry {
            index,
            operation_id,
            conflict_keys: env.operation.conflict_keys(),
            envelope: env,
            previous_order_digest: prev.order_digest,
            order_digest,
            consensus_evidence: None,
            application: FederationApplicationState::Accepted {},
        }
    };

    // 3. Apply a PaymentSucceeded with forged signatures directly through consensus apply
    //    (simulating a Byzantine AlephBFT peer unit bypassing local HTTP admission).
    let mut forged_succeeded = base_succeeded.clone();
    forged_succeeded.evidence_certificate = Some(Box::new(forged_cert));
    let forged_entry = make_next_entry(&cosigned_entry, forged_succeeded);
    {
        let mut tx = localstore.begin_transaction().await.expect("begin tx");
        tx.add_federation_journal_entry(&forged_entry)
            .await
            .expect("add forged entry");
        tx.commit().await.expect("commit forged entry");
    }
    mint.apply_federation_journal_entries_batch(std::slice::from_ref(&forged_entry), true)
        .await
        .expect("journal apply must complete cleanly");

    let stored = localstore
        .get_federation_journal_entry(
            FederationJournalEntryKey::Operation(forged_entry.operation_id),
            None,
        )
        .await
        .expect("read stored forged entry")
        .expect("forged entry exists");
    assert!(
        matches!(stored.application, FederationApplicationState::Rejected { .. }),
        "PaymentSucceeded with forged evidence certificate signatures must be rejected during consensus apply, got: {:?}",
        stored.application
    );
    let stored_quote = localstore
        .get_melt_quote(&quote_id)
        .await
        .expect("read melt quote")
        .expect("melt quote exists");
    assert_eq!(
        stored_quote.state,
        MeltQuoteState::Pending,
        "melt quote must NOT settle on forged PaymentSucceeded certificate"
    );
    let pending_htlc = mint
        .federation_bark_store()
        .expect("bark store")
        .bark_vtxos(&[htlc_vtxo_id])
        .await
        .expect("read htlc vtxo");
    assert_eq!(pending_htlc.len(), 1);
    assert_eq!(pending_htlc[0].state, FederationBarkVtxoState::PendingSpend);
    assert!(
        localstore
            .get_incomplete_sagas(cdk_common::mint::OperationKind::Melt)
            .await
            .expect("read sagas")
            .iter()
            .any(|saga| saga.operation_id == saga_id),
        "melt saga must remain pending after forged certificate rejection"
    );

    // 4. Sub-threshold (1 valid signature when threshold is 2) is also rejected.
    let mut sub_threshold = base_succeeded.clone();
    sub_threshold.evidence_certificate = Some(Box::new(FederationBarkEvidenceCertificate {
        binding: binding.clone(),
        attestations: vec![FederationBarkEvidenceAttestation::new_signed(
            &binding,
            public,
            members[0].private_config(),
        )
        .expect("sign member 0")],
    }));
    let sub_entry = make_next_entry(&forged_entry, sub_threshold);
    {
        let mut tx = localstore.begin_transaction().await.expect("begin tx");
        tx.add_federation_journal_entry(&sub_entry)
            .await
            .expect("add sub entry");
        tx.commit().await.expect("commit sub entry");
    }
    mint.apply_federation_journal_entries_batch(std::slice::from_ref(&sub_entry), true)
        .await
        .expect("sub-threshold apply must complete cleanly");
    let stored_sub = localstore
        .get_federation_journal_entry(
            FederationJournalEntryKey::Operation(sub_entry.operation_id),
            None,
        )
        .await
        .expect("read sub entry")
        .expect("sub entry exists");
    assert!(
        matches!(
            stored_sub.application,
            FederationApplicationState::Rejected { .. }
        ),
        "sub-threshold PaymentSucceeded certificate must be rejected, got: {:?}",
        stored_sub.application
    );

    // 5. A legitimately threshold-signed (2-of-3) PaymentSucceeded certificate applies and settles.
    let mut valid_succeeded = base_succeeded;
    valid_succeeded.evidence_certificate = Some(Box::new(FederationBarkEvidenceCertificate {
        binding: binding.clone(),
        attestations: vec![
            FederationBarkEvidenceAttestation::new_signed(
                &binding,
                public,
                members[0].private_config(),
            )
            .expect("sign member 0"),
            FederationBarkEvidenceAttestation::new_signed(
                &binding,
                public,
                members[1].private_config(),
            )
            .expect("sign member 1"),
        ],
    }));
    let valid_entry = make_next_entry(&sub_entry, valid_succeeded);
    {
        let mut tx = localstore.begin_transaction().await.expect("begin tx");
        tx.add_federation_journal_entry(&valid_entry)
            .await
            .expect("add valid entry");
        tx.commit().await.expect("commit valid entry");
    }
    mint.apply_federation_journal_entries_batch(std::slice::from_ref(&valid_entry), true)
        .await
        .expect("valid PaymentSucceeded apply must succeed");
    let stored_valid = localstore
        .get_federation_journal_entry(
            FederationJournalEntryKey::Operation(valid_entry.operation_id),
            None,
        )
        .await
        .expect("read valid entry")
        .expect("valid entry exists");
    assert!(
        matches!(
            stored_valid.application,
            FederationApplicationState::Applied {}
        ),
        "valid threshold-signed PaymentSucceeded certificate must apply, got: {:?}",
        stored_valid.application
    );
    assert!(
        !localstore
            .get_incomplete_sagas(cdk_common::mint::OperationKind::Melt)
            .await
            .expect("read settled sagas")
            .iter()
            .any(|saga| saga.operation_id == saga_id),
        "melt saga must finalize on valid threshold-signed PaymentSucceeded certificate"
    );
    let settled_htlc = mint
        .federation_bark_store()
        .expect("bark store")
        .bark_vtxos(&[htlc_vtxo_id])
        .await
        .expect("read htlc vtxo");
    assert_eq!(settled_htlc.len(), 1);
    assert_eq!(settled_htlc[0].state, FederationBarkVtxoState::Spent);
}

#[tokio::test]
async fn post_window_rejected_mismatched_quote_does_not_shadow_applied_quote_or_fork_members() {
    let runtime_config = runtime_config();
    let (mint_full, db_full) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();

    // Session 0: apply MintQuote(Q) and MeltQuote(MQ).
    let mint_quote_id = QuoteId::new();
    let mint_quote_env = runtime_config.mint_quote_operation(
        mint_quote_id.clone(),
        MintQuoteRequest::Bolt11(MintQuoteBolt11Request {
            amount: Amount::from(1),
            unit: CurrencyUnit::Sat,
            description: None,
            pubkey: None,
        }),
        MintQuoteResponse::Bolt11(MintQuoteBolt11Response {
            quote: mint_quote_id.to_string(),
            request: format!("invoice-{mint_quote_id}"),
            amount: Some(Amount::from(1)),
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::Known(KnownMethod::Bolt11),
            amount_paid: Amount::ZERO,
            amount_issued: Amount::ZERO,
            updated_at: 0,
            state: MintQuoteState::Unpaid,
            expiry: Some(4_000_000_000),
            pubkey: None,
        }),
    );
    let mint_quote_entry = appended_entry(&mut journal, mint_quote_env);

    let melt_quote_id = QuoteId::new();
    let melt_quote_entry = appended_entry(
        &mut journal,
        melt_quote_op(
            &runtime_config,
            melt_quote_id.clone(),
            pending_melt_quote_request(1_000),
        ),
    );

    for entry in [&mint_quote_entry, &melt_quote_entry] {
        persist_and_apply_entry(&mint_full, entry).await;
    }

    // Session 17: accept + apply-reject a mismatched MintQuote(Q) and mismatched MeltQuote(MQ).
    let mismatched_mint_quote = runtime_config.mint_quote_operation(
        mint_quote_id.clone(),
        MintQuoteRequest::Bolt11(MintQuoteBolt11Request {
            amount: Amount::from(2),
            unit: CurrencyUnit::Sat,
            description: None,
            pubkey: None,
        }),
        MintQuoteResponse::Bolt11(MintQuoteBolt11Response {
            quote: mint_quote_id.to_string(),
            request: format!("mismatched-invoice-{mint_quote_id}"),
            amount: Some(Amount::from(2)),
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::Known(KnownMethod::Bolt11),
            amount_paid: Amount::ZERO,
            amount_issued: Amount::ZERO,
            updated_at: 0,
            state: MintQuoteState::Unpaid,
            expiry: Some(4_000_000_000),
            pubkey: None,
        }),
    );
    let mismatched_mint_entry = window_replay_entry(
        &journal,
        &mismatched_mint_quote,
        runtime_config.private_config(),
    );

    let mismatched_melt_quote = melt_quote_op(
        &runtime_config,
        melt_quote_id.clone(),
        pending_melt_quote_request(2_000),
    );
    let mismatched_melt_entry = window_replay_entry_after(
        &mismatched_mint_entry,
        &mismatched_melt_quote,
        runtime_config.private_config(),
    );

    for entry in [&mismatched_mint_entry, &mismatched_melt_entry] {
        persist_journal_entry(&db_full, entry).await;
        let outcomes = mint_full
            .apply_federation_journal_entries_batch(std::slice::from_ref(entry), true)
            .await
            .expect("mismatched quote batch apply");
        assert_eq!(outcomes[0].2.status(), FederationOperationStatus::Rejected);
    }

    // Now apply MintQuotePayment(Q), Mint(Q), and Melt(MQ) on BOTH members!
    let paid_env = runtime_config.mint_quote_payment_observation(
        mint_quote_id.clone(),
        PaymentMethod::Known(KnownMethod::Bolt11),
        MintQuoteState::Paid,
        Amount::from(1),
        Amount::ZERO,
        Some("p2-03-paid".to_string()),
    );
    let paid_entry = window_replay_entry_after(
        &mismatched_melt_entry,
        &paid_env,
        runtime_config.private_config(),
    );
    let mint_out = output_for_runtime(&runtime_config, b"p2-03-mint-out");
    let mint_env = runtime_config
        .mint_operation(MintInput::Single(MintRequest {
            quote: mint_quote_id.clone(),
            outputs: vec![mint_out],
            signature: None,
        }))
        .expect("mint op");
    let mint_entry =
        window_replay_entry_after(&paid_entry, &mint_env, runtime_config.private_config());

    let melt_env = runtime_config
        .melt_operation(MeltRequest::new(
            melt_quote_id.clone(),
            vec![
                proof_for_runtime(&runtime_config, "p2-03-melt-in-1"),
                proof_for_runtime(&runtime_config, "p2-03-melt-in-2"),
            ],
            None,
        ))
        .expect("melt op");
    let melt_entry =
        window_replay_entry_after(&mint_entry, &melt_env, runtime_config.private_config());

    for entry in [&paid_entry, &mint_entry, &melt_entry] {
        persist_journal_entry(&db_full, entry).await;
        let outcomes = mint_full
            .apply_federation_journal_entries_batch(std::slice::from_ref(entry), true)
            .await
            .unwrap_or_else(|err| panic!("full-history apply failed: {err:?}"));
        assert_eq!(
            outcomes[0].2.status(),
            FederationOperationStatus::Applied,
            "full-history member must apply post-window operation at index {}",
            entry.index
        );
    }

    // Even after a later rejected Melt on the same quote, the applied Melt index must remain visible
    // and never be shadowed by the higher-indexed Rejected row.
    let conflicting_melt_env = runtime_config
        .melt_operation(MeltRequest::new(
            melt_quote_id.clone(),
            vec![
                proof_for_runtime(&runtime_config, "p2-03-conflict-melt-in-1"),
                proof_for_runtime(&runtime_config, "p2-03-conflict-melt-in-2"),
            ],
            None,
        ))
        .expect("conflicting melt op");
    let conflicting_melt_entry = window_replay_entry_after(
        &melt_entry,
        &conflicting_melt_env,
        runtime_config.private_config(),
    );
    persist_journal_entry(&db_full, &conflicting_melt_entry).await;
    let conflict_outcomes = mint_full
        .apply_federation_journal_entries_batch(std::slice::from_ref(&conflicting_melt_entry), true)
        .await
        .expect("conflicting melt batch apply");
    assert_eq!(
        conflict_outcomes[0].2.status(),
        FederationOperationStatus::Rejected
    );

    let melt_key = cdk_common::federation::FederationOperationConflictKey::Melt {
        quote: melt_quote_id.to_string(),
    };
    assert_eq!(
        db_full
            .get_federation_applied_conflict_key_index(&melt_key, None)
            .await
            .expect("applied melt conflict key lookup"),
        Some(melt_entry.index)
    );
    assert_eq!(
        db_full
            .get_federation_applied_conflict_key_index(&melt_key, Some(melt_entry.index))
            .await
            .expect("applied melt conflict key before lookup"),
        None
    );
}

#[tokio::test]
async fn batch_apply_with_repeated_operation_id_across_window_applies_earlier_entry_and_advances_frontier(
) {
    let runtime_config = runtime_config();
    let (mint, localstore) = federated_test_mint(runtime_config.clone()).await;
    let mut journal = InMemoryFederationJournal::new();

    // Entry 0 (session 0, Accepted): creates MintQuote(Q).
    let quote_id = QuoteId::new();
    let quote_env = runtime_config.mint_quote_operation(
        quote_id.clone(),
        MintQuoteRequest::Bolt11(MintQuoteBolt11Request {
            amount: Amount::from(1),
            unit: CurrencyUnit::Sat,
            description: None,
            pubkey: None,
        }),
        MintQuoteResponse::Bolt11(MintQuoteBolt11Response {
            quote: quote_id.to_string(),
            request: format!("p2-08-invoice-{quote_id}"),
            amount: Some(Amount::from(1)),
            unit: Some(CurrencyUnit::Sat),
            method: PaymentMethod::Known(KnownMethod::Bolt11),
            amount_paid: Amount::ZERO,
            amount_issued: Amount::ZERO,
            updated_at: 0,
            state: MintQuoteState::Unpaid,
            expiry: Some(4_000_000_000),
            pubkey: None,
        }),
    );
    let entry_0 = appended_entry(&mut journal, quote_env.clone());
    assert_eq!(entry_0.index, 0);
    assert_eq!(entry_0.status(), FederationOperationStatus::Accepted);

    // Entry 1 (session 17, ConsensusRejected): same operation_id re-ordered after validity window
    // and consensus-rejected (e.g. colliding with a conflict key held by an intervening session).
    let mut entry_1 = window_replay_entry(&journal, &quote_env, runtime_config.private_config());
    entry_1.application = FederationApplicationState::ConsensusRejected {};
    assert_eq!(entry_1.index, 1);
    assert_eq!(entry_1.operation_id, entry_0.operation_id);

    // Lagging member persists both entries from one catch-up page before applying them.
    persist_journal_entry(&localstore, &entry_0).await;
    persist_journal_entry(&localstore, &entry_1).await;

    let outcomes = mint
        .apply_federation_journal_entries_batch(&[entry_0.clone(), entry_1.clone()], true)
        .await
        .expect("batch apply across repeated operation_id");
    assert_eq!(outcomes.len(), 2);
    assert_eq!(
        outcomes[0].2.status(),
        FederationOperationStatus::Applied,
        "earlier Accepted entry at index 0 must be applied, not skipped due to later index 1"
    );
    assert!(outcomes[0].1, "entry 0 must be newly applied");
    assert_eq!(
        outcomes[1].2,
        FederationApplicationState::ConsensusRejected {}
    );
    assert!(!outcomes[1].1);

    // Quote must be materialized and application_next_index MUST advance to 2!
    assert!(
        localstore
            .get_mint_quote(&quote_id)
            .await
            .expect("mint quote lookup")
            .is_some(),
        "entry 0 must have materialized the mint quote"
    );
    let frontier = localstore
        .get_federation_checkpoint_frontier()
        .await
        .expect("checkpoint frontier");
    assert_eq!(
        frontier.application_next_index, 2,
        "application_next_index must not stall at index 0"
    );
}

#[cfg(feature = "federation-bark")]
#[tokio::test]
async fn validate_bark_recovery_package_set_binds_parents_to_plan_artifacts() {
    use cdk_common::bitcoin::hashes::Hash;
    use cdk_common::bitcoin::{
        absolute, consensus, transaction, Amount as BtcAmount, BlockHash, OutPoint, ScriptBuf,
        Sequence, Transaction, TxIn, TxOut, Txid, Witness,
    };
    use cdk_common::federation::{
        FederationAddressAllocationScope, FederationAddressKeychain, FederationAllocatedAddressRef,
        FederationChainObservation, FederationChainSourceDescriptor, FederationChainSourceScope,
        FederationDepositConfirmation, FederationDepositObservation,
    };
    use cdk_federation_bark::{
        federation_bark_cpfp_allocation_quote, federation_bark_digest,
        federation_bark_recovery_application, FederationBarkActionId, FederationBarkActionKind,
        FederationBarkActionPlan, FederationBarkActionTransition, FederationBarkArtifact,
        FederationBarkArtifactKind, FederationBarkCpfpPackage, FederationBarkCpfpPackageSet,
        FederationBarkDigest, FederationBarkExternalId, FederationBarkRecoveryInput,
        FederationBarkSemanticPhase, FEDERATION_BARK_OPERATION_VERSION,
    };

    let runtimes = runtimes_with_bark_application();
    let runtime = runtimes[0].clone();
    let (mint, _localstore) = federated_test_mint(runtime.clone()).await;
    let mut journal = InMemoryFederationJournal::new();
    let public = runtime.public_config();
    let wallet = public.frost_wallet.as_ref().expect("frost wallet");
    let recovery = federation_bark_recovery_application(public)
        .expect("recovery lookup")
        .expect("recovery app");
    let scope = FederationAddressAllocationScope {
        application_id: recovery.application_id(),
        application_key_epoch: recovery.application_key_epoch(),
    };
    let action_id = FederationBarkActionId::from_bytes([41; 32]).expect("action id");
    let plan_op_id = FederationOperationId::from_bytes([42; 32]);
    let m1 = MemberId::new(1).expect("m1");
    let m2 = MemberId::new(2).expect("m2");

    let make_p2a_tx = |seed: u8| Transaction {
        version: transaction::Version(3),
        lock_time: absolute::LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::new(Txid::from_byte_array([seed; 32]), 0),
            script_sig: ScriptBuf::new(),
            sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: BtcAmount::from_sat(240),
            script_pubkey: ScriptBuf::new_p2a(),
        }],
    };
    let real_parent = make_p2a_tx(0x11);
    let fabricated_parent = make_p2a_tx(0x22);

    // 1. Allocate external recovery funding address and fund it with a spendable UTXO.
    let funding_quote = "bark-recovery-funding".to_string();
    let alloc_ext = runtime
        .address_allocation_operation(
            funding_quote.clone(),
            scope.application_id,
            scope.application_key_epoch,
            FederationAddressKeychain::External,
        )
        .expect("external allocation op");
    let entry_ext = appended_entry(&mut journal, alloc_ext);
    persist_and_apply_entry(&mint, &entry_ext).await;

    // 2. Allocate CPFP change addresses for both real_parent and fabricated_parent.
    for parent in [&real_parent, &fabricated_parent] {
        let change_quote = federation_bark_cpfp_allocation_quote(action_id, parent.compute_txid());
        let alloc_int = runtime
            .address_allocation_operation(
                change_quote,
                scope.application_id,
                scope.application_key_epoch,
                FederationAddressKeychain::Internal,
            )
            .expect("internal allocation op");
        let entry_int = appended_entry(&mut journal, alloc_int);
        persist_and_apply_entry(&mint, &entry_int).await;
    }

    let allocations = mint
        .federation_address_allocation_state()
        .await
        .expect("allocations");
    let ext_alloc = allocations
        .allocation(scope, &funding_quote)
        .expect("ext alloc")
        .clone();
    let recovery_script = recovery
        .derive_script(public, &wallet.root, false, ext_alloc.derivation_index)
        .expect("recovery script");
    let recovery_outpoint = OutPoint::new(Txid::from_byte_array([0x55; 32]), 0);
    let recovery_outpoint_2 = OutPoint::new(Txid::from_byte_array([0x56; 32]), 0);
    let recovery_txout = TxOut {
        value: BtcAmount::from_sat(20_000),
        script_pubkey: recovery_script,
    };
    let to_alloc_ref = |alloc: &FederationAddressAllocation| FederationAllocatedAddressRef {
        application_id: scope.application_id,
        application_key_epoch: scope.application_key_epoch,
        quote: alloc.quote.clone(),
        keychain: alloc.keychain,
        derivation_index: alloc.derivation_index,
    };
    let ext_alloc_ref = to_alloc_ref(&ext_alloc);
    for outpoint in [recovery_outpoint, recovery_outpoint_2] {
        for observer_runtime in [&runtimes[0], &runtimes[1]] {
            let deposit_obs = FederationChainObservation::Deposit(FederationDepositObservation {
                allocation: ext_alloc_ref.clone(),
                outpoint,
                txout: recovery_txout.clone(),
                confirmation: Some(FederationDepositConfirmation {
                    block_hash: BlockHash::from_byte_array([0x66; 32]),
                    block_height: 100,
                    confirmation_depth: 6,
                }),
                observation_epoch: 0,
                observer: observer_runtime.member_id(),
                source: FederationChainSourceDescriptor::new(
                    FederationChainSourceScope::Shared,
                    "shared-regtest-source",
                )
                .expect("source"),
            });
            let obs_env = observer_runtime
                .chain_observation_operation(deposit_obs)
                .expect("deposit obs op");
            let entry_obs = appended_entry(&mut journal, obs_env);
            persist_and_apply_entry(&mint, &entry_obs).await;
        }
    }

    let build_package = |parent: Transaction, outpoint: OutPoint| -> FederationBarkCpfpPackage {
        let change_quote = federation_bark_cpfp_allocation_quote(action_id, parent.compute_txid());
        let change_alloc = allocations
            .allocation(scope, &change_quote)
            .expect("change alloc");
        let change_script = recovery
            .derive_script(public, &wallet.root, true, change_alloc.derivation_index)
            .expect("change script");
        let unsigned_child = Transaction {
            version: transaction::Version(3),
            lock_time: absolute::LockTime::ZERO,
            input: vec![
                TxIn {
                    previous_output: OutPoint::new(parent.compute_txid(), 0),
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                    witness: Witness::new(),
                },
                TxIn {
                    previous_output: outpoint,
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                    witness: Witness::new(),
                },
            ],
            output: vec![TxOut {
                value: BtcAmount::from_sat(19_240),
                script_pubkey: change_script.clone(),
            }],
        };
        FederationBarkCpfpPackage::new(
            parent,
            vec![FederationBarkRecoveryInput {
                outpoint,
                previous_output: recovery_txout.clone(),
                allocation: ext_alloc_ref.clone(),
            }],
            to_alloc_ref(change_alloc),
            change_script.into_bytes(),
            unsigned_child,
            1_000,
            2_000,
        )
        .expect("cpfp package")
    };

    let real_parent_bytes = consensus::serialize(&real_parent);
    let real_parent_artifact = FederationBarkArtifact {
        kind: FederationBarkArtifactKind::Transaction,
        hash: federation_bark_digest(&real_parent_bytes).expect("digest"),
        bytes: real_parent_bytes,
    };
    let plan = FederationBarkActionPlan {
        version: FEDERATION_BARK_OPERATION_VERSION,
        action_id,
        quote: None,
        kind: FederationBarkActionKind::EmergencyExit,
        actor: m1,
        predecessor_operation_id: FederationOperationId::from_bytes([40; 32]),
        payment_hash: None,
        inputs: Vec::new(),
        outputs: Vec::new(),
        revocation_locator: None,
        external_amount: Amount::from(50_000),
        fee_amount: Amount::from(2_000),
        fee_bound: Amount::from(2_000),
        certified_receive_htlcs: None,
        artifacts: vec![real_parent_artifact],
        external_id: FederationBarkExternalId::from_bytes([43; 32]).expect("ext id"),
        signer_set: vec![m1, m2],
        attempt: 1,
        expires_at: 500,
    };

    let make_transition = |packages: Vec<FederationBarkCpfpPackage>| {
        let package_set =
            FederationBarkCpfpPackageSet::new(action_id, plan_op_id, m1, 1, vec![m1, m2], packages)
                .expect("package set");
        FederationBarkActionTransition {
            version: FEDERATION_BARK_OPERATION_VERSION,
            action_id,
            quote: None,
            phase: FederationBarkSemanticPhase::ExitRegistered,
            actor: m1,
            plan_operation_id: plan_op_id,
            predecessor_operation_id: plan_op_id,
            payment_hash: None,
            attempt: 1,
            signer_set: vec![m1, m2],
            request_hash: FederationBarkDigest::from_bytes([44; 32]).expect("req"),
            result_hash: FederationBarkDigest::from_bytes([45; 32]).expect("res"),
            evidence_certificate: None,
            resumed_round_attempt: None,
            external_id: plan.external_id,
            artifacts: vec![package_set.artifact().expect("package artifact")],
            vtxo_transitions: Vec::new(),
        }
    };

    // Legitimate package matching plan.artifacts succeeds.
    let valid_transition =
        make_transition(vec![build_package(real_parent.clone(), recovery_outpoint)]);
    super::super::projection::validate_bark_recovery_package_set(
        &mint,
        &runtime,
        plan_op_id,
        &plan,
        &valid_transition,
    )
    .await
    .expect("package bound to plan.artifacts must succeed");

    // Fabricated P2A parent not present in plan.artifacts MUST be rejected.
    let fabricated_transition = make_transition(vec![build_package(
        fabricated_parent.clone(),
        recovery_outpoint,
    )]);
    assert!(
        super::super::projection::validate_bark_recovery_package_set(
            &mint,
            &runtime,
            plan_op_id,
            &plan,
            &fabricated_transition,
        )
        .await
        .is_err(),
        "package with fabricated P2A parent outside plan.artifacts must be rejected"
    );

    // Extra fabricated P2A parent alongside the real parent MUST also be rejected.
    let mut extra_packages = vec![
        build_package(real_parent.clone(), recovery_outpoint),
        build_package(fabricated_parent.clone(), recovery_outpoint_2),
    ];
    extra_packages.sort_by_key(|package| package.parent.compute_txid());
    let extra_transition = make_transition(extra_packages);
    assert!(
        super::super::projection::validate_bark_recovery_package_set(
            &mint,
            &runtime,
            plan_op_id,
            &plan,
            &extra_transition,
        )
        .await
        .is_err(),
        "package set with extra fabricated parent must be rejected"
    );

    // Missing a planned P2A parent when plan.artifacts contains two P2A exits MUST be rejected.
    let second_parent_bytes = consensus::serialize(&fabricated_parent);
    let mut two_parent_plan = plan;
    two_parent_plan.artifacts.push(FederationBarkArtifact {
        kind: FederationBarkArtifactKind::Transaction,
        hash: federation_bark_digest(&second_parent_bytes).expect("digest"),
        bytes: second_parent_bytes,
    });
    assert!(
        super::super::projection::validate_bark_recovery_package_set(
            &mint,
            &runtime,
            plan_op_id,
            &two_parent_plan,
            &valid_transition,
        )
        .await
        .is_err(),
        "package set omitting a planned P2A parent must be rejected"
    );
}
