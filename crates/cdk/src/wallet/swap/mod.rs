//! Swap module for the wallet.
//!
//! This module provides functionality for swapping proofs.

use cdk_common::amount::FeeAndAmounts;
use cdk_common::Id;
use tracing::instrument;

use crate::amount::SplitTarget;
use crate::fees::ProofsFeeBreakdown;
use crate::nuts::nut00::ProofsMethods;
use crate::nuts::nut01::SecretKey;
use crate::nuts::nut02::KeySetVersion;
use crate::nuts::{PreMintSecrets, PreSwap, Proofs, SpendingConditions, SwapRequest};
use crate::{Amount, Error, Wallet};

pub(crate) mod saga;

use saga::SwapSaga;

/// Controls whether swap operations should reserve proofs in the database.
///
/// When a swap is performed as a nested operation within a parent saga
/// (send, melt, receive), the parent has already reserved the proofs.
/// Passing [`ProofReservation::Skip`] avoids a double-reservation conflict
/// that would otherwise fail with `ProofNotUnspent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProofReservation {
    /// Reserve proofs as part of the swap (default for standalone swaps).
    Reserve,
    /// Skip reservation because a parent saga already reserved these proofs.
    Skip,
}

/// Validated swap outputs, computed without any database writes.
pub(crate) struct SwapPlan {
    send_amount: Option<Amount>,
    change_amount: Amount,
    amount_split_target: SplitTarget,
    /// Send outputs with spending conditions or nutroot locks (non-seed secrets, no counter).
    /// `Some` when spending conditions or a nutroot option were provided.
    conditional_send: Option<(PreMintSecrets, Option<Vec<SecretKey>>)>,
    nutroot_spend_info: Vec<(crate::secret::Secret, crate::nuts::nut00::SpendInfo)>,
}

impl Wallet {
    /// Swap proofs using the saga pattern.
    ///
    /// This method reserves the input proofs before performing the swap,
    /// ensuring they cannot be used by concurrent operations.
    #[instrument(skip(self, input_proofs))]
    pub async fn swap(
        &self,
        amount: Option<Amount>,
        amount_split_target: SplitTarget,
        input_proofs: Proofs,
        spending_conditions: Option<SpendingConditions>,
        include_fees: bool,
        use_p2bk: bool,
    ) -> Result<Option<Proofs>, Error> {
        self.swap_internal(
            amount,
            amount_split_target,
            input_proofs,
            spending_conditions,
            include_fees,
            use_p2bk,
            None,
            None,
            Default::default(),
        )
        .await
    }

