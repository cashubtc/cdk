use async_trait::async_trait;
use cdk_common::database::DynMintDatabase;
use cdk_common::{Error, PublicKey, State};
use tracing::instrument;
use uuid::Uuid;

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
/// as unspent again. The saga state record goes in a second transaction, via
/// [`Self::delete_released_saga`].
pub struct RemoveSwapSetup {
    /// Blinded secrets (B values) from the output blinded messages
    pub blinded_secrets: Vec<PublicKey>,
    /// Y values (public keys) from the input proofs
    pub input_ys: Vec<PublicKey>,
    /// Operation ID (saga ID) to delete
    pub operation_id: Uuid,
}

impl RemoveSwapSetup {
    /// Removes the saga record after the release of its proofs and blinded
    /// messages committed, so that a refused deletion cannot take that release
    /// down with it. The swap is rolled back either way, and startup recovery
    /// reads the record and deletes it again, so a failure is only a warning.
    async fn delete_released_saga(&self, db: &DynMintDatabase) {
        let mut tx = match db.begin_transaction().await {
            Ok(tx) => tx,
            Err(err) => {
                tracing::warn!(
                    "Failed to open the deletion of saga {} during compensation: {}",
                    self.operation_id,
                    err
                );
                return;
            }
        };

        if let Err(err) = tx.delete_saga(&self.operation_id).await {
            tracing::warn!(
                "Failed to delete saga {} during compensation: {}",
                self.operation_id,
                err
            );
            if let Err(rollback_err) = tx.rollback().await {
                tracing::debug!(
                    "Failed to roll back the deletion of saga {}: {}",
                    self.operation_id,
                    rollback_err
                );
            }
            return;
        }

        if let Err(err) = tx.commit().await {
            tracing::warn!(
                "Failed to commit the deletion of saga {} during compensation: {}",
                self.operation_id,
                err
            );
        }
    }
}

#[async_trait]
impl CompensatingAction for RemoveSwapSetup {
    #[instrument(skip_all)]
    async fn execute(&self, db: &DynMintDatabase, pubsub: &PubSubManager) -> Result<(), Error> {
        if !self.blinded_secrets.is_empty() || !self.input_ys.is_empty() {
            tracing::info!(
                "Compensation: Removing swap setup ({} blinded messages, {} proofs, saga {})",
                self.blinded_secrets.len(),
                self.input_ys.len(),
                self.operation_id
            );

            let mut tx = db.begin_transaction().await?;

            // Remove blinded messages (outputs)
            if !self.blinded_secrets.is_empty() {
                tx.delete_blinded_messages(&self.blinded_secrets).await?;
            }

            // Remove proofs (inputs)
            if !self.input_ys.is_empty() {
                tx.remove_proofs(&self.input_ys, None).await?;
            }

            tx.commit().await?;

            // Setup published the inputs as pending; tell subscribers they are
            // spendable again now that the swap is rolled back
            pubsub.proof_states(self.input_ys.iter().map(|y| (*y, State::Unspent)));
        }

        self.delete_released_saga(db).await;

        Ok(())
    }

    fn name(&self) -> &'static str {
        "RemoveSwapSetup"
    }
}
