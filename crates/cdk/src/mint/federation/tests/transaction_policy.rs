use std::collections::BTreeMap;

use bitcoin::absolute::LockTime;
use bitcoin::hashes::Hash;
use bitcoin::transaction::Version;
use bitcoin::{
    Amount as BitcoinAmount, BlockHash, Network, OutPoint, ScriptBuf, Sequence, Transaction, TxIn,
    TxOut, Txid, Witness,
};
use cdk_common::federation::{
    FederationAcceptedTransaction, FederationAcceptedTransactionState, FederationAddressAllocation,
    FederationAddressKeychain, FederationAllocatedAddressRef, FederationChainObservationState,
    FederationChainSourceDescriptor, FederationChainSourceScope, FederationDepositConfirmation,
    FederationDepositObservation, FederationFrostInputSignatureAudit,
    FederationOnchainPaymentBatch, FederationOnchainPaymentIntent,
    FederationOnchainPaymentIntentId, FederationOnchainPaymentIntentRecord,
    FederationOnchainPaymentIntentState, FederationOperationId, FederationSignedTransaction,
    FederationTaprootSighashType, FederationTransactionBroadcastIntent,
    FederationTransactionChangeOutput, FederationTransactionInput,
    FederationTransactionPolicyAudit, FederationTransactionProposal,
    FederationTransactionRecipientOutput, FederationTransactionScope,
    FederationTransactionSettlementPolicy, FederationTransactionState, FederationWalletUtxoState,
};

use super::address_allocation::runtime_with_address_application;
use super::*;
use crate::mint::FederationOnchainTransactionPolicy;

#[derive(Debug, Clone, Copy)]
pub(super) struct ProposalOptions {
    fee_sat: u64,
    version: Version,
    lock_time: LockTime,
    sequence: Sequence,
    change_script_index: u32,
    declared_change_index: u32,
}

impl Default for ProposalOptions {
    fn default() -> Self {
        Self {
            fee_sat: 500,
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
            change_script_index: 8,
            declared_change_index: 8,
        }
    }
}

fn transaction_scope(runtime: &FederationRuntimeConfig) -> FederationTransactionScope {
    let application = runtime
        .cdk_onchain_application()
        .expect("active application");
    FederationTransactionScope {
        root_key_epoch: application.root_key_epoch,
        application_id: application.application_id,
        application_key_epoch: application.application_key_epoch,
        network: application.network,
        policy_version: application.fee_policy_version,
    }
}

fn wallet_script(
    runtime: &FederationRuntimeConfig,
    keychain: FederationAddressKeychain,
    index: u32,
) -> ScriptBuf {
    let scope = transaction_scope(runtime);
    runtime
        .public_config()
        .frost_wallet
        .as_ref()
        .expect("wallet config")
        .derive_cdk_onchain_script(
            runtime.public_config(),
            scope.application_id,
            scope.application_key_epoch,
            keychain,
            index,
        )
        .expect("wallet script")
}

pub(super) fn spendable_input(
    runtime: &FederationRuntimeConfig,
    state: &mut FederationChainObservationState,
    marker: u8,
    value_sat: u64,
) -> FederationTransactionInput {
    let scope = transaction_scope(runtime);
    let outpoint = OutPoint::new(Txid::from_byte_array([marker; 32]), u32::from(marker));
    let script = wallet_script(
        runtime,
        FederationAddressKeychain::External,
        u32::from(marker),
    );
    let allocation = FederationAddressAllocation {
        quote: format!("deposit-{marker}"),
        keychain: FederationAddressKeychain::External,
        derivation_index: u32::from(marker),
        operation_id: FederationOperationId::from_bytes([marker; 32]),
        operation_index: u64::from(marker),
    };
    let allocation_ref = FederationAllocatedAddressRef {
        application_id: scope.application_id,
        application_key_epoch: scope.application_key_epoch,
        quote: allocation.quote.clone(),
        keychain: allocation.keychain,
        derivation_index: allocation.derivation_index,
    };
    let txout = TxOut {
        value: BitcoinAmount::from_sat(value_sat),
        script_pubkey: script.clone(),
    };
    let observation = FederationDepositObservation {
        allocation: allocation_ref.clone(),
        outpoint,
        txout: txout.clone(),
        confirmation: Some(FederationDepositConfirmation {
            block_hash: BlockHash::from_byte_array([marker.saturating_add(40); 32]),
            block_height: 100 + u32::from(marker),
            confirmation_depth: 2,
        }),
        observation_epoch: 0,
        observer: runtime.member_id(),
        source: FederationChainSourceDescriptor::new(
            FederationChainSourceScope::Independent,
            format!("policy-source-{marker}"),
        )
        .expect("source"),
    };
    state
        .apply_deposit(
            &observation,
            &allocation,
            script.as_script(),
            1,
            1,
            FederationOperationId::from_bytes([marker.saturating_add(80); 32]),
            100 + u64::from(marker),
        )
        .expect("spendable deposit");
    assert_eq!(
        state.utxo(outpoint).expect("accepted UTXO").state,
        FederationWalletUtxoState::Spendable
    );
    FederationTransactionInput {
        outpoint,
        previous_output: txout,
        allocation: allocation_ref,
    }
}

fn unaccepted_input(
    runtime: &FederationRuntimeConfig,
    marker: u8,
    value_sat: u64,
) -> FederationTransactionInput {
    let scope = transaction_scope(runtime);
    let outpoint = OutPoint::new(Txid::from_byte_array([marker; 32]), u32::from(marker));
    FederationTransactionInput {
        outpoint,
        previous_output: TxOut {
            value: BitcoinAmount::from_sat(value_sat),
            script_pubkey: wallet_script(
                runtime,
                FederationAddressKeychain::External,
                u32::from(marker),
            ),
        },
        allocation: FederationAllocatedAddressRef {
            application_id: scope.application_id,
            application_key_epoch: scope.application_key_epoch,
            quote: format!("unaccepted-{marker}"),
            keychain: FederationAddressKeychain::External,
            derivation_index: u32::from(marker),
        },
    }
}

pub(super) fn intents(
    runtime: &FederationRuntimeConfig,
) -> (
    FederationOnchainPaymentBatch,
    BTreeMap<FederationOnchainPaymentIntentId, FederationOnchainPaymentIntentRecord>,
) {
    let scope = transaction_scope(runtime);
    let batch = FederationOnchainPaymentBatch::new(
        vec![
            FederationOnchainPaymentIntent::new(
                "melt-quote-b".to_string(),
                FederationOperationId::from_bytes([21; 32]),
                wallet_script(runtime, FederationAddressKeychain::External, 50),
                15_000,
                1_000,
                1,
                6,
                20,
                scope,
            )
            .expect("intent b"),
            FederationOnchainPaymentIntent::new(
                "melt-quote-a".to_string(),
                FederationOperationId::from_bytes([22; 32]),
                wallet_script(runtime, FederationAddressKeychain::External, 51),
                10_000,
                1_000,
                0,
                1,
                10,
                scope,
            )
            .expect("intent a"),
        ],
        20,
    )
    .expect("batch");
    let records = batch
        .intents
        .iter()
        .cloned()
        .map(|intent| {
            let record =
                FederationOnchainPaymentIntentRecord::pending(intent).expect("pending intent");
            (record.intent_id, record)
        })
        .collect();
    (batch, records)
}