    /// Swap proofs without reserving them first.
    ///
    /// This is intended for internal use by parent sagas (send, melt, receive)
    /// that have already reserved the proofs. Calling this on unreserved proofs
    /// bypasses the reservation safety check.
    ///
    /// `parent_operation_id` is the operation holding the reservation. Swap
    /// recovery replays only inputs held by the swap or by that parent.
    #[instrument(skip(self, input_proofs))]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn swap_no_reserve(
        &self,
        parent_operation_id: uuid::Uuid,
        amount: Option<Amount>,
        amount_split_target: SplitTarget,
        input_proofs: Proofs,
        spending_conditions: Option<SpendingConditions>,
        include_fees: bool,
        use_p2bk: bool,
        nutroot: Option<crate::nuts::nut18::NutrootOption>,
    ) -> Result<Option<Proofs>, Error> {
        self.swap_internal(
            amount,
            amount_split_target,
            input_proofs,
            spending_conditions,
            include_fees,
            use_p2bk,
            nutroot,
            Some(parent_operation_id),
            Default::default(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn swap_no_reserve_with_v3_spends(
        &self,
        parent_operation_id: uuid::Uuid,
        amount: Option<Amount>,
        amount_split_target: SplitTarget,
        input_proofs: Proofs,
        spending_conditions: Option<SpendingConditions>,
        include_fees: bool,
        use_p2bk: bool,
        nutroot: Option<crate::nuts::nut18::NutrootOption>,
        v3_spends: crate::wallet::nutroot::V3Spends,
    ) -> Result<Option<Proofs>, Error> {
        self.swap_internal(
            amount,
            amount_split_target,
            input_proofs,
            spending_conditions,
            include_fees,
            use_p2bk,
            nutroot,
            Some(parent_operation_id),
            v3_spends,
        )
        .await
    }

    /// Internal swap implementation
    ///
    /// Without a parent the swap reserves its inputs; with one, the parent
    /// already holds the reservation.
    #[allow(clippy::too_many_arguments)]
    async fn swap_internal(
        &self,
        amount: Option<Amount>,
        amount_split_target: SplitTarget,
        input_proofs: Proofs,
        spending_conditions: Option<SpendingConditions>,
        include_fees: bool,
        use_p2bk: bool,
        nutroot: Option<crate::nuts::nut18::NutrootOption>,
        parent_operation_id: Option<uuid::Uuid>,
        v3_spends: crate::wallet::nutroot::V3Spends,
    ) -> Result<Option<Proofs>, Error> {
        tracing::info!("Swapping");

        let proof_reservation = match parent_operation_id {
            Some(_) => ProofReservation::Skip,
            None => ProofReservation::Reserve,
        };
        self.retry_on_inactive_keyset(|| async {
            let saga = match parent_operation_id {
                Some(parent) => SwapSaga::new(self).with_parent_operation(parent),
                None => SwapSaga::new(self),
            }
            .with_v3_spends(v3_spends.clone());
            let saga = saga
                .prepare_with_nutroot(
                    amount,
                    amount_split_target.clone(),
                    input_proofs.clone(),
                    spending_conditions.clone(),
                    use_p2bk,
                    include_fees,
                    proof_reservation,
                    nutroot.clone(),
                )
                .await?;
            let saga = saga.execute().await?;
            Ok(saga.into_send_proofs())
        })
        .await
    }

    /// Total of the send outputs of a swap.
    ///
    /// Send outputs are always split with [`SplitTarget::default`]. When
    /// `include_fees` is set they also cover the input fee the receiver pays
    /// to redeem them.
    pub(crate) async fn swap_send_amount(
        &self,
        active_keyset_id: &Id,
        fee_and_amounts: &FeeAndAmounts,
        amount: Option<Amount>,
        include_fees: bool,
    ) -> Result<Option<Amount>, Error> {
        let Some(amount) = amount else {
            return Ok(None);
        };

        if !include_fees {
            return Ok(Some(amount));
        }

        let split_count = amount
            .split_targeted(&SplitTarget::default(), fee_and_amounts)?
            .len();

        let fee_to_redeem = self
            .get_keyset_count_fee(active_keyset_id, split_count as u64)
            .await?;

        amount
            .checked_add(fee_to_redeem)
            .map(Some)
            .ok_or(Error::AmountOverflow)
    }

    /// Validate swap inputs and compute the output plan without writing to the
    /// database or incrementing the keyset counter.
    #[instrument(skip(self, proofs))]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn plan_swap(
        &self,
        active_keyset_id: Id,
        fee_and_amounts: &FeeAndAmounts,
        amount: Option<Amount>,
        amount_split_target: SplitTarget,
        proofs: &Proofs,
        spending_conditions: Option<SpendingConditions>,
        include_fees: bool,
        use_p2bk: bool,
        proofs_fee_breakdown: &ProofsFeeBreakdown,
        nutroot: Option<&crate::nuts::nut18::NutrootOption>,
    ) -> Result<SwapPlan, Error> {
        if let Some(nutroot) = nutroot {
            self.validate_nutroot_lock(active_keyset_id, nutroot)
                .await?;
        }
        let proofs_total = proofs.total_amount()?;

        // A v3 secret is a curve point, so it cannot encode spending
        // conditions. Fail before reserving: nothing releases a reservation
        // made here until the saga is persisted.
        if spending_conditions.is_some()
            && active_keyset_id.get_version() == KeySetVersion::Version02
        {
            return Err(Error::InvalidSpendConditions(
                "spending conditions are not supported on v3 keysets".to_string(),
            ));
        }
        let total_to_subtract = amount
            .unwrap_or(Amount::ZERO)
            .checked_add(proofs_fee_breakdown.total)
            .ok_or(Error::AmountOverflow)?;

        let change_amount: Amount = proofs_total
            .checked_sub(total_to_subtract)
            .ok_or(Error::InsufficientFunds)?;

        let send_amount = self
            .swap_send_amount(&active_keyset_id, fee_and_amounts, amount, include_fees)
            .await?;
        let fee_to_redeem = send_amount
            .unwrap_or(Amount::ZERO)
            .checked_sub(amount.unwrap_or(Amount::ZERO))
            .ok_or(Error::AmountOverflow)?;
        let change_amount = change_amount
            .checked_sub(fee_to_redeem)
            .ok_or(Error::InsufficientFunds)?;

        // Validate explicit split targets up front without reading DB state;
        // SplitTarget::None is resolved in `create_swap`, after callers have
        // moved the input proofs out of `Unspent`, so state refill does not
        // count the proofs being swapped out.
        if !matches!(amount_split_target, SplitTarget::None) {
            change_amount.split_targeted(&amount_split_target, fee_and_amounts)?;
        }

        let mut nutroot_spend_info = Vec::new();
        let spending_conditions = match nutroot {
            Some(_) if spending_conditions.is_some() => {
                return Err(Error::Custom(
                    "A send locks to NUT-10 conditions or a nutroot option, not both".to_string(),
                ))
            }
            _ => spending_conditions,
        };
        let conditional_send = match (spending_conditions, nutroot) {
            (None, Some(nutroot)) => {
                // Each send output's secret is built from the payment
                // request's nutroot option, with a fresh ephemeral and NUMS
                // offset per output (NUT-18).
                let amounts = send_amount
                    .unwrap_or(Amount::ZERO)
                    .split_targeted(&SplitTarget::default(), fee_and_amounts)?;
                let mut secrets = Vec::with_capacity(amounts.len());
                for _ in &amounts {
                    let payment = nutroot.pay(
                        &crate::nuts::SecretKey::generate(),
                        &crate::nuts::SecretKey::generate(),
                    )?;
                    let secret = crate::secret::Secret::from_point(&payment.secret);
                    nutroot_spend_info.push((secret.clone(), payment.spend_info));
                    secrets.push(secret);
                }
                Some((
                    PreMintSecrets::from_secrets(active_keyset_id, amounts, secrets)?,
                    None,
                ))
            }
            (Some(conditions), None) => {
                let (send_secrets, ephemeral_key) = if use_p2bk {
                    if let SpendingConditions::P2PKConditions { data, conditions } = conditions {
                        let is_sig_all = conditions
                            .as_ref()
                            .is_some_and(|c| c.sig_flag == crate::nuts::nut11::SigFlag::SigAll);
                        let amount_split = send_amount
                            .unwrap_or(Amount::ZERO)
                            .split_targeted(&SplitTarget::default(), fee_and_amounts)?;
                        let keys_count = if is_sig_all { 1 } else { amount_split.len() };
                        let ephemeral_keys: Vec<_> =
                            (0..keys_count).map(|_| SecretKey::generate()).collect();
                        (
                            PreMintSecrets::with_p2bk(
                                active_keyset_id,
                                send_amount.unwrap_or(Amount::ZERO),
                                &SplitTarget::default(),
                                data,
                                conditions,
                                &ephemeral_keys,
                                fee_and_amounts,
                            )?,
                            Some(ephemeral_keys),
                        )
                    } else {
                        return Err(Error::Custom("P2BK requires P2PK conditions".to_string()));
                    }
                } else {
                    (
                        PreMintSecrets::with_conditions(
                            active_keyset_id,
                            send_amount.unwrap_or(Amount::ZERO),
                            &SplitTarget::default(),
                            &conditions,
                            fee_and_amounts,
                        )?,
                        None,
                    )
                };

                Some((send_secrets, ephemeral_key))
            }
            (None, None) => {
                send_amount
                    .unwrap_or(Amount::ZERO)
                    .split_targeted(&SplitTarget::default(), fee_and_amounts)?;
                None
            }
            (Some(_), Some(_)) => unreachable!("checked above"),
        };

        Ok(SwapPlan {
            send_amount,
            change_amount,
            amount_split_target,
            conditional_send,
            nutroot_spend_info,
        })
    }

    /// Create Swap Payload from a validated [`SwapPlan`].
    ///
    /// Resolves state-refill split targets against current unspent proofs
    /// (callers must have moved the input proofs out of `Unspent` first),
    /// allocates the deterministic counter range, derives secrets, and returns
    /// the [`PreSwap`] along with the allocated `(counter_start, counter_end)`
    /// range.
    #[instrument(skip(self, proofs, plan))]
    pub(crate) async fn create_swap(
        &self,
        active_keyset_id: Id,
        fee_and_amounts: &FeeAndAmounts,
        proofs: Proofs,
        plan: SwapPlan,
        proofs_fee_breakdown: &ProofsFeeBreakdown,
    ) -> Result<(PreSwap, u32, u32), Error> {
        tracing::info!("Creating swap");

        // If a non None split target is passed use that
        // else use state refill (callers have already moved inputs out of Unspent)
        let change_split_target = match plan.amount_split_target {
            SplitTarget::None => {
                self.determine_split_target_values(plan.change_amount, fee_and_amounts)
                    .await?
            }
            s => s,
        };

        let change_count = plan
            .change_amount
            .split_targeted(&change_split_target, fee_and_amounts)?
            .len() as u32;

        let total_secrets_needed = match plan.conditional_send {
            Some(_) => change_count,
            None => {
                let send_count = plan
                    .send_amount
                    .unwrap_or(Amount::ZERO)
                    .split_targeted(&SplitTarget::default(), fee_and_amounts)?
                    .len() as u32;
                send_count + change_count
            }
        };

        // Atomically get the counter range we need
        let (starting_counter, counter_end) = if total_secrets_needed > 0 {
            tracing::debug!(
                "Incrementing keyset {} counter by {}",
                active_keyset_id,
                total_secrets_needed
            );

            let new_counter = self
                .localstore
                .increment_keyset_counter(&active_keyset_id, total_secrets_needed)
                .await?;

            (new_counter - total_secrets_needed, new_counter)
        } else {
            (0, 0)
        };

        let mut count = starting_counter;
        let derived_secret_count;
        let mut p2bk_ephemeral_key = None;

        let (mut desired_messages, change_messages) = match plan.conditional_send {
            Some((send_secrets, ephemeral_key)) => {
                let change_premint_secrets = PreMintSecrets::from_seed(
                    active_keyset_id,
                    count,
                    &self.seed,
                    plan.change_amount,
                    &change_split_target,
                    fee_and_amounts,
                )?;

                derived_secret_count = change_premint_secrets.len();
                p2bk_ephemeral_key = ephemeral_key;
                (send_secrets, change_premint_secrets)
            }
            None => {
                let premint_secrets = PreMintSecrets::from_seed(
                    active_keyset_id,
                    count,
                    &self.seed,
                    plan.send_amount.unwrap_or(Amount::ZERO),
                    &SplitTarget::default(),
                    fee_and_amounts,
                )?;

                count += premint_secrets.len() as u32;

                let change_premint_secrets = PreMintSecrets::from_seed(
                    active_keyset_id,
                    count,
                    &self.seed,
                    plan.change_amount,
                    &change_split_target,
                    fee_and_amounts,
                )?;

                derived_secret_count = change_premint_secrets.len() + premint_secrets.len();

                (premint_secrets, change_premint_secrets)
            }
        };

        // Combine the BlindedMessages totaling the desired amount with change
        desired_messages.combine(change_messages);
        // Sort the premint secrets to avoid finger printing
        desired_messages.sort_secrets();

        let swap_request = SwapRequest::new(proofs, desired_messages.blinded_messages());

        Ok((
            PreSwap {
                pre_mint_secrets: desired_messages,
                swap_request,
                derived_secret_count: derived_secret_count as u32,
                fee: proofs_fee_breakdown.total,
                p2bk_secret_keys: p2bk_ephemeral_key,
                nutroot_spend_info: plan.nutroot_spend_info,
            },
            starting_counter,
            counter_end,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cdk_common::wallet::{KeysetLoadPolicy, ProofInfo};
    use cdk_common::CurrencyUnit;

    use crate::amount::SplitTarget;
    use crate::nuts::State;
    use crate::wallet::test_utils::{
        create_test_db, create_test_wallet_with_mock, make_inactive_keyset, test_keyset,
        test_keyset_id, test_mint_url, test_proof, MockMintConnector,
    };
    use crate::Error;

    /// When the mint returns InactiveKeyset on a swap and the active keyset
    /// has rotated, the wallet should retry the swap with the new keyset.
    #[tokio::test]
    async fn swap_retries_on_inactive_keyset_after_rotation() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        db.add_mint(mint_url.clone(), None).await.unwrap();

        let mock = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db.clone(), mock.clone()).await;

        // Prime cache with keyset A as active
        wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();

        let keyset_a_id = test_keyset_id();

        // Store proofs in the DB so reserve_proofs can find them.
        // Use amounts 1+2=3 so that after fee (1 sat for 2 inputs), the output
        // amount of 2 is expressible in keyset B's shifted denominations (min 2).
        let proof1 = test_proof(keyset_a_id, 1);
        let proof2 = test_proof(keyset_a_id, 2);
        let pi1 = ProofInfo::new(
            proof1.clone(),
            mint_url.clone(),
            State::Unspent,
            CurrencyUnit::Sat,
        )
        .unwrap();
        let pi2 =
            ProofInfo::new(proof2.clone(), mint_url, State::Unspent, CurrencyUnit::Sat).unwrap();
        let proof_ys = vec![pi1.y, pi2.y];
        db.update_proofs(vec![pi1, pi2], vec![]).await.unwrap();

        // Rotate keysets on the mock: A becomes inactive, B becomes active
        let mut old = test_keyset();
        old.active = Some(false);
        let mut rotated = make_inactive_keyset();
        rotated.active = Some(true);
        let keyset_b_id = rotated.id;
        mock.set_mint_keys_response(Ok(vec![old, rotated]));

        // First post_swap → InactiveKeyset, second → TokenAlreadySpent
        // (we can't construct valid blind signatures, so use a different error
        // to prove the retry happened)
        mock.push_post_swap_response(Err(Error::InactiveKeyset));
        mock.push_post_swap_response(Err(Error::TokenAlreadySpent));

        let result = wallet
            .swap(
                None,
                SplitTarget::default(),
                vec![proof1, proof2],
                None,
                false,
                false,
            )
            .await;

        // The second attempt's error should surface, not InactiveKeyset
        assert!(
            matches!(result, Err(Error::TokenAlreadySpent)),
            "expected TokenAlreadySpent from retry, got: {result:?}"
        );

        let requests = mock.captured_swap_requests();
        assert_eq!(requests.len(), 2, "post_swap should be called twice");

        // First attempt targeted keyset A
        assert!(
            requests[0]
                .outputs()
                .iter()
                .all(|o| o.keyset_id == keyset_a_id),
            "first swap attempt should target keyset A"
        );
        // Second attempt targeted keyset B
        assert!(
            requests[1]
                .outputs()
                .iter()
                .all(|o| o.keyset_id == keyset_b_id),
            "second swap attempt should target keyset B"
        );

        let stored = db.get_proofs_by_ys(proof_ys).await.unwrap();
        assert!(stored.iter().all(|proof| proof.state == State::Reserved));
        assert!(stored.iter().all(|proof| proof.used_by_operation.is_some()));
    }

    /// A v3 keyset cannot carry spending conditions. The swap must fail
    /// before it reserves the inputs, since nothing would release them.
    #[tokio::test]
    async fn swap_with_conditions_on_v3_keyset_leaves_inputs_unspent() {
        use crate::nuts::{Id, KeySet, Keys, MintSecretKey, SecretKey, SpendingConditions};
        use crate::Amount;

        let keys = Keys::new(
            [1u64, 2, 4]
                .into_iter()
                .map(|amount| {
                    let key = MintSecretKey::generate_bls().expect("OS randomness");
                    (Amount::from(amount), key.public_key())
                })
                .collect(),
        );
        let v3_keyset = KeySet {
            id: Id::v3_from_data(&keys, &CurrencyUnit::Sat, 0),
            unit: CurrencyUnit::Sat,
            active: Some(true),
            keys,
            input_fee_ppk: 0,
            final_expiry: None,
        };
        let mut legacy_keyset = test_keyset();
        legacy_keyset.active = Some(false);

        let db = create_test_db().await;
        let mint_url = test_mint_url();
        db.add_mint(mint_url.clone(), None).await.unwrap();

        let mock = Arc::new(MockMintConnector::new());
        mock.set_mint_keys_response(Ok(vec![legacy_keyset, v3_keyset]));
        let wallet = create_test_wallet_with_mock(db.clone(), mock.clone()).await;
        wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();

        let proof = test_proof(test_keyset_id(), 4);
        let info =
            ProofInfo::new(proof.clone(), mint_url, State::Unspent, CurrencyUnit::Sat).unwrap();
        let proof_ys = vec![info.y];
        db.update_proofs(vec![info], vec![]).await.unwrap();

        let conditions = SpendingConditions::new_p2pk(SecretKey::generate().public_key(), None);
        let result = wallet
            .swap(
                Some(Amount::from(2)),
                SplitTarget::default(),
                vec![proof],
                Some(conditions),
                false,
                false,
            )
            .await;

        assert!(
            matches!(result, Err(Error::InvalidSpendConditions(_))),
            "expected InvalidSpendConditions, got: {result:?}"
        );
        assert!(mock.captured_swap_requests().is_empty());

        let stored = db.get_proofs_by_ys(proof_ys).await.unwrap();
        assert!(stored.iter().all(|proof| proof.state == State::Unspent));
        assert!(stored.iter().all(|proof| proof.used_by_operation.is_none()));
    }

    #[tokio::test]
    async fn swap_already_signed_error_keeps_inputs_reserved() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        db.add_mint(mint_url.clone(), None).await.unwrap();

        let mock = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db.clone(), mock.clone()).await;
        wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();

        let proof1 = test_proof(test_keyset_id(), 1);
        let proof2 = test_proof(test_keyset_id(), 2);
        let pi1 = ProofInfo::new(
            proof1.clone(),
            mint_url.clone(),
            State::Unspent,
            CurrencyUnit::Sat,
        )
        .unwrap();
        let pi2 =
            ProofInfo::new(proof2.clone(), mint_url, State::Unspent, CurrencyUnit::Sat).unwrap();
        let proof_ys = vec![pi1.y, pi2.y];
        db.update_proofs(vec![pi1, pi2], vec![]).await.unwrap();

        mock.set_post_swap_response(Err(Error::BlindedMessageAlreadySigned));

        let result = wallet
            .swap(
                None,
                SplitTarget::default(),
                vec![proof1, proof2],
                None,
                false,
                false,
            )
            .await;

        assert!(matches!(result, Err(Error::BlindedMessageAlreadySigned)));
        let stored = db.get_proofs_by_ys(proof_ys).await.unwrap();
        assert!(stored.iter().all(|proof| proof.state == State::Reserved));
        assert!(stored.iter().all(|proof| proof.used_by_operation.is_some()));
    }

    /// When the mint returns InactiveKeyset but the active keyset hasn't
    /// changed, the wallet should NOT retry and return the error immediately.
    #[tokio::test]
    async fn swap_does_not_retry_when_keyset_unchanged() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        db.add_mint(mint_url.clone(), None).await.unwrap();

        let mock = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db.clone(), mock.clone()).await;

        // Prime cache with keyset A as active
        wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();

        // Store proofs in the DB
        let proof1 = test_proof(test_keyset_id(), 1);
        let proof2 = test_proof(test_keyset_id(), 2);
        let pi1 = ProofInfo::new(
            proof1.clone(),
            mint_url.clone(),
            State::Unspent,
            CurrencyUnit::Sat,
        )
        .unwrap();
        let pi2 =
            ProofInfo::new(proof2.clone(), mint_url, State::Unspent, CurrencyUnit::Sat).unwrap();
        db.update_proofs(vec![pi1, pi2], vec![]).await.unwrap();

        // Don't rotate keysets — mock still returns keyset A as active
        mock.push_post_swap_response(Err(Error::InactiveKeyset));

        let result = wallet
            .swap(
                None,
                SplitTarget::default(),
                vec![proof1, proof2],
                None,
                false,
                false,
            )
            .await;

        assert!(
            matches!(result, Err(Error::InactiveKeyset)),
            "expected InactiveKeyset without rotation, got: {result:?}"
        );

        let requests = mock.captured_swap_requests();
        assert_eq!(
            requests.len(),
            1,
            "post_swap should be called only once (no retry)"
        );
    }

    #[tokio::test]
    async fn swap_insufficient_funds_on_fee_charging_mint_leaves_proofs_unspent() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        db.add_mint(mint_url.clone(), None).await.unwrap();

        let mock = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db.clone(), mock.clone()).await;
        wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();

        // Default test keyset charges 101 ppk (1 sat input fee for 1 proof).
        // Swapping the full 16 sat balance leaves nothing for the input fee.
        let proof = test_proof(test_keyset_id(), 16);
        let proof_info =
            ProofInfo::new(proof.clone(), mint_url, State::Unspent, CurrencyUnit::Sat).unwrap();
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let result = wallet
            .swap(
                Some(crate::Amount::from(16)),
                SplitTarget::default(),
                vec![proof],
                None,
                false,
                false,
            )
            .await;

        assert!(
            matches!(result, Err(Error::InsufficientFunds)),
            "expected InsufficientFunds, got: {result:?}"
        );
        assert!(mock.captured_swap_requests().is_empty());

        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert!(report.is_empty());

        let stored = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Unspent);
        assert_eq!(stored[0].used_by_operation, None);
        assert_eq!(
            wallet.total_balance().await.unwrap(),
            crate::Amount::from(16)
        );
        assert!(db.get_incomplete_sagas().await.unwrap().is_empty());
        assert_eq!(
            db.increment_keyset_counter(&test_keyset_id(), 0)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn swap_p2bk_without_p2pk_leaves_proofs_unspent() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        db.add_mint(mint_url.clone(), None).await.unwrap();

        let mock = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db.clone(), mock.clone()).await;
        wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();

        let proof = test_proof(test_keyset_id(), 16);
        let proof_info =
            ProofInfo::new(proof.clone(), mint_url, State::Unspent, CurrencyUnit::Sat).unwrap();
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        // P2BK with HTLC conditions fails during swap planning before any DB writes.
        let htlc_conditions =
            crate::nuts::SpendingConditions::new_htlc("00".repeat(32), None).unwrap();

        let result = wallet
            .swap(
                Some(crate::Amount::from(8)),
                SplitTarget::default(),
                vec![proof],
                Some(htlc_conditions),
                false,
                true,
            )
            .await;

        assert!(
            matches!(result, Err(Error::Custom(ref msg)) if msg.contains("P2BK requires P2PK conditions")),
            "expected P2BK error, got: {result:?}"
        );
        assert!(mock.captured_swap_requests().is_empty());

        let stored = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Unspent);
        assert_eq!(stored[0].used_by_operation, None);
        assert_eq!(
            wallet.total_balance().await.unwrap(),
            crate::Amount::from(16)
        );
        assert!(db.get_incomplete_sagas().await.unwrap().is_empty());
        assert_eq!(
            db.increment_keyset_counter(&test_keyset_id(), 0)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn swap_split_target_none_excludes_swapped_inputs_from_state_refill() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        db.add_mint(mint_url.clone(), None).await.unwrap();

        let mock = Arc::new(MockMintConnector::new());
        mock.enable_mint_signing();
        let mut keyset = test_keyset();
        keyset.input_fee_ppk = 0;
        let keyset_id = keyset.id;
        mock.set_active_keyset(keyset);

        let wallet = create_test_wallet_with_mock(db.clone(), mock.clone()).await;
        wallet.keysets(KeysetLoadPolicy::Refresh).await.unwrap();

        // Hold exactly target_proof_count (3) proofs of 1 and 2 sat (total 9 sat).
        let input_proofs: Vec<_> = [1, 1, 1, 2, 2, 2]
            .into_iter()
            .map(|amt| test_proof(keyset_id, amt))
            .collect();
        let proof_infos: Vec<_> = input_proofs
            .iter()
            .map(|p| {
                ProofInfo::new(
                    p.clone(),
                    mint_url.clone(),
                    State::Unspent,
                    CurrencyUnit::Sat,
                )
                .unwrap()
            })
            .collect();
        db.update_proofs(proof_infos, vec![]).await.unwrap();

        // Swapping all of them with SplitTarget::None must see them as already
        // reserved and refill 1-sat and 2-sat denominations rather than seeing
        // 3 unspent of each and collapsing to [1, 8].
        let result = wallet
            .swap(None, SplitTarget::None, input_proofs, None, false, false)
            .await
            .unwrap();
        assert!(result.is_none());

        let requests = mock.captured_swap_requests();
        assert_eq!(requests.len(), 1);
        let mut output_amounts: Vec<u64> = requests[0]
            .outputs()
            .iter()
            .map(|o| u64::from(o.amount))
            .collect();
        output_amounts.sort_unstable();
        assert_eq!(output_amounts, vec![1, 1, 1, 2, 2, 2]);
    }
}
