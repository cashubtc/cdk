//! Wallet Saga Pattern Implementation
//!
//! This module provides the type state pattern infrastructure for wallet operations.
//! It mirrors the mint's saga pattern to ensure consistency across the codebase.
//!
//! # Type State Pattern
//!
//! The type state pattern uses Rust's type system to enforce valid state transitions
//! at compile-time. Each operation state is a distinct type, and operations are only
//! available on the appropriate type.
//!
//! # Compensation Pattern
//!
//! When a saga step fails, compensating actions are executed in reverse order (LIFO)
//! to undo all completed steps and restore the database to its pre-saga state.

use std::collections::VecDeque;
use std::sync::Arc;

use async_trait::async_trait;
use cdk_common::database::{self, WalletDatabase};
use cdk_common::wallet::{MeltSagaState, SendSagaState, WalletSagaState};
use tracing::instrument;
use uuid::Uuid;

use crate::nuts::PublicKey;
use crate::wallet::Wallet;
use crate::Error;

#[cfg(test)]
mod reservation_tests;

/// Trait for compensating actions in the saga pattern.
/// Actions are executed in reverse order (LIFO) during rollback.
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
pub(crate) trait CompensatingAction: Send + Sync {
    /// Execute the compensating action
    async fn execute(&self) -> Result<(), Error>;

    /// Get the name of this compensating action for logging
    fn name(&self) -> &'static str;
}

/// Queue of compensating actions for saga rollback.
pub(crate) type Compensations = VecDeque<Box<dyn CompensatingAction>>;

/// Create a new empty compensations queue
pub(crate) fn new_compensations() -> Compensations {
    VecDeque::new()
}

/// Execute all compensating actions in LIFO order.
/// Errors are logged but execution continues.
pub(crate) async fn execute_compensations(compensations: &mut Compensations) -> Result<(), Error> {
    if compensations.is_empty() {
        return Ok(());
    }

    tracing::warn!("Running {} compensating actions", compensations.len());

    while let Some(compensation) = compensations.pop_front() {
        tracing::debug!("Running compensation: {}", compensation.name());
        if let Err(e) = compensation.execute().await {
            tracing::error!(
                "Compensation {} failed: {}. Continuing...",
                compensation.name(),
                e
            );
        }
    }

    Ok(())
}

/// Clear all compensating actions from the queue.
pub(crate) async fn clear_compensations(compensations: &mut Compensations) {
    compensations.clear();
}

/// Add a compensating action to the front of the queue (LIFO order).
pub(crate) async fn add_compensation(
    compensations: &mut Compensations,
    action: Box<dyn CompensatingAction>,
) {
    compensations.push_front(action);
}

// Shared Compensation Actions

/// Reverts proof reservation on saga failure.
/// Sets proofs back to Unspent and deletes the saga record.
pub(crate) struct RevertProofReservation {
    pub localstore: Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
    pub proof_ys: Vec<PublicKey>,
    pub saga_id: uuid::Uuid,
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl CompensatingAction for RevertProofReservation {
    #[instrument(skip_all)]
    async fn execute(&self) -> Result<(), Error> {
        tracing::info!(
            "Compensation: Reverting {} proofs from Reserved to Unspent",
            self.proof_ys.len()
        );

        // A missing saga means this compensation is stale or was already
        // completed. Never mutate proofs from a stale in-memory action.
        if self
            .localstore
            .get_saga(&self.saga_id)
            .await
            .map_err(Error::Database)?
            .is_none()
        {
            return Ok(());
        }

        // The database performs the ownership and live-state checks in the
        // same write that releases the proofs. This prevents a stale
        // compensation from overwriting a Spent proof or a reservation owned
        // by a newer operation between a read and a write.
        self.localstore
            .release_proofs(&self.saga_id)
            .await
            .map_err(Error::Database)?;

        if let Err(e) = self.localstore.delete_saga(&self.saga_id).await {
            tracing::warn!(
                "Compensation: Failed to delete saga {}: {}. Will be cleaned up on recovery.",
                self.saga_id,
                e
            );
            // Don't fail compensation if saga deletion fails - orphaned saga is harmless
        }

        Ok(())
    }

    fn name(&self) -> &'static str {
        "RevertProofReservation"
    }
}

impl Wallet {
    /// Whether `operation_id` is one of this wallet's prepared sends or melts
    /// that nothing has claimed.
    ///
    /// A confirm that fails before it claims the operation leaves the saga
    /// here, where a cancel can still release the inputs. Every other answer
    /// means a confirm in flight, a finished operation, or one that only
    /// recovery can settle.
    pub async fn operation_is_prepared(&self, operation_id: &Uuid) -> Result<bool, Error> {
        let Some(saga) = self.localstore.get_saga(operation_id).await? else {
            return Ok(false);
        };

        if saga.mint_url != self.mint_url || saga.unit != self.unit {
            return Ok(false);
        }

        Ok(matches!(
            saga.state,
            WalletSagaState::Send(SendSagaState::ProofsReserved)
                | WalletSagaState::Melt(MeltSagaState::ProofsReserved)
        ))
    }
}