pub(super) fn build_proposal(
    runtime: &FederationRuntimeConfig,
    batch: &FederationOnchainPaymentBatch,
    selected_inputs: Vec<FederationTransactionInput>,
    options: ProposalOptions,
) -> FederationTransactionProposal {
    build_proposal_with_recipient_override(runtime, batch, selected_inputs, options, None)
}

fn build_proposal_with_recipient_override(
    runtime: &FederationRuntimeConfig,
    batch: &FederationOnchainPaymentBatch,
    selected_inputs: Vec<FederationTransactionInput>,
    options: ProposalOptions,
    first_recipient_override: Option<(ScriptBuf, u64)>,
) -> FederationTransactionProposal {
    let input_sum = selected_inputs
        .iter()
        .map(|input| input.previous_output.value.to_sat())
        .sum::<u64>();
    let mut outputs = batch
        .intents
        .iter()
        .enumerate()
        .map(|(index, intent)| TxOut {
            value: BitcoinAmount::from_sat(
                first_recipient_override
                    .as_ref()
                    .filter(|_| index == 0)
                    .map_or(intent.amount_sat, |(_, amount_sat)| *amount_sat),
            ),
            script_pubkey: first_recipient_override
                .as_ref()
                .filter(|_| index == 0)
                .map_or_else(
                    || intent.destination_script.clone(),
                    |(script, _)| script.clone(),
                ),
        })
        .collect::<Vec<_>>();
    let recipient_sum = outputs
        .iter()
        .map(|output| output.value.to_sat())
        .sum::<u64>();
    let change = TxOut {
        value: BitcoinAmount::from_sat(input_sum - recipient_sum - options.fee_sat),
        script_pubkey: wallet_script(
            runtime,
            FederationAddressKeychain::Internal,
            options.change_script_index,
        ),
    };
    outputs.push(change.clone());
    let transaction = Transaction {
        version: options.version,
        lock_time: options.lock_time,
        input: selected_inputs
            .iter()
            .map(|input| TxIn {
                previous_output: input.outpoint,
                script_sig: ScriptBuf::new(),
                sequence: options.sequence,
                witness: Witness::new(),
            })
            .collect(),
        output: outputs.clone(),
    };
    let intent_count = batch.intent_ids.len() as u64;
    let base_fee = options.fee_sat / intent_count;
    let remainder = options.fee_sat % intent_count;
    let recipients = batch
        .intent_ids
        .iter()
        .copied()
        .enumerate()
        .map(|(index, intent_id)| FederationTransactionRecipientOutput {
            intent_id,
            output_index: index as u32,
            output: outputs[index].clone(),
            fee_contribution_sat: base_fee + u64::from(index == 0) * remainder,
        })
        .collect();
    FederationTransactionProposal::new(
        batch,
        runtime.member_id(),
        transaction,
        selected_inputs,
        recipients,
        Some(FederationTransactionChangeOutput {
            derivation_index: options.declared_change_index,
            output_index: batch.intent_ids.len() as u32,
            output: change,
        }),
        options.fee_sat,
        None,
    )
    .expect("structurally valid proposal")
}

fn state_with_lifecycle(
    state: &FederationChainObservationState,
    outpoint: OutPoint,
    lifecycle: &str,
) -> Result<FederationChainObservationState, cdk_common::federation::FederationError> {
    use cdk_common::federation::{outpoint_row_key, FederationStateTable};

    let mut rows = state.to_rows().expect("state rows");
    let row = rows
        .get_mut(&outpoint_row_key("utxo", &outpoint))
        .expect("UTXO row");
    let mut utxo: serde_json::Value = serde_json::from_slice(row).expect("UTXO JSON");
    utxo["state"] = serde_json::json!(lifecycle);
    if lifecycle == "spent" {
        utxo["spent_operation_index"] = serde_json::json!(1);
    }
    *row = serde_json::to_vec(&utxo).expect("mutated UTXO");
    FederationChainObservationState::from_rows(&rows)
}

pub(super) fn replacement_proposal(
    runtime: &FederationRuntimeConfig,
    batch: &FederationOnchainPaymentBatch,
    original: &FederationTransactionProposal,
    additional_fee_sat: u64,
) -> FederationTransactionProposal {
    let mut transaction = original.unsigned_transaction.clone();
    let original_change = original.change_output.as_ref().expect("original change");
    let change_index = original_change.output_index as usize;
    transaction.output[change_index].value = transaction.output[change_index]
        .value
        .checked_sub(BitcoinAmount::from_sat(additional_fee_sat))
        .expect("replacement change");
    let fee_sat = original.fee_sat + additional_fee_sat;
    let mut recipients = original.recipient_outputs.clone();
    let base_fee = fee_sat / recipients.len() as u64;
    let remainder = fee_sat % recipients.len() as u64;
    for (index, recipient) in recipients.iter_mut().enumerate() {
        recipient.fee_contribution_sat = base_fee + u64::from(index == 0) * remainder;
    }
    let mut change = original_change.clone();
    change.output = transaction.output[change_index].clone();
    FederationTransactionProposal::new(
        batch,
        runtime.member_id(),
        transaction,
        original.selected_inputs.clone(),
        recipients,
        Some(change),
        fee_sat,
        Some(original.proposal_id().expect("original id")),
    )
    .expect("replacement proposal")
}

pub(super) fn structurally_signed(
    proposal: FederationTransactionProposal,
    policy_audit: FederationTransactionPolicyAudit,
) -> FederationAcceptedTransaction {
    let mut accepted = FederationAcceptedTransaction {
        proposal,
        policy_audit,
        accepted_operation_id: FederationOperationId::from_bytes([70; 32]),
        accepted_operation_index: 70,
        state: FederationAcceptedTransactionState::Accepted,
        signed: None,
        broadcast: None,
        terminal_operation_index: None,
    };
    let mut transaction = accepted.proposal.unsigned_transaction.clone();
    let input_signatures = transaction
        .input
        .iter_mut()
        .enumerate()
        .map(|(input_index, input)| {
            let signature = vec![u8::try_from(input_index + 31).expect("signature byte"); 64];
            input.witness.push(&signature);
            FederationFrostInputSignatureAudit {
                input_index: input_index as u32,
                session_id: [u8::try_from(input_index + 41).expect("session byte"); 32],
                attempt: 1,
                signer_set: vec![1, 2],
                package_hash: [u8::try_from(input_index + 51).expect("package byte"); 32],
                signature,
            }
        })
        .collect();
    accepted.signed = Some(
        FederationSignedTransaction::new(&accepted, &transaction, input_signatures)
            .expect("structurally signed original"),
    );
    accepted.state = FederationAcceptedTransactionState::Broadcast;
    accepted
}

