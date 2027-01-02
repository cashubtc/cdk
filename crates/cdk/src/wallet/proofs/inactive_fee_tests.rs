use std::collections::{HashMap, HashSet};

use cdk_common::amount::KeysetFeeAndAmounts;

use crate::fees::calculate_fee;
use crate::nuts::{Id, Proofs, ProofsMethods};
use crate::wallet::test_utils::{
    make_inactive_keyset, test_keyset_id, test_keyset_with_fee, test_proof,
};
use crate::{Amount, Error, Wallet};

fn fees(inactive: Id) -> KeysetFeeAndAmounts {
    [inactive, test_keyset_id()]
        .into_iter()
        .map(|id| (id, (500, vec![1, 2, 4, 8, 16]).into()))
        .collect()
}

fn net(proofs: &Proofs, fees: &KeysetFeeAndAmounts) -> Amount {
    let rates = fees.iter().map(|(id, fee)| (*id, fee.fee())).collect();
    proofs.total_amount().unwrap()
        - calculate_fee(&proofs.count_by_keyset(), &rates)
            .unwrap()
            .total
}

#[test]
fn inactive_selection_covers_fees() {
    let inactive = make_inactive_keyset().id;
    let fees = fees(inactive);
    let proofs = vec![test_proof(inactive, 8), test_proof(inactive, 4)];
    let selected =
        Wallet::select_proofs(8.into(), proofs, &vec![test_keyset_id()], &fees, true).unwrap();
    assert_eq!(selected.len(), 2);
    assert!(net(&selected, &fees) >= Amount::from(8));
}

#[test]
fn inactive_selection_rejects_insufficient_net_amount() {
    let inactive = make_inactive_keyset().id;
    let result = Wallet::select_proofs(
        8.into(),
        vec![test_proof(inactive, 8)],
        &vec![test_keyset_id()],
        &fees(inactive),
        true,
    );
    assert!(matches!(result, Err(Error::InsufficientFunds)));
}

#[test]
fn inactive_selection_can_cover_shortfall_with_active_proof() {
    let inactive = make_inactive_keyset().id;
    let fees = fees(inactive);
    let selected = Wallet::select_proofs(
        8.into(),
        vec![test_proof(inactive, 8), test_proof(test_keyset_id(), 1)],
        &vec![test_keyset_id()],
        &fees,
        true,
    )
    .unwrap();
    assert_eq!(net(&selected, &fees), Amount::from(8));
}

#[test]
fn inactive_selection_still_prefers_older_equivalent_proofs() {
    let inactive = make_inactive_keyset().id;
    let older = test_proof(inactive, 8);
    let newer = test_proof(inactive, 8);
    let extra = test_proof(inactive, 1);
    let indices = HashMap::from([(older.clone(), 1), (newer.clone(), 2), (extra.clone(), 3)]);
    let selected = Wallet::select_proofs_with_derivation_indices(
        8.into(),
        vec![newer.clone(), older.clone(), extra.clone()],
        &vec![test_keyset_id()],
        &fees(inactive),
        true,
        &indices,
    )
    .unwrap();
    assert!(selected.contains(&older));
    assert!(selected.contains(&extra));
    assert!(!selected.contains(&newer));
}

#[test]
fn inactive_selection_without_fees_keeps_nominal_selection() {
    let inactive = make_inactive_keyset().id;
    let selected = Wallet::select_proofs(
        8.into(),
        vec![test_proof(inactive, 8), test_proof(inactive, 4)],
        &vec![test_keyset_id()],
        &fees(inactive),
        false,
    )
    .unwrap();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected.total_amount().unwrap(), Amount::from(8));
}

/// Fee map with a rate per keyset; keysets left out have no fee metadata.
fn rates(rates: &[(Id, u64)]) -> KeysetFeeAndAmounts {
    rates
        .iter()
        .map(|(id, ppk)| (*id, (*ppk, vec![1, 2, 4, 8, 16]).into()))
        .collect()
}

// #2598: the older proof of an equal-value pair costs an input fee and the newer one does
// not. The age-preferred selection takes the older one and then tops up with another proof
// to cover its fee.
#[test]
fn inactive_selection_prefers_lower_fee_equal_value_proof() {
    let paid = test_keyset_with_fee(1000).id;
    let free = test_keyset_with_fee(0).id;
    let fees = rates(&[(paid, 1000), (free, 0), (test_keyset_id(), 0)]);
    let older_paid = test_proof(paid, 8);
    let newer_free = test_proof(free, 8);
    let extra = test_proof(free, 1);
    let indices = HashMap::from([
        (older_paid.clone(), 1),
        (newer_free.clone(), 2),
        (extra.clone(), 3),
    ]);
    let proofs = vec![older_paid.clone(), newer_free.clone(), extra];

    let selected = Wallet::select_proofs_with_derivation_indices(
        8.into(),
        proofs.clone(),
        &vec![test_keyset_id()],
        &fees,
        true,
        &indices,
    )
    .unwrap();
    assert_eq!(selected, vec![newer_free]);

    // Without fees the age preference is unchanged.
    let selected = Wallet::select_proofs_with_derivation_indices(
        8.into(),
        proofs,
        &vec![test_keyset_id()],
        &fees,
        false,
        &indices,
    )
    .unwrap();
    assert_eq!(selected, vec![older_paid]);
}

