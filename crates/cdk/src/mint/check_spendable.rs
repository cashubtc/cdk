use cdk_common::database::{self, DynMintDatabase};
use cdk_common::ProofId;
use tracing::instrument;

use super::{CheckStateRequest, CheckStateResponse, Mint, ProofState, State};
use crate::Error;

/// Whether a proof in `state` exposes its witness and input digest (NUT-07)
///
/// Spent proofs expose their witness. A v3 proof also exposes it, with the
/// input digest it signed, while pending.
pub(crate) fn exposes_witness(y: &ProofId, state: State) -> bool {
    match state {
        State::Spent => true,
        State::Pending => y.is_v3(),
        _ => false,
    }
}

/// Load the NUT-07 state of each proof, with the witness and input digest
/// its state exposes, in a single consistent database query.
///
/// HTTP check-state and subscription backfill both report states loaded here,
/// so they agree and cannot observe torn `(state, witness, input_digest)` rows.
pub(crate) async fn load_proof_states(
    db: &DynMintDatabase,
    ys: &[ProofId],
) -> Result<Vec<ProofState>, database::Error> {
    if ys.is_empty() {
        return Ok(Vec::new());
    }
    let stored = db.get_proof_states_with_witnesses(ys).await?;
    Ok(ys
        .iter()
        .zip(stored)
        .map(|(y, state)| state.unwrap_or_else(|| ProofState::from((*y, State::Unspent))))
        .collect())
}

impl Mint {
    /// Check state
    #[instrument(skip_all)]
    pub async fn check_state(
        &self,
        check_state: &CheckStateRequest,
    ) -> Result<CheckStateResponse, Error> {
        let ys_count = check_state.ys.len();

        // Nothing to look up. The database rejects an empty IN clause, so answer
        // here the same way restore does for an empty request.
        if ys_count == 0 {
            return Ok(CheckStateResponse { states: Vec::new() });
        }

        // Check max inputs limit
        if ys_count > self.max_inputs {
            tracing::warn!(
                "CheckState request exceeds max inputs limit: {} > {}",
                ys_count,
                self.max_inputs
            );
            return Err(Error::MaxInputsExceeded {
                actual: ys_count,
                max: self.max_inputs,
            });
        }

        let proof_states = load_proof_states(&self.localstore, &check_state.ys).await?;

        if check_state.ys.len() != proof_states.len() {
            tracing::error!("Database did not return states for all proofs");
            return Err(Error::UnknownPaymentState);
        }

        Ok(CheckStateResponse {
            states: proof_states,
        })
    }
}

#[cfg(test)]
mod tests {
    use cdk_common::mint::Operation;
    use cdk_common::nuts::{CheckStateRequest, ProofsMethods};
    use cdk_common::{Amount, State};

    use crate::test_helpers::mint::{create_test_mint, mint_test_proofs};
    use crate::Mint;

    async fn check_state_witness_for_proof_state(state: State) -> bool {
        let mint = create_test_mint().await.unwrap();
        let mut proofs = mint_test_proofs(&mint, Amount::from(100)).await.unwrap();

        for proof in proofs.iter_mut() {
            proof.add_preimage("deadbeefdeadbeefdeadbeefdeadbeef".to_string());
        }

        let ys = proofs.ys().unwrap();
        let db = mint.localstore();

        {
            let mut tx = db.begin_transaction().await.unwrap();
            tx.add_proofs(
                proofs,
                &ys,
                None,
                &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }

        match state {
            State::Unspent => {}
            State::Pending => {
                let mut tx = db.begin_transaction().await.unwrap();
                let mut acquired = tx.get_proofs(&ys).await.unwrap();
                Mint::update_proofs_state(&mut tx, &mut acquired, State::Pending)
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
            }
            State::Spent => {
                let mut tx = db.begin_transaction().await.unwrap();
                let mut acquired = tx.get_proofs(&ys).await.unwrap();
                Mint::update_proofs_state(&mut tx, &mut acquired, State::Pending)
                    .await
                    .unwrap();
                Mint::update_proofs_state(&mut tx, &mut acquired, State::Spent)
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
            }
            State::Reserved | State::PendingSpent => {
                panic!("mint proof state is not valid for check_state witness tests");
            }
        }

        let response = mint.check_state(&CheckStateRequest { ys }).await.unwrap();

        assert!(response
            .states
            .iter()
            .all(|proof_state| proof_state.state == state));

        response
            .states
            .iter()
            .any(|proof_state| proof_state.witness.is_some())
    }

    #[tokio::test]
    async fn test_check_state_does_not_return_witness_for_unspent_proofs() {
        assert!(!check_state_witness_for_proof_state(State::Unspent).await);
    }

    #[tokio::test]
    async fn test_check_state_does_not_return_witness_for_pending_proofs() {
        assert!(!check_state_witness_for_proof_state(State::Pending).await);
    }

    #[tokio::test]
    async fn test_check_state_returns_witness_for_spent_proofs() {
        assert!(check_state_witness_for_proof_state(State::Spent).await);
    }

    #[tokio::test]
    async fn test_check_state_without_ys_returns_no_states() {
        let mint = create_test_mint().await.unwrap();

        let response = mint
            .check_state(&CheckStateRequest { ys: vec![] })
            .await
            .expect("an empty check state request should succeed");

        assert!(response.states.is_empty());
    }

    #[tokio::test]
    async fn test_check_state_returns_spent_for_duplicate_y() {
        let mint = create_test_mint().await.unwrap();
        let proofs = mint_test_proofs(&mint, Amount::from(100)).await.unwrap();
        let ys = proofs.ys().unwrap();
        let duplicated_y = ys[0];
        let db = mint.localstore();

        {
            let mut tx = db.begin_transaction().await.unwrap();
            tx.add_proofs(
                proofs,
                &ys,
                None,
                &Operation::new_swap(Amount::ZERO, Amount::ZERO, Amount::ZERO),
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }

        {
            let mut tx = db.begin_transaction().await.unwrap();
            let mut acquired = tx.get_proofs(&ys).await.unwrap();
            Mint::update_proofs_state(&mut tx, &mut acquired, State::Pending)
                .await
                .unwrap();
            Mint::update_proofs_state(&mut tx, &mut acquired, State::Spent)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }

        let response = mint
            .check_state(&CheckStateRequest {
                ys: vec![duplicated_y, duplicated_y],
            })
            .await
            .unwrap();

        assert_eq!(response.states.len(), 2);
        assert!(response
            .states
            .iter()
            .all(|proof_state| proof_state.y == duplicated_y && proof_state.state == State::Spent));
    }
}
