//! Swap Saga - Type State Pattern Implementation
//!
//! This module implements the saga pattern for swap operations using the typestate
//! pattern to enforce valid state transitions at compile-time.
//!
//! # State Flow
//!
//! ```text
//! [saga created] ──► ProofsReserved ──► SwapRequested ──► [completed]
//!                         │                   │
//!                         │                   ├─ replay succeeds ───► [completed]
//!                         │                   ├─ proofs spent ──────► [completed] (via /restore)
//!                         │                   ├─ proofs not spent ──► [compensated]
//!                         │                   └─ mint unreachable ──► [skipped]
//!                         │
//!                         └─ recovery ─────────────────────────────► [compensated]
//! ```
//!
//! # States
//!
//! | State | Description |
//! |-------|-------------|
//! | `ProofsReserved` | Saga persisted and input proofs reserved, ready to execute |
//! | `SwapRequested` | Swap request sent to mint, awaiting signatures for new proofs |
//!
//! # Recovery Outcomes
//!
//! | Outcome | Description |
//! |---------|-------------|
//! | `[completed]` | Swap succeeded, new proofs saved to wallet |
//! | `[compensated]` | Swap rolled back, input proofs released back to wallet |
//! | `[skipped]` | Recovery deferred (mint unreachable), will retry on next recovery |

use std::collections::{HashMap, HashSet};

use cdk_common::wallet::{
    KeysetLoadPolicy, OperationData, ProofInfo, SwapOperationData, SwapSagaState, WalletSaga,
    WalletSagaState,
};
use tracing::instrument;
use uuid::Uuid;

use self::state::{Finalized, Initial, Prepared};
use crate::amount::SplitTarget;
use crate::dhke::construct_proofs;
use crate::nuts::nut00::ProofsMethods;
use crate::nuts::{Proofs, PublicKey, SpendingConditions, State};
use crate::wallet::blind_signature::{
    validate_mint_response_signatures, SignatureAmountValidation,
};
use crate::wallet::saga::{
    add_compensation, clear_compensations, execute_compensations, new_compensations, Compensations,
    RevertProofReservation as RevertSwapProofReservation,
};
use crate::wallet::swap::ProofReservation;
use crate::{Amount, Error, Wallet};

pub(crate) mod resume;
pub(crate) mod state;

/// Swap saga using typestate pattern for compile-time state transition safety.
pub(crate) struct SwapSaga<'a, S> {
    /// Wallet reference
    wallet: &'a Wallet,
    /// Compensating actions in LIFO order (most recent first)
    compensations: Compensations,
    /// State-specific data
    state_data: S,
}

impl<'a> SwapSaga<'a, Initial> {
    /// Create a new swap saga in the Initial state.
    pub fn new(wallet: &'a Wallet) -> Self {
        let operation_id = uuid::Uuid::now_v7();

        Self {
            wallet,
            compensations: new_compensations(),
            state_data: Initial {
                operation_id,
                keyset_policy: Default::default(),
                parent_operation_id: None,
            },
        }
    }

    /// Link this swap saga to a parent operation (e.g., a send preparation swap).
    ///
    /// When linked to a parent operation, the swap saga records `parent_operation_id`
    /// in its persisted operation data, tags created send proofs with the parent's
    /// operation ID, and leaves saga row deletion to the parent once the parent
    /// finishes its own state transition.
    pub fn with_parent_operation(mut self, parent_operation_id: Uuid) -> Self {
        self.state_data.parent_operation_id = Some(parent_operation_id);
        self
    }

    /// Operation ID assigned to this swap saga.
    pub fn operation_id(&self) -> Uuid {
        self.state_data.operation_id
    }