// #2598: equal-value subsets of different composition, an older paid 8 against two free 4s.
#[test]
fn inactive_selection_prefers_lower_fee_equal_value_subset() {
    let paid = test_keyset_with_fee(1000).id;
    let free = test_keyset_with_fee(0).id;
    let fees = rates(&[(paid, 1000), (free, 0), (test_keyset_id(), 0)]);
    let older_paid = test_proof(paid, 8);
    let (four_a, four_b) = (test_proof(free, 4), test_proof(free, 4));
    let indices = HashMap::from([
        (older_paid.clone(), 1),
        (four_a.clone(), 2),
        (four_b.clone(), 3),
    ]);

    let selected = Wallet::select_proofs_with_derivation_indices(
        8.into(),
        vec![older_paid, four_a, four_b],
        &vec![test_keyset_id()],
        &fees,
        true,
        &indices,
    )
    .unwrap();
    assert_eq!(selected.total_amount().unwrap(), Amount::from(8));
    assert_eq!(net(&selected, &fees), Amount::from(8));
}

// The cheaper equal-value start can end up dearer once the fee-blind top-up has run: here it
// would spend 5 with a fee of 3, against the age-preferred selection's 4 with a fee of 2. The
// age-preferred selection is kept.
#[test]
fn inactive_selection_keeps_age_preferred_selection_when_the_cheaper_start_ends_dearer() {
    let (k250, k1000, k1500) = (
        test_keyset_with_fee(250).id,
        test_keyset_with_fee(1000).id,
        test_keyset_with_fee(1500).id,
    );
    let fees = rates(&[
        (k250, 250),
        (k1000, 1000),
        (k1500, 1500),
        (test_keyset_id(), 600),
    ]);
    let cheap_2 = test_proof(k250, 2);
    let active_2 = test_proof(test_keyset_id(), 2);
    let paid_1 = test_proof(k1000, 1);
    let dear_2 = test_proof(k1500, 2);
    let indices = HashMap::from([
        (paid_1.clone(), 1),
        (dear_2.clone(), 2),
        (cheap_2.clone(), 3),
        (active_2.clone(), 4),
    ]);

    let selected = Wallet::select_proofs_with_derivation_indices(
        2.into(),
        vec![cheap_2.clone(), active_2, paid_1, dear_2.clone()],
        &vec![test_keyset_id()],
        &fees,
        true,
        &indices,
    )
    .unwrap();
    assert_eq!(selected.len(), 2);
    assert!(selected.contains(&cheap_2) && selected.contains(&dear_2));
}

// An unselected proof whose keyset has no fee metadata must not make the selection fail.
#[test]
fn inactive_selection_ignores_missing_fee_metadata_of_an_unselected_proof() {
    let free = test_keyset_with_fee(0).id;
    let unknown = make_inactive_keyset().id;
    let fees = rates(&[(free, 0), (test_keyset_id(), 0)]);
    let older_free = test_proof(free, 8);
    let newer_unknown = test_proof(unknown, 8);
    let indices = HashMap::from([(older_free.clone(), 1), (newer_unknown.clone(), 2)]);

    let selected = Wallet::select_proofs_with_derivation_indices(
        8.into(),
        vec![newer_unknown, older_free.clone()],
        &vec![test_keyset_id()],
        &fees,
        true,
        &indices,
    )
    .unwrap();
    assert_eq!(selected, vec![older_free]);
}

// Missing fee metadata for a proof that has to be spent is still an error.
#[test]
fn inactive_selection_still_reports_missing_fee_metadata_of_a_selected_proof() {
    let unknown = make_inactive_keyset().id;
    let result = Wallet::select_proofs(
        8.into(),
        vec![test_proof(unknown, 8)],
        &vec![test_keyset_id()],
        &rates(&[(test_keyset_id(), 0)]),
        true,
    );
    assert!(matches!(result, Err(Error::KeysetUnknown(id)) if id == unknown));
}