#[test]
fn accepted_consensus_state_validates_without_a_local_bdk_cache_and_allows_coin_selection() {
    let (runtime, _) = runtime_with_address_application();
    let mut state = FederationChainObservationState::new();
    let first = spendable_input(&runtime, &mut state, 1, 35_000);
    let second = spendable_input(&runtime, &mut state, 2, 20_000);
    let third = spendable_input(&runtime, &mut state, 3, 40_000);
    let (batch, records) = intents(&runtime);

    let compact = build_proposal(
        &runtime,
        &batch,
        vec![first.clone()],
        ProposalOptions::default(),
    );
    let alternate = build_proposal(
        &runtime,
        &batch,
        vec![second, third],
        ProposalOptions::default(),
    );
    let compact_audit = runtime
        .validate_onchain_transaction_proposal(&state, &records, &compact)
        .expect("consensus state is sufficient without local BDK data");
    let alternate_audit = runtime
        .validate_onchain_transaction_proposal(&state, &records, &alternate)
        .expect("different BDK coin selection is independently valid");
    assert_ne!(compact_audit.txid, alternate_audit.txid);
    assert_eq!(compact_audit.taproot_sighashes.len(), 1);
    assert_eq!(alternate_audit.taproot_sighashes.len(), 2);
    assert_eq!(compact_audit.fee_sat, 500);
    assert_eq!(compact_audit.fee_contributions.values().sum::<u64>(), 500);

    let single_batch = FederationOnchainPaymentBatch::new(
        vec![batch.intents[0].clone()],
        batch.eligibility_cutoff,
    )
    .expect("single-intent batch");
    let single_records = single_batch
        .intents
        .iter()
        .cloned()
        .map(|intent| {
            let record = FederationOnchainPaymentIntentRecord::pending(intent)
                .expect("single pending intent");
            (record.intent_id, record)
        })
        .collect();
    let single = build_proposal(
        &runtime,
        &single_batch,
        vec![first],
        ProposalOptions::default(),
    );
    assert!(runtime
        .validate_onchain_transaction_proposal(&state, &single_records, &single)
        .is_ok());
}

#[test]
fn unavailable_or_non_spendable_utxos_and_non_pending_intents_fail_closed() {
    let (runtime, _) = runtime_with_address_application();
    let mut state = FederationChainObservationState::new();
    let accepted = spendable_input(&runtime, &mut state, 4, 35_000);
    let (batch, records) = intents(&runtime);
    let proposal = build_proposal(
        &runtime,
        &batch,
        vec![accepted.clone()],
        ProposalOptions::default(),
    );

    let unknown = build_proposal(
        &runtime,
        &batch,
        vec![unaccepted_input(&runtime, 9, 35_000)],
        ProposalOptions::default(),
    );
    assert!(runtime
        .validate_onchain_transaction_proposal(&state, &records, &unknown)
        .is_err());
    for lifecycle in ["reserved", "spent"] {
        let unavailable = state_with_lifecycle(&state, accepted.outpoint, lifecycle)
            .expect("unavailable UTXO state");
        assert!(runtime
            .validate_onchain_transaction_proposal(&unavailable, &records, &proposal)
            .is_err());
    }
    // Reorged and quarantined UTXOs require evidence, so a stored state that
    // only flips the lifecycle cannot be loaded and never reaches the policy.
    for lifecycle in ["reorged", "quarantined"] {
        assert!(state_with_lifecycle(&state, accepted.outpoint, lifecycle).is_err());
    }
    assert!(runtime
        .validate_onchain_transaction_proposal(&state, &BTreeMap::new(), &proposal)
        .is_err());
    for lifecycle in [
        FederationOnchainPaymentIntentState::Accepted {
            proposal_id: proposal.proposal_id().expect("proposal id"),
        },
        FederationOnchainPaymentIntentState::Completed {
            txid: proposal.unsigned_transaction.compute_txid(),
        },
        FederationOnchainPaymentIntentState::Failed,
    ] {
        let mut unavailable = records.clone();
        unavailable
            .get_mut(&proposal.intent_ids[0])
            .expect("intent")
            .state = lifecycle;
        assert!(runtime
            .validate_onchain_transaction_proposal(&state, &unavailable, &proposal)
            .is_err());
    }
}