    /// Prepare the swap operation.
    ///
    /// Gets the active keyset, calculates fees, validates the swap plan without
    /// writing to the database, persists saga state for crash recovery, reserves
    /// the input proofs, and then allocates the counter range and builds the
    /// swap request.
    ///
    /// # Compensation
    ///
    /// On reservation or swap-creation failure, executes compensations to delete
    /// the persisted saga record and release any proofs owned by this operation.
    /// When `proof_reservation` is [`ProofReservation::Skip`], the swap does
    /// not own the proof reservation and skips both the reservation call and
    /// the corresponding compensation registration.
    #[instrument(skip_all)]
    #[allow(clippy::too_many_arguments)]
    pub async fn prepare(
        mut self,
        amount: Option<Amount>,
        amount_split_target: SplitTarget,
        input_proofs: Proofs,
        spending_conditions: Option<SpendingConditions>,
        use_p2bk: bool,
        include_fees: bool,
        proof_reservation: ProofReservation,
    ) -> Result<SwapSaga<'a, Prepared>, Error> {
        tracing::info!(
            "Preparing swap with operation {}",
            self.state_data.operation_id
        );

        let keyset_policy = self.state_data.keyset_policy;
        let active_keyset_id = self
            .wallet
            .active_keyset_with_policy(keyset_policy)
            .await?
            .id;
        let fee_and_amounts = self
            .wallet
            .get_keyset_fees_and_amounts_by_id_with_policy(active_keyset_id, keyset_policy)
            .await?;

        let fee_breakdown = self.wallet.get_proofs_fee(&input_proofs).await?;
        let input_ys = input_proofs.ys()?;
        let input_amount = input_proofs.total_amount()?;
        let output_amount = input_amount
            .checked_sub(fee_breakdown.total)
            .ok_or(Error::InsufficientFunds)?;

        let plan = self
            .wallet
            .plan_swap(
                active_keyset_id,
                &fee_and_amounts,
                amount,
                amount_split_target,
                &input_proofs,
                spending_conditions.clone(),
                include_fees,
                use_p2bk,
                &fee_breakdown,
            )
            .await?;
        let send_amount = plan.send_amount;

        let mut saga = WalletSaga::new(
            self.state_data.operation_id,
            WalletSagaState::Swap(SwapSagaState::ProofsReserved),
            input_amount,
            self.wallet.mint_url.clone(),
            self.wallet.unit.clone(),
            OperationData::Swap(SwapOperationData {
                input_amount,
                output_amount,
                counter_start: None,
                counter_end: None,
                blinded_messages: None,
                pre_mint_secrets: None,
                send_blinded_secrets: None,
                input_ys: Some(input_ys.clone()),
                parent_operation_id: self.state_data.parent_operation_id,
            }),
        );

        // Persist recovery information before a reservation can commit, even if
        // preparation is cancelled before the database acknowledges the write.
        self.wallet.localstore.add_saga(saga.clone()).await?;

        // Only register compensation and reserve proofs if we own the proof
        // reservation. When called from a parent saga (send, melt, receive)
        // with ProofReservation::Skip, the parent is responsible for its own
        // proof lifecycle management.
        if proof_reservation == ProofReservation::Reserve {
            // Registered before reserving so a refused reservation still
            // deletes the saga row. `release_proofs` only touches proofs owned
            // by this operation, so it cannot release proofs reserved elsewhere.
            add_compensation(
                &mut self.compensations,
                Box::new(RevertSwapProofReservation {
                    localstore: self.wallet.localstore.clone(),
                    proof_ys: input_ys.clone(),
                    saga_id: self.state_data.operation_id,
                }),
            )
            .await;

            if let Err(err) = self
                .wallet
                .localstore
                .reserve_proofs(input_ys.clone(), &self.state_data.operation_id)
                .await
            {
                if let Err(e) = execute_compensations(&mut self.compensations).await {
                    tracing::warn!("Failed to compensate swap prepare: {}", e);
                }
                return Err(err.into());
            }
        }

