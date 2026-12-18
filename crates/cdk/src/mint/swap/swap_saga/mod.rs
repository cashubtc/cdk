use std::collections::VecDeque;
use std::sync::Arc;

use cdk_common::database::DynMintDatabase;
use cdk_common::mint::{Operation, Saga, SwapSagaState};
use cdk_common::nuts::BlindedMessage;
use cdk_common::{database, DhkePoint, Error, Proofs, QuoteId, State};
use tracing::instrument;

use self::compensation::{CompensatingAction, RemoveSwapSetup};
use self::state::{Initial, SetupComplete, Signed};
use crate::mint::subscription::PubSubManager;
use crate::mint::Admission;
use crate::Mint;

pub mod compensation;
mod state;

#[cfg(test)]
mod tests;

/// Saga pattern implementation for atomic swap operations.
///
/// # Why Use the Saga Pattern?
///
/// The swap operation consists of multiple steps that span database transactions
/// and non-transactional operations (blind signing). We need to ensure atomicity
/// across these heterogeneous steps while maintaining consistency in failure scenarios.
///
/// Traditional ACID transactions cannot span:
/// 1. Multiple database transactions (TX1: setup, TX2: finalize)
/// 2. Non-database operations (blind signing of outputs)
///
/// The saga pattern solves this by:
/// - Breaking the operation into discrete steps with clear state transitions
/// - Recording compensating actions for each forward step
/// - Automatically rolling back via compensations if any step fails
///
/// # Transaction Boundaries
///
/// - **TX1 (setup_swap)**: Atomically verifies balance, adds input proofs (pending),
///   adds output blinded messages, and persists saga state for crash recovery
/// - **Signing (sign_outputs)**: Non-transactional cryptographic operation
/// - **TX2 (finalize)**: Atomically adds signatures to outputs, marks inputs as spent,
///   and deletes saga state (best-effort, will be cleaned up on recovery if this fails)
///
/// Saga state persistence is atomic with swap state changes, ensuring consistency
/// for crash recovery scenarios.
///
/// # Expected Actions
///
/// 1. **setup_swap**: Verifies the swap is balanced, reserves inputs, prepares outputs
///    - Compensation: Removes both inputs and outputs if later steps fail
/// 2. **sign_outputs**: Performs blind signing (no DB changes)
///    - Triggers compensation if signing fails
/// 3. **finalize**: Commits signatures and marks inputs spent
///    - Triggers compensation if finalization fails
///    - Clears compensations on success (swap complete)
///
/// # Failure Handling
///
/// If any step fails after setup_swap, all compensating actions are executed in reverse
/// order to restore the database to its pre-swap state. This ensures no partial swaps
/// leave the system in an inconsistent state.
///
/// # Compensation Order (LIFO)
///
/// Compensations are stored in a VecDeque and executed in LIFO (Last-In-First-Out) order
/// using `push_front` + iteration. This ensures that actions are undone in the reverse
/// order they were performed, which is critical for maintaining data consistency.
///
/// Example: If we perform actions A → B → C in the forward path, compensations must
/// execute as C' → B' → A' to properly reverse the operations without violating
/// any invariants or constraints.
///
/// # Typestate Pattern
///
/// This saga uses the **typestate pattern** to enforce state transitions at compile-time.
/// Each state (Initial, SetupComplete, Signed) is a distinct type, and operations are
/// only available on the appropriate type:
///
/// ```text
/// SwapSaga<Initial>
///   └─> setup_swap() -> SwapSaga<SetupComplete>
///         └─> sign_outputs() -> SwapSaga<Signed>
///               └─> finalize() -> SwapResponse
/// ```
///
/// **Benefits:**
/// - Invalid state transitions (e.g., `finalize()` before `sign_outputs()`) won't compile
/// - State-specific data (e.g., signatures) only exists in the appropriate state type
/// - No runtime state checks or `Option<T>` unwrapping needed
/// - IDE autocomplete only shows valid operations for each state
pub struct SwapSaga<'a, S> {
    mint: &'a super::Mint,
    db: DynMintDatabase,
    pubsub: Arc<PubSubManager>,
    /// Compensating actions in LIFO order (most recent first)
    compensations: VecDeque<Box<dyn CompensatingAction>>,
    /// Operation ID (used for saga tracking, generated upfront)
    operation_id: uuid::Uuid,
    state_data: S,
}