#[test]
fn destination_change_fee_and_transaction_policy_are_independently_enforced() {
    let (runtime, _) = runtime_with_address_application();
    let mut state = FederationChainObservationState::new();
    let input = spendable_input(&runtime, &mut state, 5, 40_000);
    let (batch, records) = intents(&runtime);

    let wrong_change = build_proposal(
        &runtime,
        &batch,
        vec![input.clone()],
        ProposalOptions {
            declared_change_index: 9,
            ..ProposalOptions::default()
        },
    );
    assert!(runtime
        .validate_onchain_transaction_proposal(&state, &records, &wrong_change)
        .is_err());

    let excessive_fee = build_proposal(
        &runtime,
        &batch,
        vec![input.clone()],
        ProposalOptions {
            fee_sat: 2_500,
            ..ProposalOptions::default()
        },
    );
    assert!(runtime
        .validate_onchain_transaction_proposal(&state, &records, &excessive_fee)
        .is_err());

    let below_minimum_fee_rate = build_proposal(
        &runtime,
        &batch,
        vec![input.clone()],
        ProposalOptions {
            fee_sat: 1,
            ..ProposalOptions::default()
        },
    );
    assert!(runtime
        .validate_onchain_transaction_proposal(&state, &records, &below_minimum_fee_rate)
        .is_err());

    for options in [
        ProposalOptions {
            version: Version::ONE,
            ..ProposalOptions::default()
        },
        ProposalOptions {
            lock_time: LockTime::from_height(1).expect("height"),
            ..ProposalOptions::default()
        },
        ProposalOptions {
            sequence: Sequence::MAX,
            ..ProposalOptions::default()
        },
    ] {
        let invalid = build_proposal(&runtime, &batch, vec![input.clone()], options);
        assert!(runtime
            .validate_onchain_transaction_proposal(&state, &records, &invalid)
            .is_err());
    }

    let mut wrong_sighash = build_proposal(
        &runtime,
        &batch,
        vec![input.clone()],
        ProposalOptions::default(),
    );
    wrong_sighash.sighash_type = FederationTaprootSighashType::AllAnyoneCanPay;
    assert!(runtime
        .validate_onchain_transaction_proposal(&state, &records, &wrong_sighash)
        .is_err());

    let mut wrong_network = build_proposal(
        &runtime,
        &batch,
        vec![input.clone()],
        ProposalOptions::default(),
    );
    wrong_network.scope.network = Network::Bitcoin;
    for selected in &mut wrong_network.selected_inputs {
        selected.allocation.application_key_epoch = wrong_network.scope.application_key_epoch;
    }
    assert!(runtime
        .validate_onchain_transaction_proposal(&state, &records, &wrong_network)
        .is_err());

    let mut wrong_epoch = build_proposal(
        &runtime,
        &batch,
        vec![input.clone()],
        ProposalOptions::default(),
    );
    wrong_epoch.scope.root_key_epoch += 1;
    assert!(runtime
        .validate_onchain_transaction_proposal(&state, &records, &wrong_epoch)
        .is_err());

    let wrong_destination = build_proposal_with_recipient_override(
        &runtime,
        &batch,
        vec![input.clone()],
        ProposalOptions::default(),
        Some((
            wallet_script(&runtime, FederationAddressKeychain::External, 99),
            batch.intents[0].amount_sat,
        )),
    );
    assert!(runtime
        .validate_onchain_transaction_proposal(&state, &records, &wrong_destination)
        .is_err());

    let wrong_amount = build_proposal_with_recipient_override(
        &runtime,
        &batch,
        vec![input.clone()],
        ProposalOptions::default(),
        Some((
            batch.intents[0].destination_script.clone(),
            batch.intents[0].amount_sat + 1,
        )),
    );
    assert!(runtime
        .validate_onchain_transaction_proposal(&state, &records, &wrong_amount)
        .is_err());

    let scope = transaction_scope(&runtime);
    let dust_batch = FederationOnchainPaymentBatch::new(
        vec![FederationOnchainPaymentIntent::new(
            "dust-intent".to_string(),
            FederationOperationId::from_bytes([23; 32]),
            wallet_script(&runtime, FederationAddressKeychain::External, 100),
            1,
            1_000,
            0,
            1,
            1,
            scope,
        )
        .expect("dust intent")],
        1,
    )
    .expect("dust batch");
    let dust_records = dust_batch
        .intents
        .iter()
        .cloned()
        .map(|intent| {
            let record =
                FederationOnchainPaymentIntentRecord::pending(intent).expect("dust record");
            (record.intent_id, record)
        })
        .collect();
    let dust = build_proposal(
        &runtime,
        &dust_batch,
        vec![input],
        ProposalOptions::default(),
    );
    assert!(runtime
        .validate_onchain_transaction_proposal(&state, &dust_records, &dust)
        .is_err());
}

#[test]
fn rbf_replacements_preserve_recipients_inputs_lineage_and_fee_caps() {
    let (runtime, _) = runtime_with_address_application();
    let mut chain_state = FederationChainObservationState::new();
    let input = spendable_input(&runtime, &mut chain_state, 17, 40_000);
    let (batch, pending_records) = intents(&runtime);
    let original = build_proposal(
        &runtime,
        &batch,
        vec![input.clone()],
        ProposalOptions::default(),
    );
    let original_audit = runtime
        .validate_onchain_transaction_proposal(&chain_state, &pending_records, &original)
        .expect("initial transaction policy");
    let accepted = structurally_signed(original.clone(), original_audit);
    let original_id = original.proposal_id().expect("original id");
    let mut accepted_records = pending_records;
    for record in accepted_records.values_mut() {
        record.state = FederationOnchainPaymentIntentState::Accepted {
            proposal_id: original_id,
        };
    }
    let reserved_chain = state_with_lifecycle(&chain_state, input.outpoint, "reserved")
        .expect("reserved chain state");

    let valid = replacement_proposal(&runtime, &batch, &original, 500);
    let valid_audit = runtime
        .validate_onchain_transaction_replacement(
            &reserved_chain,
            &accepted_records,
            &accepted,
            &valid,
        )
        .expect("valid bounded RBF replacement");
    assert_eq!(valid_audit.fee_sat, 1_000);
    assert_eq!(valid_audit.fee_contributions.values().sum::<u64>(), 1_000);
    assert!(valid
        .recipient_outputs
        .iter()
        .zip(&original.recipient_outputs)
        .all(|(replacement, original)| replacement.output == original.output));

    let insufficient_delta = replacement_proposal(&runtime, &batch, &original, 1);
    assert!(runtime
        .validate_onchain_transaction_replacement(
            &reserved_chain,
            &accepted_records,
            &accepted,
            &insufficient_delta,
        )
        .is_err());

    let mut recipient_transaction = valid.unsigned_transaction.clone();
    recipient_transaction.output[0].value = recipient_transaction.output[0]
        .value
        .checked_sub(BitcoinAmount::from_sat(1))
        .expect("mutated recipient");
    let mut recipient_outputs = valid.recipient_outputs.clone();
    recipient_outputs[0].output = recipient_transaction.output[0].clone();
    recipient_outputs[0].fee_contribution_sat += 1;
    let recipient_mutation = FederationTransactionProposal::new(
        &batch,
        runtime.member_id(),
        recipient_transaction,
        valid.selected_inputs.clone(),
        recipient_outputs,
        valid.change_output.clone(),
        valid.fee_sat + 1,
        Some(original_id),
    )
    .expect("structural recipient mutation");
    assert!(runtime
        .validate_onchain_transaction_replacement(
            &reserved_chain,
            &accepted_records,
            &accepted,
            &recipient_mutation,
        )
        .is_err());

    let mut changed_input = valid.selected_inputs[0].clone();
    changed_input.outpoint = OutPoint::new(Txid::from_byte_array([99; 32]), 0);
    let mut input_transaction = valid.unsigned_transaction.clone();
    input_transaction.input[0].previous_output = changed_input.outpoint;
    let input_mutation = FederationTransactionProposal::new(
        &batch,
        runtime.member_id(),
        input_transaction,
        vec![changed_input],
        valid.recipient_outputs.clone(),
        valid.change_output.clone(),
        valid.fee_sat,
        Some(original_id),
    )
    .expect("structural input mutation");
    assert!(runtime
        .validate_onchain_transaction_replacement(
            &reserved_chain,
            &accepted_records,
            &accepted,
            &input_mutation,
        )
        .is_err());

    let changed_change = build_proposal(
        &runtime,
        &batch,
        vec![input],
        ProposalOptions {
            fee_sat: 1_000,
            change_script_index: 9,
            declared_change_index: 9,
            ..ProposalOptions::default()
        },
    );
    let change_mutation = FederationTransactionProposal::new(
        &batch,
        runtime.member_id(),
        changed_change.unsigned_transaction,
        changed_change.selected_inputs,
        changed_change.recipient_outputs,
        changed_change.change_output,
        changed_change.fee_sat,
        Some(original_id),
    )
    .expect("structural change mutation");
    assert!(runtime
        .validate_onchain_transaction_replacement(
            &reserved_chain,
            &accepted_records,
            &accepted,
            &change_mutation,
        )
        .is_err());
}