        let created = match self
            .wallet
            .create_swap(
                active_keyset_id,
                &fee_and_amounts,
                input_proofs,
                plan,
                &fee_breakdown,
            )
            .await
        {
            Ok(created) => created,
            Err(err) => {
                match proof_reservation {
                    ProofReservation::Reserve => {
                        if let Err(e) = execute_compensations(&mut self.compensations).await {
                            tracing::warn!("Failed to compensate swap prepare: {}", e);
                        }
                    }
                    ProofReservation::Skip => {
                        if let Err(e) = self
                            .wallet
                            .localstore
                            .delete_saga(&self.state_data.operation_id)
                            .await
                        {
                            tracing::warn!(
                                "Failed to delete swap saga {}: {}",
                                self.state_data.operation_id,
                                e
                            );
                        }
                    }
                }
                return Err(err);
            }
        };

        if let OperationData::Swap(ref mut data) = saga.data {
            data.counter_start = Some(created.counter_start);
            data.counter_end = Some(created.counter_end);
        }

        Ok(SwapSaga {
            wallet: self.wallet,
            compensations: self.compensations,
            state_data: Prepared {
                operation_id: self.state_data.operation_id,
                send_amount,
                input_ys,
                spending_conditions,
                pre_swap: created.pre_swap,
                proof_reservation,
                parent_operation_id: self.state_data.parent_operation_id,
                persisted_premints: created.persisted_premints,
                send_blinded_secrets: created.send_blinded_secrets,
                saga,
            },
        })
    }
}

impl<'a> SwapSaga<'a, Prepared> {
    /// Execute the swap operation.
    ///
    /// Updates saga state for recovery (persisting any non-deterministic
    /// pre-mint secrets and send-output markers before contacting the mint),
    /// posts swap to mint, constructs new proofs from response, updates
    /// database, and deletes the saga record unless owned by a parent saga.
    #[instrument(skip_all)]
    pub async fn execute(mut self) -> Result<SwapSaga<'a, Finalized>, Error> {
        tracing::info!(
            "Executing swap for operation {}",
            self.state_data.operation_id
        );

        let mint_url = &self.wallet.mint_url;
        let unit = &self.wallet.unit;
        let operation_id = self.state_data.operation_id;

        let mut saga = self.state_data.saga.clone();
        let (counter_start, counter_end) = match &saga.data {
            OperationData::Swap(data) => (data.counter_start, data.counter_end),
            _ => (None, None),
        };
        saga.update_state(WalletSagaState::Swap(SwapSagaState::SwapRequested));
        if let OperationData::Swap(ref mut data) = saga.data {
            data.blinded_messages = Some(self.state_data.pre_swap.swap_request.outputs().clone());
            data.pre_mint_secrets = (!self.state_data.persisted_premints.is_empty())
                .then(|| self.state_data.persisted_premints.clone());
            data.send_blinded_secrets = (!self.state_data.send_blinded_secrets.is_empty())
                .then(|| self.state_data.send_blinded_secrets.clone());
        }

        if !self.wallet.localstore.update_saga(saga).await? {
            return Err(Error::ConcurrentUpdate);
        }

        let swap_response = match self
            .wallet
            .client
            .post_swap(self.state_data.pre_swap.swap_request.clone())
            .await
        {
            Ok(response) => response,
            Err(err) => {
                if err.is_definitive_failure() {
                    tracing::error!("Failed to post swap request (definitive): {}", err);
                    match self.state_data.proof_reservation {
                        ProofReservation::Reserve => {
                            execute_compensations(&mut self.compensations).await?;
                        }
                        ProofReservation::Skip => {
                            if let Err(e) = self.wallet.localstore.delete_saga(&operation_id).await
                            {
                                tracing::warn!(
                                    "Failed to delete failed child swap saga {}: {}",
                                    operation_id,
                                    e
                                );
                            }
                        }
                    }
                } else {
                    tracing::warn!("Failed to post swap request (ambiguous): {}.", err,);
                }
                return Err(err);
            }
        };