/// Test utilities shared across wallet saga compensation tests.
#[cfg(test)]
pub mod test_utils {
    use std::str::FromStr;
    use std::sync::Arc;

    use cdk_common::database::WalletDatabase;
    use cdk_common::nuts::{CurrencyUnit, Id, Proof, State};
    use cdk_common::secret::Secret;
    use cdk_common::wallet::ProofInfo;
    use cdk_common::{Amount, SecretKey};

    /// Create an in-memory test database
    pub async fn create_test_db(
    ) -> Arc<dyn WalletDatabase<cdk_common::database::Error> + Send + Sync> {
        Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap())
    }

    /// Create a test keyset ID
    pub fn test_keyset_id() -> Id {
        Id::from_str("00916bbf7ef91a36").unwrap()
    }

    /// Create a test mint URL
    pub fn test_mint_url() -> cdk_common::mint_url::MintUrl {
        cdk_common::mint_url::MintUrl::from_str("https://test-mint.example.com").unwrap()
    }

    /// Create a test proof with the given keyset ID and amount
    pub fn test_proof(keyset_id: Id, amount: u64) -> Proof {
        Proof {
            amount: Amount::from(amount),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key(),
            witness: None,
            dleq: None,
            p2pk_e: None,
        }
    }

    /// Create a test proof info with the given parameters
    pub fn test_proof_info(
        keyset_id: Id,
        amount: u64,
        mint_url: cdk_common::mint_url::MintUrl,
        state: State,
    ) -> ProofInfo {
        let proof = test_proof(keyset_id, amount);
        ProofInfo::new(proof, mint_url, state, CurrencyUnit::Sat).unwrap()
    }

    /// Create a test wallet saga for testing compensations
    pub fn test_simple_saga(
        mint_url: cdk_common::mint_url::MintUrl,
    ) -> cdk_common::wallet::WalletSaga {
        use cdk_common::wallet::{
            OperationData, SwapOperationData, SwapSagaState, WalletSaga, WalletSagaState,
        };
        use cdk_common::Amount;

        WalletSaga::new(
            uuid::Uuid::new_v4(),
            WalletSagaState::Swap(SwapSagaState::ProofsReserved),
            Amount::from(1000),
            mint_url,
            CurrencyUnit::Sat,
            OperationData::Swap(SwapOperationData {
                input_amount: Amount::from(1000),
                output_amount: Amount::from(990),
                counter_start: Some(0),
                counter_end: Some(10),
                blinded_messages: None,
            }),
        )
    }
}