#[tokio::test]
async fn accepted_proposal_atomically_reserves_replays_restarts_and_gates_signing() {
    use cdk_common::federation::{FederationStateTable, FEDERATION_STATE_PRIMARY_NAMESPACE};

    let (runtime, _) = runtime_with_address_application();
    let (mint, localstore) = federated_test_mint(runtime.clone()).await;
    let mut chain_state = FederationChainObservationState::new();
    let input = spendable_input(&runtime, &mut chain_state, 21, 40_000);
    let (batch, records) = intents(&runtime);
    let proposal = build_proposal(
        &runtime,
        &batch,
        vec![input.clone()],
        ProposalOptions::default(),
    );
    let proposal_id = proposal.proposal_id().expect("proposal id");
    let mut transaction_state = FederationTransactionState::new();
    for record in records.values().cloned() {
        transaction_state
            .add_pending_intent(record)
            .expect("persist pending intent");
    }
    let mut setup = localstore.begin_transaction().await.expect("begin setup");
    cdk_common::federation::write_federation_state(&mut setup, chain_state.clone())
        .await
        .expect("write chain state");
    cdk_common::federation::write_federation_state(&mut setup, transaction_state.clone())
        .await
        .expect("write transaction state");
    setup.commit().await.expect("commit setup state");
    seed_change_allocation_for_proposal(&localstore, &proposal).await;

    let invalid = build_proposal(
        &runtime,
        &batch,
        vec![input.clone()],
        ProposalOptions {
            declared_change_index: 9,
            ..ProposalOptions::default()
        },
    );
    let invalid_id = invalid.proposal_id().expect("invalid policy proposal id");
    let invalid_entry = accepted_entry_without_journal(
        200,
        runtime
            .transaction_proposal_operation(invalid)
            .expect("invalid policy envelope"),
    );
    persist_journal_entry(&localstore, &invalid_entry).await;
    assert!(mint
        .apply_accepted_federation_operation(&invalid_entry)
        .await
        .is_err());
    assert!(mint
        .federation_transaction_signing_authorization(invalid_id)
        .await
        .is_err());
    assert_eq!(
        mint.federation_transaction_state().await.expect("state"),
        transaction_state
    );
    assert_eq!(
        mint.federation_chain_observation_state()
            .await
            .expect("chain state"),
        chain_state
    );

    let entry = accepted_entry_without_journal(
        201,
        runtime
            .transaction_proposal_operation(proposal.clone())
            .expect("proposal envelope"),
    );
    persist_journal_entry(&localstore, &entry).await;
    assert!(mint
        .federation_transaction_signing_authorization(proposal_id)
        .await
        .is_err());
    let (first_apply, second_apply) = tokio::join!(
        mint.apply_accepted_federation_operation(&entry),
        mint.apply_accepted_federation_operation(&entry),
    );
    let first_apply = first_apply.expect("first concurrent proposal apply");
    let second_apply = second_apply.expect("second concurrent proposal apply");
    assert!(first_apply || second_apply);
    assert!(!mint
        .apply_accepted_federation_operation(&entry)
        .await
        .expect("replay proposal"));

    let accepted = mint
        .federation_transaction_signing_authorization(proposal_id)
        .await
        .expect("signing authorization after apply");
    assert_eq!(accepted.proposal, proposal);
    let reserved_chain = mint
        .federation_chain_observation_state()
        .await
        .expect("reserved chain state");
    assert_eq!(
        reserved_chain
            .utxo(input.outpoint)
            .expect("reserved UTXO")
            .state,
        FederationWalletUtxoState::Reserved
    );

    let (catch_up, catch_up_store) = federated_test_mint(runtime.clone()).await;
    let mut catch_up_setup = catch_up_store
        .begin_transaction()
        .await
        .expect("begin catch-up setup");
    cdk_common::federation::write_federation_state(&mut catch_up_setup, chain_state.clone())
        .await
        .expect("write catch-up chain state");
    cdk_common::federation::write_federation_state(&mut catch_up_setup, transaction_state.clone())
        .await
        .expect("write catch-up transaction state");
    catch_up_setup
        .commit()
        .await
        .expect("commit catch-up setup");
    seed_change_allocation_for_proposal(&catch_up_store, &proposal).await;
    persist_journal_entry(&catch_up_store, &entry).await;
    assert_eq!(
        catch_up
            .apply_federation_journal_entries(std::slice::from_ref(&entry))
            .await
            .expect("catch-up apply"),
        vec![entry.operation_id]
    );
    assert_eq!(
        catch_up
            .federation_transaction_state()
            .await
            .expect("catch-up transaction state"),
        mint.federation_transaction_state()
            .await
            .expect("source transaction state")
    );
    assert_eq!(
        catch_up
            .federation_chain_observation_state()
            .await
            .expect("catch-up chain state"),
        reserved_chain
    );

    let readiness_gated =
        restart_federated_test_mint(runtime_config(), Arc::clone(&localstore)).await;
    assert!(readiness_gated
        .federation_transaction_signing_authorization(proposal_id)
        .await
        .is_err());

    let restarted = restart_federated_test_mint(runtime, Arc::clone(&localstore)).await;
    assert_eq!(
        restarted
            .federation_transaction_signing_authorization(proposal_id)
            .await
            .expect("restart signing authorization"),
        accepted
    );

    let durable = restarted
        .federation_transaction_state()
        .await
        .expect("durable transaction state");
    let mut audit_tamper_transaction = localstore
        .begin_transaction()
        .await
        .expect("begin audit tamper");
    let (accepted_key, accepted_row) = audit_tamper_transaction
        .kv_entries(
            FEDERATION_STATE_PRIMARY_NAMESPACE,
            FederationTransactionState::SECONDARY_NAMESPACE,
        )
        .await
        .expect("transaction rows")
        .into_iter()
        .find(|(key, _)| key.starts_with("transaction_"))
        .expect("accepted transaction row");
    let mut accepted_value: serde_json::Value =
        serde_json::from_slice(&accepted_row).expect("accepted transaction JSON");
    let sighash_byte = accepted_value["policy_audit"]["taproot_sighashes"][0][0]
        .as_u64()
        .expect("sighash byte");
    accepted_value["policy_audit"]["taproot_sighashes"][0][0] = serde_json::json!(sighash_byte ^ 1);
    audit_tamper_transaction
        .kv_write(
            FEDERATION_STATE_PRIMARY_NAMESPACE,
            FederationTransactionState::SECONDARY_NAMESPACE,
            &accepted_key,
            &serde_json::to_vec(&accepted_value).expect("tampered audit bytes"),
        )
        .await
        .expect("write tampered audit row");
    audit_tamper_transaction
        .commit()
        .await
        .expect("commit tampered audit state");
    assert!(restarted.federation_transaction_state().await.is_ok());
    assert!(restarted
        .federation_transaction_signing_authorization(proposal_id)
        .await
        .is_err());

    let mut restore_transaction = localstore.begin_transaction().await.expect("begin restore");
    cdk_common::federation::write_federation_state(&mut restore_transaction, durable.clone())
        .await
        .expect("restore transaction state");
    restore_transaction
        .commit()
        .await
        .expect("commit restored state");

    let mut tamper_transaction = localstore.begin_transaction().await.expect("begin tamper");
    for key in tamper_transaction
        .kv_list(
            FEDERATION_STATE_PRIMARY_NAMESPACE,
            FederationTransactionState::SECONDARY_NAMESPACE,
        )
        .await
        .expect("transaction row keys")
        .into_iter()
        .filter(|key| key.starts_with("reservation_"))
    {
        tamper_transaction
            .kv_remove(
                FEDERATION_STATE_PRIMARY_NAMESPACE,
                FederationTransactionState::SECONDARY_NAMESPACE,
                &key,
            )
            .await
            .expect("remove reservation row");
    }
    tamper_transaction
        .commit()
        .await
        .expect("commit tampered state");
    assert!(restarted.federation_transaction_state().await.is_err());
}