impl<'a> SwapSaga<'a, Initial> {
    pub fn new(mint: &'a super::Mint, db: DynMintDatabase, pubsub: Arc<PubSubManager>) -> Self {
        let operation_id = uuid::Uuid::now_v7();

        Self {
            mint,
            db,
            pubsub,
            compensations: VecDeque::new(),
            operation_id,
            state_data: Initial { operation_id },
        }
    }

    /// Sets up the swap by atomically verifying balance and reserving inputs/outputs.
    ///
    /// This is the first transaction (TX1) in the saga and must complete before blind signing.
    ///
    /// # What This Does
    ///
    /// Within a single database transaction:
    /// 1. Verifies the swap is balanced (input amount >= output amount + fees)
    /// 2. Adds input proofs to the database
    /// 3. Updates input proof states from Unspent to Pending
    /// 4. Adds output blinded messages to the database
    /// 5. Persists saga state for crash recovery (atomic with steps 1-4)
    /// 6. Publishes proof state changes via pubsub
    ///
    /// # Compensation
    ///
    /// Registers a compensation action that will remove both the input proofs and output
    /// blinded messages if any subsequent step (signing or finalization) fails.
    ///
    /// # Errors
    ///
    /// - `TokenPending`: Proofs are already pending or blinded messages are duplicates
    /// - `TokenAlreadySpent`: Proofs have already been spent
    /// - `DuplicateOutputs`: The request contains the same output more than once
    /// - `BlindedMessageAlreadySigned`: Output blinded messages were signed for an earlier request
    /// - `OutputsPending`: Output blinded messages are reserved by a request that has not signed them yet
    #[cfg(test)]
    #[instrument(skip_all)]
    pub async fn setup_swap(
        self,
        input_proofs: &Proofs,
        blinded_messages: &[BlindedMessage],
        quote_id: Option<QuoteId>,
        input_verification: crate::mint::Verification,
    ) -> Result<SwapSaga<'a, SetupComplete>, Error> {
        self.setup_swap_with_digests(
            input_proofs,
            blinded_messages,
            quote_id,
            input_verification,
            &[],
        )
        .await
    }

    /// [`Self::setup_swap`], also recording the input digest each v3 input's
    /// witness signed (NUT-07)
    #[instrument(skip_all)]
    pub async fn setup_swap_with_digests(
        mut self,
        input_proofs: &Proofs,
        blinded_messages: &[BlindedMessage],
        quote_id: Option<QuoteId>,
        input_verification: crate::mint::Verification,
        input_digests: &[(cdk_common::ProofId, [u8; 32])],
    ) -> Result<SwapSaga<'a, SetupComplete>, Error> {
        let output_verification = self.mint.verify_outputs(blinded_messages).map_err(|err| {
            tracing::debug!("Output verification failed: {:?}", err);
            err
        })?;

        let redemption = self
            .mint
            .recovery_admission(
                input_proofs,
                input_verification.ys(),
                input_verification.amount.unit(),
                &input_verification.foreign,
            )
            .await?;
        let fee = input_verification.fees(self.mint, input_proofs)?;

        // Verify balance within the transaction
        let fee_breakdown = self.mint.verify_amounts_balanced(
            &input_verification.amount,
            &output_verification.amount,
            fee,
        )?;

        // Calculate amounts to create Operation
        let total_redeemed = input_verification.amount;
        let ys = redemption.native_ys.clone();
        let total_issued = output_verification.amount;

        // Create Operation with actual amounts now that we know them
        // Convert typed amounts to untyped for Operation::new
        let operation = Operation::new(
            self.state_data.operation_id,
            cdk_common::mint::OperationKind::Swap,
            total_issued.clone().into(),
            total_redeemed.clone().into(),
            fee_breakdown.total,
            None, // complete_at
            None, // payment_method (not applicable for swap)
        );

        #[cfg(not(target_arch = "wasm32"))]
        let authority = self
            .mint
            .check_reserve_authority(total_issued.unit())
            .await?;
        let mut tx = self.db.begin_transaction().await?;
        #[cfg(not(target_arch = "wasm32"))]
        authority.lock(&mut tx).await?;

        if let Err(err) = redemption.reserve(&mut tx, &self.operation_id).await {
            tx.rollback().await?;
            return Err(err);
        }
        let issuers = redemption.issuers();

        // Add native input proofs to the existing ledger.
        if !ys.is_empty() {
            let mut new_proofs = match tx
                .add_proofs(redemption.native, &ys, quote_id.clone(), &operation)
                .await
            {
                Ok(proofs) => proofs,
                Err(err) => {
                    tx.rollback().await?;
                    return Err(match err {
                        database::Error::Duplicate => Error::TokenPending,
                        database::Error::AttemptUpdateSpentProof => Error::TokenAlreadySpent,
                        _ => Error::Database(err),
                    });
                }
            };

            if !input_digests.is_empty() {
                let native_digests = input_proofs
                    .iter()
                    .filter(|proof| {
                        proof.keyset_id.get_version() == cdk_common::KeySetVersion::Version02
                    })
                    .zip(input_digests)
                    .filter(|(proof, _)| !input_verification.foreign.contains_key(&proof.keyset_id))
                    .map(|(_, digest)| *digest)
                    .collect::<Vec<_>>();
                if let Err(err) = tx.add_input_digests(&native_digests).await {
                    tx.rollback().await?;
                    return Err(Error::Database(err));
                }
            }

            if let Err(err) =
                Mint::update_proofs_state(&mut tx, &mut new_proofs, State::Pending).await
            {
                tx.rollback().await?;
                return Err(err);
            }
        }

        // Add output blinded messages
        if let Err(err) = tx
            .add_blinded_messages(quote_id.as_ref(), blinded_messages, &operation)
            .await
        {
            tx.rollback().await?;
            return Err(match err {
                database::Error::Duplicate => Error::BlindedMessageAlreadySigned,
                database::Error::BlindedMessagePending => Error::OutputsPending,
                _ => Error::Database(err),
            });
        }

        // Store data in saga struct (avoid duplication in state enum)
        let blinded_messages_vec = blinded_messages.to_vec();
        let blinded_secrets: Vec<DhkePoint> = blinded_messages_vec
            .iter()
            .map(|bm| bm.blinded_secret)
            .collect();

        // Persist saga state for crash recovery (atomic with TX1)
        let saga = Saga::new_swap(self.operation_id, SwapSagaState::SetupComplete);

        if let Err(err) = tx.add_saga(&saga).await {
            tx.rollback().await?;
            return Err(err.into());
        }

        tx.commit().await?;
        // Publish proof state changes
        self.pubsub
            .proof_states_with_witnesses(&ys, State::Pending)
            .await;
        // Register compensation (uses LIFO via push_front)
        self.compensations.push_front(Box::new(RemoveSwapSetup {
            blinded_secrets: blinded_secrets.clone(),
            input_ys: ys.clone(),
            operation_id: self.operation_id,
        }));

        // Transition to SetupComplete state
        Ok(SwapSaga {
            mint: self.mint,
            db: self.db,
            pubsub: self.pubsub,
            compensations: self.compensations,
            operation_id: self.operation_id,
            state_data: SetupComplete {
                unit: total_issued.unit().clone(),
                blinded_messages: blinded_messages_vec,
                blinded_secrets,
                ys,
                operation,
                fee_breakdown,
                issuers,
            },
        })
    }
}