        let active_keyset_id = self.state_data.pre_swap.pre_mint_secrets.keyset_id;
        let active_keys = self
            .wallet
            .keyset_keys_with_policy(active_keyset_id, KeysetLoadPolicy::default())
            .await?;

        validate_mint_response_signatures(
            self.wallet,
            &swap_response.signatures,
            self.state_data.pre_swap.swap_request.outputs().iter(),
            SignatureAmountValidation::Exact,
        )
        .await?;

        let post_swap_proofs = construct_proofs(
            swap_response.signatures,
            self.state_data.pre_swap.pre_mint_secrets.rs(),
            self.state_data.pre_swap.pre_mint_secrets.secrets(),
            &active_keys,
        )?;

        let p2pk_e_by_blinded_secret: HashMap<PublicKey, PublicKey> = self
            .state_data
            .persisted_premints
            .iter()
            .filter_map(|entry| {
                entry
                    .p2pk_e
                    .map(|pk| (entry.pre_mint.blinded_message.blinded_secret, pk))
            })
            .collect();

        let send_blinded_set: HashSet<PublicKey> = self
            .state_data
            .send_blinded_secrets
            .iter()
            .copied()
            .collect();

        let mut added_proofs = Vec::new();
        let mut send_proofs_vec = Proofs::new();

        for (mut proof, premint) in post_swap_proofs
            .into_iter()
            .zip(self.state_data.pre_swap.pre_mint_secrets.secrets.iter())
        {
            let blinded_secret = premint.blinded_message.blinded_secret;
            if let Some(ephemeral_pk) = p2pk_e_by_blinded_secret.get(&blinded_secret) {
                proof.p2pk_e = Some(*ephemeral_pk);
            }

            let is_send =
                self.state_data.send_amount.is_some() && send_blinded_set.contains(&blinded_secret);
            let mut proof_info = if is_send {
                send_proofs_vec.push(proof.clone());
                let mut info =
                    ProofInfo::new(proof, mint_url.clone(), State::Reserved, unit.clone())?;
                info.used_by_operation = self.state_data.parent_operation_id;
                info
            } else {
                ProofInfo::new(proof, mint_url.clone(), State::Unspent, unit.clone())?
            };
            proof_info.derivation_index = premint.derivation_index;
            added_proofs.push(proof_info);
        }

        let send_proofs = self.state_data.send_amount.map(|_| send_proofs_vec);

        if self.state_data.parent_operation_id.is_some() {
            let mut spent_inputs = self
                .wallet
                .localstore
                .get_proofs_by_ys(self.state_data.input_ys.clone())
                .await?;
            for input in &mut spent_inputs {
                input.state = State::Spent;
                input.used_by_operation = None;
            }
            added_proofs.extend(spent_inputs);
            self.wallet
                .localstore
                .update_proofs(added_proofs, vec![])
                .await?;
            clear_compensations(&mut self.compensations).await;
        } else {
            // Add new proofs and mark input proofs as Spent (don't delete them)
            self.wallet
                .localstore
                .update_proofs(added_proofs, vec![])
                .await?;
            self.wallet
                .localstore
                .update_proofs_state(self.state_data.input_ys.clone(), State::Spent)
                .await?;

            clear_compensations(&mut self.compensations).await;

            if let Err(e) = self.wallet.localstore.delete_saga(&operation_id).await {
                tracing::warn!(
                    "Failed to delete swap saga {}: {}. Will be cleaned up on recovery.",
                    operation_id,
                    e
                );
            }
        }

        Ok(SwapSaga {
            wallet: self.wallet,
            compensations: self.compensations,
            state_data: Finalized {
                operation_id,
                send_proofs,
                counter_start,
                counter_end,
            },
        })
    }
}

impl<'a> SwapSaga<'a, Finalized> {
    /// Operation ID of this completed swap saga.
    pub fn operation_id(&self) -> Uuid {
        self.state_data.operation_id
    }