#[tokio::test]
async fn accepted_replacement_uses_the_existing_operation_and_fresh_signing_path() {
    let (runtime, _) = runtime_with_address_application();
    let (mint, localstore) = federated_test_mint(runtime.clone()).await;
    let mut chain_state = FederationChainObservationState::new();
    let input = spendable_input(&runtime, &mut chain_state, 18, 40_000);
    let (batch, records) = intents(&runtime);
    let original = build_proposal(
        &runtime,
        &batch,
        vec![input.clone()],
        ProposalOptions::default(),
    );
    let original_id = original.proposal_id().expect("original id");
    let original_audit = runtime
        .validate_onchain_transaction_proposal(&chain_state, &records, &original)
        .expect("original policy audit");
    let original_accepted = structurally_signed(original.clone(), original_audit.clone());
    let original_signed = original_accepted.signed.expect("signed original");
    let original_txid = original_signed.txid;
    let mut transaction_state = FederationTransactionState::new();
    for record in records.values().cloned() {
        transaction_state
            .add_pending_intent(record)
            .expect("persist pending intent");
    }
    transaction_state
        .accept_transaction(
            original.clone(),
            original_audit,
            FederationOperationId::from_bytes([70; 32]),
            70,
        )
        .expect("accept original");
    transaction_state
        .mark_transaction_signed(original_id, original_signed)
        .expect("persist signed original");
    transaction_state
        .authorize_transaction_broadcast(
            FederationTransactionBroadcastIntent {
                proposal_id: original_id,
                txid: original_txid,
                settlement_policy: FederationTransactionSettlementPolicy::new(1, 1)
                    .expect("settlement policy"),
            },
            FederationOperationId::from_bytes([71; 32]),
            71,
        )
        .expect("authorize original broadcast");
    chain_state
        .reserve_utxos(&[input.outpoint])
        .expect("reserve original input");

    let mut setup = localstore
        .begin_transaction()
        .await
        .expect("begin replacement setup");
    cdk_common::federation::write_federation_state(&mut setup, chain_state.clone())
        .await
        .expect("write reserved chain state");
    cdk_common::federation::write_federation_state(&mut setup, transaction_state.clone())
        .await
        .expect("write original transaction state");
    setup.commit().await.expect("commit replacement setup");
    seed_change_allocation_for_proposal(&localstore, &original).await;

    let replacement = replacement_proposal(&runtime, &batch, &original, 500);
    let replacement_id = replacement.proposal_id().expect("replacement id");
    let entry = accepted_entry_without_journal(
        72,
        runtime
            .transaction_proposal_operation(replacement.clone())
            .expect("replacement operation"),
    );
    persist_journal_entry(&localstore, &entry).await;
    assert!(mint
        .apply_accepted_federation_operation(&entry)
        .await
        .expect("apply replacement"));

    let durable = mint
        .federation_transaction_state()
        .await
        .expect("durable replacement state");
    assert_eq!(durable.lineage_head(batch.batch_id), Some(replacement_id));
    assert_eq!(
        durable
            .accepted_transaction(original_id)
            .expect("replaced original")
            .state,
        FederationAcceptedTransactionState::Replaced { by: replacement_id }
    );
    assert_eq!(
        durable
            .accepted_transaction(replacement_id)
            .expect("accepted replacement")
            .state,
        FederationAcceptedTransactionState::Accepted
    );
    assert_eq!(durable.reservation(input.outpoint), Some(original_id));
    assert!(mint
        .federation_transaction_signing_authorization(original_id)
        .await
        .is_err());
    let signing = mint
        .federation_transaction_signing_authorization(replacement_id)
        .await
        .expect("replacement signing authorization");
    assert_eq!(signing.proposal, replacement);
    assert_ne!(signing.policy_audit.proposal_id, original_id);
    assert_ne!(signing.policy_audit.txid, original_txid);
}

#[test]
fn aleph_bft_journal_rejects_same_batch_and_shared_utxo_competitors() {
    let (runtime, _) = runtime_with_address_application();
    let mut chain_state = FederationChainObservationState::new();
    let input = spendable_input(&runtime, &mut chain_state, 22, 40_000);
    let alternate_input = spendable_input(&runtime, &mut chain_state, 23, 40_000);
    let (first_batch, _) = intents(&runtime);
    let first = build_proposal(
        &runtime,
        &first_batch,
        vec![input.clone()],
        ProposalOptions::default(),
    );
    let second_intents = first_batch
        .intents
        .iter()
        .enumerate()
        .map(|(index, original)| {
            FederationOnchainPaymentIntent::new(
                format!("competing-{}", original.quote),
                FederationOperationId::from_bytes(
                    [u8::try_from(index + 24).expect("operation marker"); 32],
                ),
                original.destination_script.clone(),
                original.amount_sat,
                original.maximum_fee_sat,
                original.fee_tier,
                original.fee_target_blocks,
                original.creation_time + index as u64,
                original.scope,
            )
            .expect("competing intent")
        })
        .collect::<Vec<_>>();
    let second_batch =
        FederationOnchainPaymentBatch::new(second_intents, 21).expect("competing payment batch");
    let second = build_proposal(
        &runtime,
        &second_batch,
        vec![input],
        ProposalOptions::default(),
    );
    let mut journal = InMemoryFederationJournal::new();
    let first_envelope = runtime
        .transaction_proposal_operation(first)
        .expect("first envelope");
    runtime
        .validate_federated_operation_submission(&first_envelope.operation)
        .expect("proposal admission");
    first_envelope
        .verify_authorization(runtime.public_config())
        .expect("proposal authorization");
    journal
        .append(first_envelope)
        .expect("accept first proposal");
    let same_batch = build_proposal(
        &runtime,
        &first_batch,
        vec![alternate_input],
        ProposalOptions::default(),
    );
    assert!(matches!(
        journal.append(
            runtime
                .transaction_proposal_operation(same_batch)
                .expect("same-batch envelope")
        ),
        Err(FederationError::ConflictingOperation { .. })
    ));
    assert!(matches!(
        journal.append(
            runtime
                .transaction_proposal_operation(second)
                .expect("second envelope")
        ),
        Err(FederationError::ConflictingOperation { .. })
    ));
}