impl<'a> SwapSaga<'a, SetupComplete> {
    /// Performs blind signing of output blinded messages.
    ///
    /// This is a non-transactional cryptographic operation that happens after `setup_swap`
    /// and before `finalize`. No database changes occur in this step.
    ///
    /// # What This Does
    ///
    /// 1. Retrieves blinded messages from the state data
    /// 2. Calls the mint's blind signing function to generate signatures
    /// 3. Stores signatures and transitions to the Signed state
    ///
    /// # Failure Handling
    ///
    /// If blind signing fails, all registered compensations are executed to roll back
    /// the setup transaction, removing both input proofs and output blinded messages.
    ///
    /// # Errors
    ///
    /// - Propagates any errors from the blind signing operation
    #[instrument(skip_all)]
    pub async fn sign_outputs(self) -> Result<SwapSaga<'a, Signed>, Error> {
        let SetupComplete {
            unit,
            blinded_messages,
            blinded_secrets,
            ys,
            operation,
            fee_breakdown,
            issuers,
        } = self.state_data;
        let mint = self.mint;
        let db = self.db;
        let pubsub = self.pubsub;
        let compensations = self.compensations;
        let operation_id = self.operation_id;

        if let Err(error) = mint.recheck_redemption(&unit, &issuers).await {
            let rollback = SwapSaga {
                mint,
                db,
                pubsub,
                compensations,
                operation_id,
                state_data: Initial { operation_id },
            };
            rollback.compensate_all().await?;
            return Err(error);
        }