// One inactive keyset at 600 ppk holding three 2s, a 4 and a 16, with a target of 4. The
// fee-aware pass picks 2 + 4, which ends at the same cost as the age-preferred three 2s
// (value 6, fee 2) once topped up. Equal cost keeps the age-preferred selection.
#[test]
fn inactive_selection_keeps_age_preferred_selection_when_the_cost_is_equal() {
    let inactive = test_keyset_with_fee(600).id;
    let fees = rates(&[(inactive, 600), (test_keyset_id(), 600)]);
    let twos = [
        test_proof(inactive, 2),
        test_proof(inactive, 2),
        test_proof(inactive, 2),
    ];
    let four = test_proof(inactive, 4);
    let sixteen = test_proof(inactive, 16);
    let indices = HashMap::from([
        (twos[0].clone(), 4),
        (twos[1].clone(), 1),
        (four.clone(), 3),
        (twos[2].clone(), 2),
        (sixteen.clone(), 5),
    ]);
    let mut proofs = twos.to_vec();
    proofs.extend([four, sixteen]);

    let selected = Wallet::select_proofs_with_derivation_indices(
        4.into(),
        proofs,
        &vec![test_keyset_id()],
        &fees,
        true,
        &indices,
    )
    .unwrap();
    assert_eq!(
        selected.into_iter().collect::<HashSet<_>>(),
        HashSet::from(twos)
    );
}

// The search picks the 8 from the 500 ppk keyset over the equal free 8 without comparing
// them, and the top-up then adds the free 8 to pay its fee (value 17, fee 1). Swapping
// before the top-up spends 8 + 1 with no fee.
#[test]
fn inactive_selection_swaps_a_proof_for_a_same_amount_lower_fee_one() {
    let (free, paid) = (test_keyset_with_fee(0).id, test_keyset_with_fee(500).id);
    let fees = rates(&[(free, 0), (paid, 500), (test_keyset_id(), 0)]);
    let free_8 = test_proof(free, 8);
    let one = test_proof(free, 1);
    let paid_8 = test_proof(paid, 8);
    let indices = HashMap::from([(free_8.clone(), 1), (paid_8.clone(), 2), (one.clone(), 3)]);

    let selected = Wallet::select_proofs_with_derivation_indices(
        9.into(),
        vec![free_8.clone(), one.clone(), paid_8],
        &vec![test_keyset_id()],
        &fees,
        true,
        &indices,
    )
    .unwrap();
    assert_eq!(
        selected.into_iter().collect::<HashSet<_>>(),
        HashSet::from([free_8, one])
    );
}

// The fee top-up adds the older 2 from the 1500 ppk keyset although a free 2 is available.
// Swapping after the top-up keeps the value at 6 and lowers the fee from 2 to 1.
#[test]
fn inactive_selection_swaps_a_top_up_proof_for_a_same_amount_lower_fee_one() {
    let (k0, k500, k1500) = (
        test_keyset_with_fee(0).id,
        test_keyset_with_fee(500).id,
        test_keyset_with_fee(1500).id,
    );
    let fees = rates(&[(k0, 0), (k500, 500), (k1500, 1500), (test_keyset_id(), 0)]);
    let four = test_proof(k500, 4);
    let older_dear_2 = test_proof(k1500, 2);
    let newer_dear_2 = test_proof(k1500, 2);
    let free_2 = test_proof(k0, 2);
    let indices = HashMap::from([
        (four.clone(), 1),
        (older_dear_2.clone(), 2),
        (free_2.clone(), 3),
        (newer_dear_2.clone(), 4),
    ]);

    let selected = Wallet::select_proofs_with_derivation_indices(
        4.into(),
        vec![four.clone(), older_dear_2, newer_dear_2, free_2.clone()],
        &vec![test_keyset_id()],
        &fees,
        true,
        &indices,
    )
    .unwrap();
    assert_eq!(
        selected.into_iter().collect::<HashSet<_>>(),
        HashSet::from([four, free_2])
    );
}

// A swap that lowers the keyset rate but not the rounded fee (1 either way) is not worth
// giving up the older proof for.
#[test]
fn inactive_selection_keeps_the_older_proof_when_a_swap_does_not_lower_the_fee() {
    let (k600, k500) = (test_keyset_with_fee(600).id, test_keyset_with_fee(500).id);
    let fees = rates(&[(k600, 600), (k500, 500), (test_keyset_id(), 0)]);
    let older = test_proof(k600, 2);
    let newer = test_proof(k500, 2);
    let indices = HashMap::from([(older.clone(), 1), (newer.clone(), 2)]);

    let selected = Wallet::select_proofs_with_derivation_indices(
        1.into(),
        vec![newer, older.clone()],
        &vec![test_keyset_id()],
        &fees,
        true,
        &indices,
    )
    .unwrap();
    assert_eq!(selected, vec![older]);
}