    /// Derivation counter start allocated for this swap.
    pub fn counter_start(&self) -> Option<u32> {
        self.state_data.counter_start
    }

    /// Derivation counter end allocated for this swap.
    pub fn counter_end(&self) -> Option<u32> {
        self.state_data.counter_end
    }

    /// Consume the saga and return the send proofs
    pub fn into_send_proofs(self) -> Option<Proofs> {
        self.state_data.send_proofs
    }
}

impl<S: std::fmt::Debug> std::fmt::Debug for SwapSaga<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwapSaga")
            .field("state_data", &self.state_data)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cdk_common::nuts::State;

    use super::SwapSaga;
    use crate::amount::SplitTarget;
    use crate::nuts::nut00::ProofsMethods;
    use crate::nuts::{BlindSignature, Proofs, SecretKey as Nut01SecretKey, SwapResponse};
    use crate::wallet::swap::ProofReservation;
    use crate::wallet::test_utils::{
        create_test_db, create_test_wallet_with_mock, test_keyset_id, test_mint_url,
        test_proof_info, MockMintConnector,
    };
    use crate::{Amount, Error, Wallet};

    #[tokio::test]
    async fn test_prepare_swap_reserves_proofs_for_operation() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let proof_info = test_proof_info(keyset_id, 100, mint_url);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        let saga = SwapSaga::new(&wallet);
        let prepared = saga
            .prepare(
                None,
                SplitTarget::default(),
                wallet.get_unspent_proofs().await.unwrap(),
                None,
                false,
                false,
                ProofReservation::Reserve,
            )
            .await
            .unwrap();

        let reserved = db
            .get_reserved_proofs(&prepared.state_data.operation_id)
            .await
            .unwrap();
        assert_eq!(reserved.len(), 1);
        assert_eq!(reserved[0].y, proof_y);
        assert_eq!(reserved[0].state, State::Reserved);

        let stored = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Reserved);
        assert_eq!(
            stored[0].used_by_operation,
            Some(prepared.state_data.operation_id)
        );
    }

    /// When proofs are already reserved by a parent saga and we call prepare
    /// with `ProofReservation::Reserve` (the default), it should fail with
    /// `ProofNotUnspent` because `reserve_proofs` requires `Unspent` state.
    #[tokio::test]
    async fn test_swap_prepare_fails_on_already_reserved_proofs() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let proof_info = test_proof_info(keyset_id, 100, mint_url);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        // Reserve the proof under a "parent" operation
        let parent_op_id = uuid::Uuid::new_v4();
        db.reserve_proofs(vec![proof_y], &parent_op_id)
            .await
            .unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        // Get the (now reserved) proofs directly from DB for the swap input
        let reserved_proofs: Vec<_> = db
            .get_reserved_proofs(&parent_op_id)
            .await
            .unwrap()
            .into_iter()
            .map(|pi| pi.proof)
            .collect();
        assert_eq!(reserved_proofs.len(), 1);

        let saga = SwapSaga::new(&wallet);
        let result = saga
            .prepare(
                None,
                SplitTarget::default(),
                reserved_proofs,
                None,
                false,
                false,
                ProofReservation::Reserve,
            )
            .await;

        // Should fail because the proofs are already Reserved, not Unspent
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("Proof not in unspent state"),
            "Expected ProofNotUnspent error, got: {}",
            err
        );

        // No incomplete saga should remain, the counter must not advance, and
        // the parent's reservation must be untouched.
        assert!(db.get_incomplete_sagas().await.unwrap().is_empty());
        assert_eq!(db.increment_keyset_counter(&keyset_id, 0).await.unwrap(), 0);
        let stored = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Reserved);
        assert_eq!(stored[0].used_by_operation, Some(parent_op_id));
    }

    /// When proofs are already reserved by a parent saga and we call prepare
    /// with `ProofReservation::Skip`, it should succeed without attempting
    /// to re-reserve the proofs. This is the fix for the double-reservation
    /// bug that caused `ProofNotUnspent` errors in nested swap operations.
    #[tokio::test]
    async fn test_swap_prepare_with_skip_reservation_succeeds_on_reserved_proofs() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();
        let proof_info = test_proof_info(keyset_id, 100, mint_url);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        // Reserve the proof under a "parent" operation
        let parent_op_id = uuid::Uuid::new_v4();
        db.reserve_proofs(vec![proof_y], &parent_op_id)
            .await
            .unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client).await;

        // Get the (now reserved) proofs directly from DB for the swap input
        let reserved_proofs: Vec<_> = db
            .get_reserved_proofs(&parent_op_id)
            .await
            .unwrap()
            .into_iter()
            .map(|pi| pi.proof)
            .collect();
        assert_eq!(reserved_proofs.len(), 1);

        let saga = SwapSaga::new(&wallet);
        let prepared = saga
            .prepare(
                None,
                SplitTarget::default(),
                reserved_proofs,
                None,
                false,
                false,
                ProofReservation::Skip,
            )
            .await
            .unwrap();

        // Proofs should still be reserved under the parent operation, not the swap
        let stored = db.get_proofs_by_ys(vec![proof_y]).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Reserved);
        assert_eq!(
            stored[0].used_by_operation,
            Some(parent_op_id),
            "Proof should still be reserved under the parent operation"
        );

        // The swap saga should NOT have registered any proof reversion
        // compensation (since it doesn't own the reservation)
        assert!(
            prepared.compensations.is_empty(),
            "No compensation should be registered when skipping reservation"
        );
    }

    #[tokio::test]
    async fn test_execute_rejects_signature_with_mismatched_amount() {
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let keyset_id = test_keyset_id();

        let proof_info = test_proof_info(keyset_id, 3, mint_url);
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.reset_default_mint_state();
        let wallet = create_test_wallet_with_mock(db, mock_client.clone()).await;

        let input_proofs = wallet.get_unspent_proofs().await.unwrap();
        let prepared = SwapSaga::new(&wallet)
            .prepare(
                None,
                SplitTarget::Values(vec![Amount::from(2)]),
                input_proofs,
                None,
                false,
                false,
                ProofReservation::Reserve,
            )
            .await
            .expect("prepare swap saga");

        let outputs = prepared.state_data.pre_swap.swap_request.outputs().clone();
        let bad_signatures = outputs
            .iter()
            .map(|blinded_message| BlindSignature {
                amount: Amount::from(1),
                keyset_id: blinded_message.keyset_id,
                c: Nut01SecretKey::generate().public_key(),
                dleq: None,
            })
            .collect();

        mock_client.set_post_swap_response(Ok(SwapResponse {
            signatures: bad_signatures,
        }));

        let result = prepared.execute().await;

        assert!(matches!(result, Err(Error::InvalidMintResponse(_))));
    }

    /// A wallet holding a single 16 sat proof from a mock mint that signs the
    /// requested outputs.
    async fn wallet_with_16_sat_proof(input_fee_ppk: u64) -> (Wallet, Arc<MockMintConnector>) {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.enable_mint_signing();
        let mut keyset = mock_client.keysets.lock().unwrap()[0].clone();
        keyset.input_fee_ppk = input_fee_ppk;
        let keyset_id = keyset.id;
        mock_client.set_active_keyset(keyset);

        let proof_info = test_proof_info(keyset_id, 16, test_mint_url());
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();
        let wallet = create_test_wallet_with_mock(db, mock_client.clone()).await;

        (wallet, mock_client)
    }

    /// Prepare and execute a swap of a single 16 sat proof against a mock mint
    /// that signs the requested outputs, returning the proofs selected to send.
    async fn swap_16_sat_proof(
        amount: u64,
        amount_split_target: SplitTarget,
        input_fee_ppk: u64,
        include_fees: bool,
    ) -> Proofs {
        let (wallet, mock_client) = wallet_with_16_sat_proof(input_fee_ppk).await;

        let input_proofs = wallet.get_unspent_proofs().await.unwrap();
        let prepared = SwapSaga::new(&wallet)
            .prepare(
                Some(Amount::from(amount)),
                amount_split_target,
                input_proofs,
                None,
                false,
                include_fees,
                ProofReservation::Reserve,
            )
            .await
            .expect("prepare swap saga");

        let signatures = {
            let signing_keys = mock_client.mint_signing_keys.lock().unwrap();
            let signing_keys = signing_keys.as_ref().unwrap();
            prepared
                .state_data
                .pre_swap
                .swap_request
                .outputs()
                .iter()
                .map(|output| BlindSignature {
                    amount: output.amount,
                    keyset_id: output.keyset_id,
                    c: crate::dhke::sign_message(
                        &signing_keys[&output.amount],
                        &output.blinded_secret,
                    )
                    .unwrap(),
                    dleq: None,
                })
                .collect()
        };
        mock_client.set_post_swap_response(Ok(SwapResponse { signatures }));

        prepared
            .execute()
            .await
            .expect("execute swap saga")
            .into_send_proofs()
            .expect("swap with an amount returns send proofs")
    }

    #[tokio::test]
    async fn test_swap_with_split_target_sends_requested_amount() {
        let send_proofs =
            swap_16_sat_proof(10, SplitTarget::Value(Amount::from(1)), 0, false).await;

        assert_eq!(send_proofs.total_amount().unwrap(), Amount::from(10));
    }

    #[tokio::test]
    async fn test_swap_with_include_fees_sends_redemption_fee() {
        // 1 sat per input: 10 sat splits into [8, 2], so the receiver needs 2 sat
        // on top of the amount to redeem the send proofs.
        let send_proofs = swap_16_sat_proof(10, SplitTarget::default(), 1000, true).await;

        assert_eq!(send_proofs.total_amount().unwrap(), Amount::from(12));
        assert_eq!(send_proofs.len(), 2);
    }

    #[tokio::test]
    async fn test_prepared_swap_request_is_balanced() {
        // 1 sat per input, a single 16 sat input: the outputs must total 15 sat
        // whether or not the send outputs carry the receiver's redemption fee.
        for (amount, include_fees) in [
            (Some(10), false),
            (Some(10), true),
            (None, false),
            (None, true),
        ] {
            let (wallet, _mock_client) = wallet_with_16_sat_proof(1000).await;
            let input_proofs = wallet.get_unspent_proofs().await.unwrap();
            let prepared = SwapSaga::new(&wallet)
                .prepare(
                    amount.map(Amount::from),
                    SplitTarget::default(),
                    input_proofs,
                    None,
                    false,
                    include_fees,
                    ProofReservation::Reserve,
                )
                .await
                .expect("prepare swap saga");

            let swap_request = &prepared.state_data.pre_swap.swap_request;
            assert_eq!(
                swap_request.input_amount().unwrap(),
                swap_request
                    .output_amount()
                    .unwrap()
                    .checked_add(Amount::from(1))
                    .unwrap(),
                "unbalanced swap for amount {amount:?}, include_fees {include_fees}"
            );
        }
    }

    #[tokio::test]
    async fn test_swap_send_amount_without_amount_is_none() {
        let (wallet, _mock_client) = wallet_with_16_sat_proof(1000).await;
        let active_keyset_id = wallet.active_keyset().await.unwrap().id;
        let fee_and_amounts = wallet
            .get_keyset_fees_and_amounts_by_id(active_keyset_id)
            .await
            .unwrap();

        for include_fees in [false, true] {
            assert_eq!(
                wallet
                    .swap_send_amount(&active_keyset_id, &fee_and_amounts, None, include_fees)
                    .await
                    .unwrap(),
                None
            );
        }
    }
}