fn policy_v1() -> FederationOnchainTransactionPolicy {
    FederationOnchainTransactionPolicy::for_version(1).expect("policy version 1")
}

fn selection_outpoint(seed: u8) -> OutPoint {
    OutPoint::new(Txid::from_byte_array([seed; 32]), 0)
}

#[test]
fn quoted_fee_reserve_covers_a_small_payment_and_follows_the_rate() {
    let policy = policy_v1();
    // One recipient, change and four inputs: 11 + 4 * 58 + 2 * 43 = 329 vB,
    // reserved at twice the quoted rate.
    assert_eq!(
        FederationOnchainTransactionPolicy::estimated_vbytes(4, 2),
        329
    );
    assert_eq!(policy.quote_fee_reserve_sat(1), 658);
    assert_eq!(policy.quote_fee_reserve_sat(2), 1_316);
    assert_eq!(policy.quote_fee_reserve_sat(25), 16_450);
    // The previous fixed reserve at 1 sat/vB was 1,989 sat (24 inputs + 500).
    assert!(policy.quote_fee_reserve_sat(1) < 1_989);
    assert_eq!(
        policy.quote_fee_reserve_sat(u64::MAX),
        policy.maximum_absolute_fee_sat
    );
    assert_eq!(policy.minimum_fee_rate_sat_per_vb(), 1);
}

#[test]
fn payment_inputs_are_selected_largest_first_and_only_as_needed() {
    let policy = policy_v1();
    let utxos = [
        (selection_outpoint(1), 1_000),
        (selection_outpoint(2), 50_000),
        (selection_outpoint(3), 3_000),
        (selection_outpoint(4), 50_000),
        (selection_outpoint(5), 2_000),
    ];
    let reserve = policy.quote_fee_reserve_sat(1);

    // One large output pays a small payment; ties are broken by outpoint.
    let (inputs, rate) = policy
        .select_payment_inputs(&utxos, 2_000, 1, 1, reserve, 330)
        .expect("selection");
    assert_eq!(inputs, vec![selection_outpoint(2)]);
    assert_eq!(rate, 1);

    // Without large outputs, inputs are added until amount, fee and change fit.
    let small = [
        (selection_outpoint(1), 1_000),
        (selection_outpoint(3), 3_000),
        (selection_outpoint(5), 2_000),
    ];
    let (inputs, rate) = policy
        .select_payment_inputs(&small, 4_000, 1, 1, reserve, 330)
        .expect("selection");
    assert_eq!(inputs, vec![selection_outpoint(3), selection_outpoint(5)]);
    assert_eq!(rate, 1);

    // Not enough funds for amount, fee and change.
    assert!(policy
        .select_payment_inputs(&small, 5_800, 1, 1, reserve, 330)
        .is_none());
}

#[test]
fn payment_fee_rate_is_lowered_to_fit_the_accepted_reserves() {
    let policy = policy_v1();
    let utxos = (1..=12)
        .map(|seed| (selection_outpoint(seed), 1_000))
        .collect::<Vec<_>>();
    // Quoted at 1 sat/vB, built when the estimate is 10 sat/vB: a one-input
    // payment (11 + 58 + 86 = 155 vB) pays 4 sat/vB within the 658 sat reserve.
    let (inputs, rate) = policy
        .select_payment_inputs(&[(selection_outpoint(20), 2_000)], 300, 1, 10, 658, 330)
        .expect("selection");
    assert_eq!(inputs.len(), 1);
    assert_eq!(rate, 4);

    // Ten inputs (11 + 580 + 86 = 677 vB) no longer fit 658 sat at the
    // 1 sat/vB minimum, so there is no selection.
    assert!(policy
        .select_payment_inputs(&utxos, 9_000, 1, 1, 658, 330)
        .is_none());
}

#[test]
fn select_payment_inputs_falls_back_to_actual_fee_and_exact_spend_tiers() {
    let policy = policy_v1();
    let big = selection_outpoint(99);
    let mut utxos = (1..=9)
        .map(|seed| (selection_outpoint(seed), 1_000))
        .collect::<Vec<_>>();
    utxos.push((big, 100_000));

    // Tier 2: total wallet balance (109k) is below recipients (80k) + maximum_fee_sat (32_900)
    // + dust (330) = 113_230, but the single 100k UTXO easily covers 80k + actual fee
    // (155 vB * 50 sat/vB = 7_750 sat) + non-dust change.
    let (selected, rate) = policy
        .select_payment_inputs(&utxos, 80_000, 1, 50, 32_900, 330)
        .expect("tier 2 must select the single 100k UTXO with non-dust change");
    assert_eq!(selected, vec![big]);
    assert_eq!(rate, 50);

    // Tier 3: no-change spend when inputs cover recipients + exact fee without
    // exceeding maximum_fee_sat (excess 300 sat <= 658 sat).
    let exact = selection_outpoint(50);
    let (selected, rate) = policy
        .select_payment_inputs(&[(exact, 10_300)], 10_000, 1, 2, 658, 330)
        .expect("tier 3 must select an exact/no-change spend within maximum_fee_sat");
    assert_eq!(selected, vec![exact]);
    assert_eq!(rate, 2);

    // Tier 3 must NOT select a no-change spend whose unreturned excess exceeds
    // maximum_fee_sat (excess 700 sat > 658 sat, and change would be below dust
    // since 700 - 310 = 390 >= 330? Wait: 10_600 has leftover 600 < 310 + 330 = 640
    // and excess 600 <= 658, whereas 10_600 with maximum_fee_sat = 500 has excess 600 > 500).
    assert!(
        policy
            .select_payment_inputs(&[(exact, 10_600)], 10_000, 1, 2, 500, 330)
            .is_none(),
        "tier 3 must reject no-change spends whose excess exceeds maximum_fee_sat"
    );
}

