use std::collections::HashSet;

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

/// What a compensation attempt found, so the caller can tell a rollback that
/// happened from one that was never needed and from one that must not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompensationOutcome {
    /// The setup state is gone and these inputs are spendable again.
    RolledBack {
        /// Inputs this attempt returned to the spendable set, which is what the
        /// caller publishes and what a test asserts on.
        released_ys: Vec<PublicKey>,
    },
    /// This operation owns none of its inputs any more, so it was already
    /// compensated or a newer operation reserved the same artifacts.
    NothingToRemove,
    /// The swap finalized, so the inputs are spent and every output is signed.
    AlreadyFinalized,
    /// The inputs are spent but the outputs are not all signed, which no
    /// rollback can repair.
    InconsistentFinalization,
}

impl CompensationOutcome {
    /// Whether the saga record may go, which is false only while it is the one
    /// record of a state a person still has to repair.
    pub fn may_delete_saga(&self) -> bool {
        !matches!(self, Self::InconsistentFinalization)
    }
}

/// Compensation action to remove swap setup (both proofs and blinded messages).
///
/// This compensation is used when blind signing fails or finalization fails after
/// the setup transaction has committed. It removes:
/// - Output blinded messages (identified by blinded_secrets)
/// - Input proofs (identified by input_ys)
///
/// It runs in two transactions. The first one restores the database to its
/// pre-swap state and publishes the inputs as unspent again; the second one
/// deletes the saga record, because a backend that aborts a transaction on its
/// first failed statement would otherwise discard the input release with a
/// refused deletion.
pub struct RemoveSwapSetup {
    /// Blinded secrets (B values) from the output blinded messages
    pub blinded_secrets: Vec<PublicKey>,
    /// Y values (public keys) from the input proofs
    pub input_ys: Vec<PublicKey>,
    /// Operation ID (saga ID) to delete
    pub operation_id: Uuid,
}

impl RemoveSwapSetup {
    /// Removes the swap setup in one transaction, after proving in that same
    /// transaction that the swap did not finalize and that these inputs are
    /// still this operation's.
    ///
    /// Finalization locks blinded-signature rows before proof rows, so the
    /// removal takes them in that same order. An unsigned-output filter keeps
    /// the earlier deletion harmless on a swap that finalized, and the state
    /// check still reads the proof rows under their lock.
    ///
    /// # Errors
    ///
    /// Reports the inputs of one operation holding more than one state, which
    /// no forward path produces.
    #[instrument(skip_all)]
    pub async fn compensate(
        &self,
        db: &DynMintDatabase,
        pubsub: &PubSubManager,
    ) -> Result<CompensationOutcome, Error> {
        let mut tx = db.begin_transaction().await?;

        let owned: HashSet<PublicKey> = tx
            .get_proof_ys_by_operation_id(&self.operation_id)
            .await?
            .into_iter()
            .collect();
        let owned_ys: Vec<PublicKey> = self
            .input_ys
            .iter()
            .copied()
            .filter(|y| owned.contains(y))
            .collect();

        if owned_ys.len() != self.input_ys.len() {
            tracing::warn!(
                "Compensation for swap {} leaves {} of {} inputs alone, because this operation no longer owns them",
                self.operation_id,
                self.input_ys.len() - owned_ys.len(),
                self.input_ys.len()
            );
        }

        if owned_ys.is_empty() {
            tx.rollback().await?;
            return Ok(CompensationOutcome::NothingToRemove);
        }

        if !self.blinded_secrets.is_empty() {
            tx.delete_blinded_messages(&self.blinded_secrets).await?;
        }

        let state = tx.get_proofs(&owned_ys).await?.state;

        if state == State::Spent {
            let signatures = tx.get_blind_signatures(&self.blinded_secrets).await?;
            let finalized =
                !self.blinded_secrets.is_empty() && signatures.iter().all(Option::is_some);
            tx.rollback().await?;

            return Ok(match finalized {
                true => CompensationOutcome::AlreadyFinalized,
                false => CompensationOutcome::InconsistentFinalization,
            });
        }

        tracing::info!(
            "Compensation: Removing swap setup ({} blinded messages, {} proofs, saga {})",
            self.blinded_secrets.len(),
            owned_ys.len(),
            self.operation_id
        );

        tx.remove_proofs(&owned_ys, None).await?;

        tx.commit().await?;

        pubsub.proof_states(owned_ys.iter().map(|y| (*y, State::Unspent)));

        Ok(CompensationOutcome::RolledBack {
            released_ys: owned_ys,
        })
    }

    /// Deletes the saga record in a transaction of its own, which is what lets a
    /// refused deletion leave the rollback of [`Self::compensate`] in place.
    #[instrument(skip_all)]
    pub async fn cleanup(&self, db: &DynMintDatabase) -> Result<(), Error> {
        let mut tx = db.begin_transaction().await?;
        tx.delete_saga(&self.operation_id).await?;
        tx.commit().await?;
        Ok(())
    }
}

#[async_trait]
impl CompensatingAction for RemoveSwapSetup {
    #[instrument(skip_all)]
    async fn execute(&self, db: &DynMintDatabase, pubsub: &PubSubManager) -> Result<(), Error> {
        let outcome = self.compensate(db, pubsub).await?;

        if outcome.may_delete_saga() {
            if let Err(err) = self.cleanup(db).await {
                tracing::warn!(
                    "Swap {} rolled back, and startup recovery removes the saga record it kept: {}",
                    self.operation_id,
                    err
                );
            }
        }

        match outcome {
            CompensationOutcome::InconsistentFinalization => {
                tracing::error!(
                    "Swap {} has spent inputs but missing output signatures; refusing to roll it back, manual intervention required",
                    self.operation_id
                );
                Err(Error::Custom(format!(
                    "swap {} has spent inputs but missing output signatures",
                    self.operation_id
                )))
            }
            _ => Ok(()),
        }
    }

    fn name(&self) -> &'static str {
        "RemoveSwapSetup"
    }
}