#[cfg(test)]
use crate::nuts::State;

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    // =========================================================================
    // RevertProofReservation Tests
    // =========================================================================

    #[tokio::test]
    async fn test_revert_proof_reservation_is_idempotent() {
        let db = test_utils::create_test_db().await;
        let mint_url = test_utils::test_mint_url();
        let keyset_id = test_utils::test_keyset_id();

        let saga = test_utils::test_simple_saga(mint_url);
        let saga_id = saga.id;
        db.add_saga(saga).await.unwrap();

        let mut proof_info = test_utils::test_proof_info(
            keyset_id,
            100,
            test_utils::test_mint_url(),
            State::Reserved,
        );
        proof_info.used_by_operation = Some(saga_id);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let compensation = RevertProofReservation {
            localstore: db.clone(),
            proof_ys: vec![proof_y],
            saga_id,
        };

        // Execute twice - should succeed both times
        compensation.execute().await.unwrap();
        compensation.execute().await.unwrap();

        // Proof should be Unspent
        let proofs = db
            .get_proofs(None, None, Some(vec![State::Unspent]), None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 1);
    }

    #[tokio::test]
    async fn test_revert_proof_reservation_handles_missing_saga() {
        let db = test_utils::create_test_db().await;
        let mint_url = test_utils::test_mint_url();
        let keyset_id = test_utils::test_keyset_id();

        let mut proof_info =
            test_utils::test_proof_info(keyset_id, 100, mint_url.clone(), State::Reserved);
        // Use a saga_id that doesn't exist
        let saga_id = uuid::Uuid::new_v4();
        proof_info.used_by_operation = Some(saga_id);
        let proof_y = proof_info.y;
        db.update_proofs(vec![proof_info], vec![]).await.unwrap();

        let compensation = RevertProofReservation {
            localstore: db.clone(),
            proof_ys: vec![proof_y],
            saga_id,
        };

        // A stale compensation should no-op without its persisted saga.
        compensation.execute().await.unwrap();

        // Proof should remain reserved.
        let proofs = db
            .get_proofs(None, None, Some(vec![State::Reserved]), None)
            .await
            .unwrap();
        assert_eq!(proofs.len(), 1);
    }

    #[tokio::test]
    async fn test_revert_proof_reservation_only_affects_owning_operation() {
        let db = test_utils::create_test_db().await;
        let mint_url = test_utils::test_mint_url();
        let keyset_id = test_utils::test_keyset_id();

        let saga = test_utils::test_simple_saga(mint_url.clone());
        let saga_id = saga.id;
        db.add_saga(saga).await.unwrap();

        // Create two reserved proofs owned by different operations.
        let mut proof_info_1 =
            test_utils::test_proof_info(keyset_id, 100, mint_url.clone(), State::Reserved);
        proof_info_1.used_by_operation = Some(saga_id);
        let mut proof_info_2 =
            test_utils::test_proof_info(keyset_id, 200, mint_url.clone(), State::Reserved);
        proof_info_2.used_by_operation = Some(uuid::Uuid::new_v4());
        let proof_y_1 = proof_info_1.y;
        let proof_y_2 = proof_info_2.y;
        db.update_proofs(vec![proof_info_1, proof_info_2], vec![])
            .await
            .unwrap();

        let compensation = RevertProofReservation {
            localstore: db.clone(),
            proof_ys: vec![proof_y_1],
            saga_id,
        };
        compensation.execute().await.unwrap();

        // First proof should be Unspent
        let unspent = db
            .get_proofs(None, None, Some(vec![State::Unspent]), None)
            .await
            .unwrap();
        assert_eq!(unspent.len(), 1);
        assert_eq!(unspent[0].y, proof_y_1);

        // Second proof should still be Reserved
        let reserved = db
            .get_proofs(None, None, Some(vec![State::Reserved]), None)
            .await
            .unwrap();
        assert_eq!(reserved.len(), 1);
        assert_eq!(reserved[0].y, proof_y_2);
    }

    /// A mock compensating action for testing that tracks execution order.
    struct MockCompensation {
        name: &'static str,
        execution_order: Arc<std::sync::Mutex<Vec<&'static str>>>,
        should_fail: bool,
    }

    impl MockCompensation {
        fn new(
            name: &'static str,
            execution_order: Arc<std::sync::Mutex<Vec<&'static str>>>,
        ) -> Self {
            Self {
                name,
                execution_order,
                should_fail: false,
            }
        }

        fn failing(
            name: &'static str,
            execution_order: Arc<std::sync::Mutex<Vec<&'static str>>>,
        ) -> Self {
            Self {
                name,
                execution_order,
                should_fail: true,
            }
        }
    }

    #[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
    #[cfg_attr(not(target_arch = "wasm32"), async_trait)]
    impl CompensatingAction for MockCompensation {
        async fn execute(&self) -> Result<(), Error> {
            self.execution_order.lock().unwrap().push(self.name);
            if self.should_fail {
                Err(Error::Custom("Intentional test failure".to_string()))
            } else {
                Ok(())
            }
        }

        fn name(&self) -> &'static str {
            self.name
        }
    }

    #[tokio::test]
    async fn test_compensations_lifo_order() {
        // Test that compensations execute in LIFO (most-recent-first) order
        let mut compensations = new_compensations();
        let execution_order = Arc::new(std::sync::Mutex::new(Vec::new()));

        // Add compensations in order: first, second, third
        add_compensation(
            &mut compensations,
            Box::new(MockCompensation::new("first", execution_order.clone())),
        )
        .await;
        add_compensation(
            &mut compensations,
            Box::new(MockCompensation::new("second", execution_order.clone())),
        )
        .await;
        add_compensation(
            &mut compensations,
            Box::new(MockCompensation::new("third", execution_order.clone())),
        )
        .await;

        // Execute compensations
        execute_compensations(&mut compensations).await.unwrap();

        // Verify LIFO order: third (most recent) should execute first
        let order = execution_order.lock().unwrap();
        assert_eq!(order.as_slice(), &["third", "second", "first"]);
    }

    #[tokio::test]
    async fn test_compensations_continues_on_error() {
        // Test that one failed compensation doesn't stop others from executing
        let mut compensations = new_compensations();
        let execution_order = Arc::new(std::sync::Mutex::new(Vec::new()));

        // Add: first (will succeed), second (will fail), third (will succeed)
        add_compensation(
            &mut compensations,
            Box::new(MockCompensation::new("first", execution_order.clone())),
        )
        .await;
        add_compensation(
            &mut compensations,
            Box::new(MockCompensation::failing(
                "second_fails",
                execution_order.clone(),
            )),
        )
        .await;
        add_compensation(
            &mut compensations,
            Box::new(MockCompensation::new("third", execution_order.clone())),
        )
        .await;

        // Execute compensations - should complete without error even though one failed
        let result = execute_compensations(&mut compensations).await;
        assert!(result.is_ok());

        // All three should have executed despite the middle one failing
        let order = execution_order.lock().unwrap();
        assert_eq!(order.as_slice(), &["third", "second_fails", "first"]);
    }

    #[tokio::test]
    async fn test_compensations_empty_queue() {
        // Test that empty queue operations work correctly
        let mut compensations = new_compensations();

        // Execute on empty queue should succeed
        let result = execute_compensations(&mut compensations).await;
        assert!(result.is_ok());

        // Clear on empty queue should succeed
        clear_compensations(&mut compensations).await;

        // Queue should still be empty
        assert!(compensations.is_empty());
    }

    #[tokio::test]
    async fn test_clear_compensations() {
        // Test that clear_compensations removes all actions
        let mut compensations = new_compensations();
        let execution_order = Arc::new(std::sync::Mutex::new(Vec::new()));

        // Add some compensations
        add_compensation(
            &mut compensations,
            Box::new(MockCompensation::new("first", execution_order.clone())),
        )
        .await;
        add_compensation(
            &mut compensations,
            Box::new(MockCompensation::new("second", execution_order.clone())),
        )
        .await;

        // Verify queue is not empty
        assert!(!compensations.is_empty());

        // Clear the queue
        clear_compensations(&mut compensations).await;

        // Verify queue is now empty
        assert!(compensations.is_empty());

        // Execute should do nothing
        execute_compensations(&mut compensations).await.unwrap();
        assert!(execution_order.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_new_compensations_creates_empty_queue() {
        // Test that new_compensations creates an empty queue
        let compensations = new_compensations();
        assert!(compensations.is_empty());
    }

    // =========================================================================
    // operation_is_prepared Tests
    // =========================================================================

    async fn store_saga(
        db: &Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
        mint_url: cdk_common::mint_url::MintUrl,
        state: WalletSagaState,
    ) -> Uuid {
        let saga = cdk_common::wallet::WalletSaga::new(
            Uuid::new_v4(),
            state,
            crate::Amount::from(32),
            mint_url,
            cdk_common::nuts::CurrencyUnit::Sat,
            cdk_common::wallet::OperationData::Send(cdk_common::wallet::SendOperationData {
                amount: crate::Amount::from(32),
                memo: None,
                counter_start: None,
                counter_end: None,
                token: None,
                proofs: None,
            }),
        );
        let saga_id = saga.id;
        db.add_saga(saga).await.unwrap();
        saga_id
    }

    #[tokio::test]
    async fn test_only_the_prepared_state_reads_as_prepared() {
        let db = test_utils::create_test_db().await;
        let wallet = crate::wallet::test_utils::create_test_wallet(db.clone()).await;

        let cases = [
            (WalletSagaState::Send(SendSagaState::ProofsReserved), true),
            (WalletSagaState::Send(SendSagaState::Confirming), false),
            (WalletSagaState::Send(SendSagaState::TokenCreated), false),
            (WalletSagaState::Send(SendSagaState::RollingBack), false),
            (WalletSagaState::Melt(MeltSagaState::ProofsReserved), true),
            (WalletSagaState::Melt(MeltSagaState::Confirming), false),
            (WalletSagaState::Melt(MeltSagaState::MeltRequested), false),
            (WalletSagaState::Melt(MeltSagaState::PaymentPending), false),
        ];

        for (state, expected) in cases {
            let saga_id = store_saga(&db, test_utils::test_mint_url(), state).await;

            assert_eq!(
                wallet.operation_is_prepared(&saga_id).await.unwrap(),
                expected,
                "a saga in {} read as prepared: {}",
                state.state_str(),
                !expected
            );
        }
    }

    #[tokio::test]
    async fn test_an_operation_this_wallet_cannot_cancel_is_not_prepared() {
        let db = test_utils::create_test_db().await;
        let wallet = crate::wallet::test_utils::create_test_wallet(db.clone()).await;

        assert!(
            !wallet.operation_is_prepared(&Uuid::new_v4()).await.unwrap(),
            "a saga that is gone leaves nothing to cancel"
        );

        let other_mint = cdk_common::mint_url::MintUrl::from_str("https://other.example.com")
            .expect("a valid mint url");
        let saga_id = store_saga(
            &db,
            other_mint,
            WalletSagaState::Send(SendSagaState::ProofsReserved),
        )
        .await;

        assert!(
            !wallet.operation_is_prepared(&saga_id).await.unwrap(),
            "another mint's operation is not this wallet's to cancel"
        );
    }
}