pub(super) async fn seed_change_allocation_for_proposal<D>(
    store: &std::sync::Arc<D>,
    proposal: &FederationTransactionProposal,
) where
    D: cdk_common::database::MintDatabase<cdk_common::database::Error> + ?Sized,
{
    let Some(change) = &proposal.change_output else {
        return;
    };
    let mut tx = store
        .begin_transaction()
        .await
        .expect("begin change allocation seed");
    for index in 0..=change.derivation_index {
        let quote = if index == change.derivation_index {
            cdk_common::federation::federation_onchain_change_allocation_key(proposal.batch_id)
        } else {
            format!("seed-internal-{index}")
        };
        let op = cdk_common::federation::FederationAddressAllocationOperation {
            quote,
            application_id: proposal.scope.application_id,
            application_key_epoch: proposal.scope.application_key_epoch,
            keychain: FederationAddressKeychain::Internal,
        };
        let mut id_bytes = [0u8; 32];
        id_bytes[..4].copy_from_slice(&index.to_be_bytes());
        id_bytes[4] = 0xca;
        cdk_common::federation::apply_federation_address_allocation_in_tx(
            &mut tx,
            &op,
            FederationOperationId::from_bytes(id_bytes),
            u64::from(index) + 1,
        )
        .await
        .expect("seed change allocation");
    }
    tx.commit().await.expect("commit change allocation seed");
}

#[tokio::test]
async fn transaction_proposal_rejects_unallocated_and_mismatched_change_derivation_index() {
    let (runtime, application_id) = runtime_with_address_application();
    let (mint, localstore) = federated_test_mint(runtime.clone()).await;
    let mut chain_state = FederationChainObservationState::new();
    let input_1 = spendable_input(&runtime, &mut chain_state, 31, 40_000);
    let input_2 = spendable_input(&runtime, &mut chain_state, 32, 40_000);
    let (batch_1, records_1) = intents(&runtime);

    // Build a second distinct batch for the collapsed-round race.
    let batch_2_intents = batch_1
        .intents
        .iter()
        .enumerate()
        .map(|(index, original)| {
            FederationOnchainPaymentIntent::new(
                format!("race-batch-2-{}", original.quote),
                FederationOperationId::from_bytes([u8::try_from(80 + index).expect("marker"); 32]),
                original.destination_script.clone(),
                original.amount_sat,
                original.maximum_fee_sat,
                original.fee_tier,
                original.fee_target_blocks,
                original.creation_time + 10 + index as u64,
                original.scope,
            )
            .expect("batch 2 intent")
        })
        .collect::<Vec<_>>();
    let batch_2 = FederationOnchainPaymentBatch::new(batch_2_intents, 42).expect("batch 2");
    let records_2: BTreeMap<_, _> = batch_2
        .intents
        .iter()
        .cloned()
        .map(|intent| {
            let record = FederationOnchainPaymentIntentRecord::pending(intent).expect("record");
            (record.intent_id, record)
        })
        .collect();

    let mut transaction_state = FederationTransactionState::new();
    for record in records_1.values().chain(records_2.values()).cloned() {
        transaction_state
            .add_pending_intent(record)
            .expect("seed pending intent");
    }
    let mut setup = localstore.begin_transaction().await.expect("begin setup");
    cdk_common::federation::write_federation_state(&mut setup, chain_state)
        .await
        .expect("write chain state");
    cdk_common::federation::write_federation_state(&mut setup, transaction_state)
        .await
        .expect("write transaction state");
    setup.commit().await.expect("commit setup");

    // 1. Unallocated far-future change derivation index (2_000_000_000) MUST be rejected.
    let stranded_change = build_proposal(
        &runtime,
        &batch_1,
        vec![input_1.clone()],
        ProposalOptions {
            change_script_index: 2_000_000_000,
            declared_change_index: 2_000_000_000,
            ..ProposalOptions::default()
        },
    );
    let stranded_id = stranded_change.proposal_id().expect("stranded id");
    let stranded_entry = accepted_entry_without_journal(
        10,
        runtime
            .transaction_proposal_operation(stranded_change)
            .expect("stranded op"),
    );
    persist_journal_entry(&localstore, &stranded_entry).await;
    let stranded_err = mint
        .apply_accepted_federation_operation(&stranded_entry)
        .await
        .expect_err("unallocated change derivation_index must be rejected");
    assert!(
        crate::mint::is_definitive_federation_apply_rejection(&stranded_err),
        "unallocated change rejection must be definitive, got: {stranded_err}"
    );
    assert!(mint
        .federation_transaction_signing_authorization(stranded_id)
        .await
        .is_err());

    // 2. Collapsed-round race: allocate batch_1 (index 0) and batch_2 (index 1),
    // then submit batch_2 with stale change_index = 0.
    let alloc_1 = accepted_entry_without_journal(
        11,
        runtime
            .address_allocation_operation(
                format!("wallet-change-{}", batch_1.batch_id),
                application_id,
                3,
                FederationAddressKeychain::Internal,
            )
            .expect("alloc 1"),
    );
    let alloc_2 = accepted_entry_without_journal(
        12,
        runtime
            .address_allocation_operation(
                format!("wallet-change-{}", batch_2.batch_id),
                application_id,
                3,
                FederationAddressKeychain::Internal,
            )
            .expect("alloc 2"),
    );
    persist_and_apply_entry(&mint, &alloc_1).await;
    persist_and_apply_entry(&mint, &alloc_2).await;

    let stale_race_proposal = build_proposal(
        &runtime,
        &batch_2,
        vec![input_2.clone()],
        ProposalOptions {
            change_script_index: 0,
            declared_change_index: 0,
            ..ProposalOptions::default()
        },
    );
    let stale_entry = accepted_entry_without_journal(
        13,
        runtime
            .transaction_proposal_operation(stale_race_proposal)
            .expect("stale race op"),
    );
    persist_journal_entry(&localstore, &stale_entry).await;
    let stale_err = mint
        .apply_accepted_federation_operation(&stale_entry)
        .await
        .expect_err("mismatched change derivation_index in collapsed-round race must be rejected");
    assert!(
        crate::mint::is_definitive_federation_apply_rejection(&stale_err),
        "mismatched change rejection must be definitive, got: {stale_err}"
    );

    // 3. Retrying batch_2 with its allocated index 1 succeeds and authorizes signing.
    let valid_batch_2 = build_proposal(
        &runtime,
        &batch_2,
        vec![input_2],
        ProposalOptions {
            change_script_index: 1,
            declared_change_index: 1,
            ..ProposalOptions::default()
        },
    );
    let valid_id = valid_batch_2.proposal_id().expect("valid id");
    let valid_entry = accepted_entry_without_journal(
        14,
        runtime
            .transaction_proposal_operation(valid_batch_2)
            .expect("valid op"),
    );
    persist_and_apply_entry(&mint, &valid_entry).await;
    assert!(mint
        .federation_transaction_signing_authorization(valid_id)
        .await
        .is_ok());
}
