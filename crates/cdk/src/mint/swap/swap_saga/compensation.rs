use async_trait::async_trait;
use cdk_common::database::{DynMintDatabase, DynMintTransaction};
use cdk_common::{Error, PublicKey, State};
use tracing::instrument;
use uuid::Uuid;

use super::SWAP_RECOVERY_LEASE;
use crate::mint::subscription::PubSubManager;

#[async_trait]
pub trait CompensatingAction: Send + Sync {
    async fn execute(&self, db: &DynMintDatabase, pubsub: &PubSubManager) -> Result<(), Error>;
    fn name(&self) -> &'static str;
}

/// Compensation action to remove swap setup (both proofs and blinded messages).
///
/// This compensation is used when blind signing fails or finalization fails after
/// the setup transaction has committed. It removes:
/// - Output blinded messages (identified by blinded_secrets)
/// - Input proofs (identified by input_ys)
///
/// This restores the database to its pre-swap state and publishes the inputs
/// as unspent again. The saga state record goes in the same transaction, so a
/// setup that is gone can no longer be finalized.
pub struct RemoveSwapSetup {
    /// Blinded secrets (B values) from the output blinded messages
    pub blinded_secrets: Vec<PublicKey>,
    /// Y values (public keys) from the input proofs
    pub input_ys: Vec<PublicKey>,
    /// Operation ID (saga ID) to delete
    pub operation_id: Uuid,
}

impl RemoveSwapSetup {
    /// Rolls back a swap its owner left behind.
    ///
    /// Returns `Ok(false)` if there is nothing to do: the saga is gone, or its
    /// owner still holds the recovery lease.
    pub(in crate::mint) async fn recover(
        &self,
        db: &DynMintDatabase,
        pubsub: &PubSubManager,
    ) -> Result<bool, Error> {
        self.remove(db, pubsub, true).await
    }

    #[instrument(skip_all)]
    async fn remove(
        &self,
        db: &DynMintDatabase,
        pubsub: &PubSubManager,
        recovering: bool,
    ) -> Result<bool, Error> {
        let Some(mut tx) = self.begin(db, recovering).await? else {
            return Ok(false);
        };

        tracing::info!(
            "Compensation: Removing swap setup ({} blinded messages, {} proofs, saga {})",
            self.blinded_secrets.len(),
            self.input_ys.len(),
            self.operation_id
        );

        let mut released = self.release(&mut tx).await?;
        match tx.delete_saga(&self.operation_id).await {
            Ok(()) => tx.commit().await?,
            // The owner of a shared swap may only be slow, and a missing saga
            // is what stops it from finalizing. Without the deletion the
            // setup has to stay for the next pass.
            Err(err) if recovering && db.uses_swap_recovery_leases() => {
                tx.rollback().await?;
                return Err(err.into());
            }
            // Otherwise nobody finalizes this swap anymore, and a refused
            // deletion must not keep its inputs pending. A backend may have
            // aborted the whole transaction, so the release runs again on its
            // own. Recovery reads the record and deletes it later.
            Err(err) => {
                tracing::warn!(
                    "Failed to delete saga {} during compensation: {}",
                    self.operation_id,
                    err
                );
                tx.rollback().await?;
                let Some(mut tx) = self.begin(db, recovering).await? else {
                    return Ok(false);
                };
                released = self.release(&mut tx).await?;
                tx.commit().await?;
            }
        }

        // Setup published the inputs as pending; tell subscribers they are
        // spendable again now that the swap is rolled back
        pubsub.proof_states(released.into_iter().map(|y| (y, State::Unspent)));

        Ok(true)
    }

    /// Opens a transaction that holds the saga, unless it is gone or, while
    /// recovering, still leased by its owner.
    async fn begin(
        &self,
        db: &DynMintDatabase,
        recovering: bool,
    ) -> Result<Option<DynMintTransaction>, Error> {
        let mut tx = db.begin_transaction().await?;
        let Some(saga) = tx.get_saga_for_update(&self.operation_id).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        if recovering
            && db.uses_swap_recovery_leases()
            && tx.melt_lease_time().await?
                < saga
                    .updated_at
                    .saturating_add(SWAP_RECOVERY_LEASE.as_secs())
        {
            tx.rollback().await?;
            return Ok(None);
        }
        Ok(Some(tx))
    }

    /// Removes the outputs and the inputs of the swap, and returns the inputs
    /// it released.
    ///
    /// A saga can outlive its setup when its deletion was refused. A retry of
    /// the swap may have reserved the same inputs and outputs by then, so this
    /// touches nothing unless the operation still owns its inputs.
    async fn release(&self, tx: &mut DynMintTransaction) -> Result<Vec<PublicKey>, Error> {
        let owned = tx.get_proof_ys_by_operation_id(&self.operation_id).await?;
        if owned.is_empty() {
            return Ok(owned);
        }
        if !self.blinded_secrets.is_empty() {
            tx.delete_blinded_messages(&self.blinded_secrets).await?;
        }
        tx.remove_proofs(&owned, None).await?;
        Ok(owned)
    }
}

#[async_trait]
impl CompensatingAction for RemoveSwapSetup {
    async fn execute(&self, db: &DynMintDatabase, pubsub: &PubSubManager) -> Result<(), Error> {
        self.remove(db, pubsub, false).await?;
        Ok(())
    }

    fn name(&self) -> &'static str {
        "RemoveSwapSetup"
    }
}