        // Inputs are already reserved by `setup_swap`, so wait for the signatory.
        match mint
            .blind_sign(blinded_messages, Admission::Unbounded)
            .await
        {
            Ok(signatures) => {
                // Transition to Signed state
                // Note: We don't update saga state here because the "signed" state
                // is not used by recovery logic - saga state remains "SetupComplete"
                // until the swap is finalized or compensated
                Ok(SwapSaga {
                    mint,
                    db,
                    pubsub,
                    compensations,
                    operation_id,
                    state_data: Signed {
                        unit,
                        blinded_secrets,
                        ys,
                        signatures,
                        operation,
                        fee_breakdown,
                    },
                })
            }
            Err(err) => {
                let rollback_saga = SwapSaga {
                    mint,
                    db,
                    pubsub,
                    compensations,
                    operation_id,
                    state_data: (),
                };
                rollback_saga.compensate_all().await?;
                Err(err)
            }
        }
    }
}

impl SwapSaga<'_, Signed> {
    /// Finalizes the swap by committing signatures and marking inputs as spent.
    ///
    /// This is the second and final transaction (TX2) in the saga and completes the swap.
    ///
    /// # What This Does
    ///
    /// Within a single database transaction:
    /// 1. Adds the blind signatures to the output blinded messages
    /// 2. Updates input proof states from Pending to Spent
    /// 3. Deletes saga state (best-effort, won't fail swap if this fails)
    /// 4. Publishes proof state changes via pubsub
    /// 5. Clears all registered compensations (swap successfully completed)
    ///
    /// # Failure Handling
    ///
    /// If finalization fails, all registered compensations are executed to roll back
    /// the setup transaction, removing both input proofs and output blinded messages.
    /// The signatures are not persisted, so they are lost.
    ///
    /// # Success
    ///
    /// On success, compensations are cleared and the swap is complete. The client
    /// can now use the returned signatures to construct valid proofs. If saga state
    /// deletion fails, a warning is logged but the swap still succeeds (orphaned
    /// saga state will be cleaned up on next recovery).
    ///
    /// # Errors
    ///
    /// - `TokenAlreadySpent`: Input proofs were already spent by another operation
    /// - Propagates any database errors
    #[instrument(skip_all)]
    pub async fn finalize(mut self) -> Result<cdk_common::nuts::SwapResponse, Error> {
        #[cfg(not(target_arch = "wasm32"))]
        let authority = match self
            .mint
            .check_reserve_authority(&self.state_data.unit)
            .await
        {
            Ok(authority) => authority,
            Err(error) => {
                self.compensate_all().await?;
                return Err(error);
            }
        };
        let mut tx = self.db.begin_transaction().await?;
        #[cfg(not(target_arch = "wasm32"))]
        if let Err(error) = authority.lock(&mut tx).await {
            tx.rollback().await?;
            self.compensate_all().await?;
            return Err(error);
        }

        // Add blind signatures to outputs
        // TODO: WE should move the should fail to the db so the there is not this extra rollback.
        // This would allow the error to be from the same place in test and prod
        #[cfg(test)]
        {
            if crate::test_helpers::mint::should_fail_for("ADD_SIGNATURES") {
                tx.rollback().await?;
                self.compensate_all().await?;
                return Err(Error::Database(database::Error::Database(
                    "Test failure: ADD_SIGNATURES".into(),
                )));
            }
        }

        if let Err(err) = tx
            .add_blind_signatures(
                &self.state_data.blinded_secrets,
                &self.state_data.signatures,
                None,
            )
            .await
        {
            tx.rollback().await?;
            self.compensate_all().await?;
            return Err(err.into());
        }

        // Mark input proofs as spent
        // TODO: WE should move the should fail to the db so the there is not this extra rollback.
        // This would allow the error to be from the same place in test and prod
        #[cfg(test)]
        {
            if crate::test_helpers::mint::should_fail_for("UPDATE_PROOFS") {
                tx.rollback().await?;
                self.compensate_all().await?;
                return Err(Error::Database(database::Error::Database(
                    "Test failure: UPDATE_PROOFS".into(),
                )));
            }
        }

        if !self.state_data.ys.is_empty() {
            let mut proofs = match tx.get_proofs(&self.state_data.ys).await {
                Ok(proofs) => proofs,
                Err(err) => {
                    tx.rollback().await?;
                    self.compensate_all().await?;
                    return Err(err.into());
                }
            };

            if let Err(err) = Mint::update_proofs_state(&mut tx, &mut proofs, State::Spent).await {
                tx.rollback().await?;
                self.compensate_all().await?;
                return Err(err);
            }
        }
        tx.complete_redemption(&self.operation_id).await?;

        if let Err(err) = tx
            .add_completed_operation(
                &self.state_data.operation,
                &self.state_data.fee_breakdown.per_keyset,
            )
            .await
        {
            tx.rollback().await?;
            self.compensate_all().await?;
            return Err(err.into());
        }

        // Delete saga - swap completed successfully (best-effort, atomic with TX2)
        // Don't fail the swap if saga deletion fails - orphaned saga will be
        // cleaned up on next recovery
        if let Err(e) = tx.delete_saga(&self.operation_id).await {
            tracing::warn!(
                "Failed to delete saga in finalize (will be cleaned up on recovery): {}",
                e
            );
            // Don't rollback - swap succeeded, orphaned saga is harmless
        }

        tx.commit().await?;
        // Publish proof state changes
        self.pubsub
            .proof_states_with_witnesses(&self.state_data.ys, State::Spent)
            .await;
        // Clear compensations - swap is complete
        self.compensations.clear();

        Ok(cdk_common::nuts::SwapResponse::new(
            self.state_data.signatures,
        ))
    }
}

impl<S> SwapSaga<'_, S> {
    /// Execute all compensating actions and consume the saga.
    ///
    /// This method takes ownership of self to ensure the saga cannot be used
    /// after compensation has been triggered.
    #[instrument(skip_all)]
    async fn compensate_all(self) -> Result<(), Error> {
        let mut compensations = self.compensations;

        if compensations.is_empty() {
            return Ok(());
        }

        tracing::warn!("Running {} compensating actions", compensations.len());

        while let Some(compensation) = compensations.pop_front() {
            tracing::debug!("Running compensation: {}", compensation.name());
            if let Err(e) = compensation.execute(&self.db, &self.pubsub).await {
                tracing::error!(
                    "Compensation {} failed: {}. Continuing...",
                    compensation.name(),
                    e
                );
            }
        }

        Ok(())
    }
}
