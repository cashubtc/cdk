use std::collections::{HashMap, HashSet};

use cdk_common::{CheckStateRequest, ProofsMethods};
use tracing::instrument;

use crate::nuts::{Proofs, PublicKey, State};
use crate::{Error, Wallet};

impl Wallet {
    /// Synchronizes local proof states with the mint via NUT-07.
    ///
    /// Matches each returned [`ProofState`](crate::nuts::ProofState) to its proof by `Y`
    /// and overwrites the stored local state—including local-only states such as
    /// [`State::PendingSpent`] and [`State::Reserved`]—with what the mint reports.
    /// In contrast, [`Self::check_proofs_spent`] and [`Self::restore`] preserve local
    /// [`State::PendingSpent`] and [`State::Reserved`] states for proofs not reported
    /// spent.
    ///
    /// Returns [`Error::InvalidMintResponse`] without modifying local storage if the
    /// mint omits any requested `Y` or returns an unexpected or duplicate `Y`.
    #[instrument(skip(self, proofs))]
    pub async fn sync_proofs_state(&self, proofs: Proofs) -> Result<(), Error> {
        if proofs.is_empty() {
            return Ok(());
        }

        let mut expected_ys = HashSet::with_capacity(proofs.len());
        let mut proof_ys = Vec::with_capacity(proofs.len());
        for y in proofs.ys()? {
            if expected_ys.insert(y) {
                proof_ys.push(y);
            }
        }

        let statuses = self
            .client
            .post_check_state(CheckStateRequest { ys: proof_ys })
            .await?
            .states;

        let mut states_by_status: HashMap<State, Vec<PublicKey>> = HashMap::new();
        for status in statuses {
            if !expected_ys.remove(&status.y) {
                return Err(Error::InvalidMintResponse(
                    "Proof states contain an unexpected or duplicate Y".to_string(),
                ));
            }
            states_by_status
                .entry(status.state)
                .or_default()
                .push(status.y);
        }

        if !expected_ys.is_empty() {
            return Err(Error::InvalidMintResponse(
                "Proof states are missing one or more requested Ys".to_string(),
            ));
        }

        for (state, ys) in states_by_status {
            self.localstore.update_proofs_state(ys, state).await?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use cdk_common::database::{self, WalletDatabase};
    use cdk_common::CheckStateResponse;

    use crate::nuts::{ProofState, PublicKey, State};
    use crate::wallet::test_utils::{
        create_test_db, create_test_wallet_with_mock, test_keyset_id, test_mint_url,
        test_proof_info, MockMintConnector,
    };
    use crate::{Error, Wallet};

    type TestWalletDb = Arc<dyn WalletDatabase<database::Error> + Send + Sync>;

    fn proof_state(y: PublicKey, state: State) -> ProofState {
        ProofState {
            y,
            state,
            witness: None,
        }
    }

    async fn setup_wallet() -> (TestWalletDb, Arc<MockMintConnector>, Wallet) {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        let wallet = create_test_wallet_with_mock(db.clone(), mock_client.clone()).await;
        (db, mock_client, wallet)
    }

    async fn load_states(db: &TestWalletDb, ys: &[PublicKey]) -> HashMap<PublicKey, State> {
        db.get_proofs_by_ys(ys.to_vec())
            .await
            .expect("load proofs")
            .into_iter()
            .map(|info| (info.y, info.state))
            .collect()
    }

    #[tokio::test]
    async fn sync_proofs_state_empty_input_skips_mint_call() {
        let (_, mock_client, wallet) = setup_wallet().await;

        wallet
            .sync_proofs_state(vec![])
            .await
            .expect("empty sync should succeed");
        assert!(mock_client.check_state_requests().is_empty());
    }

    #[tokio::test]
    async fn sync_proofs_state_matches_reordered_response_by_y() {
        let (db, mock_client, wallet) = setup_wallet().await;

        let p1 = test_proof_info(test_keyset_id(), 1, test_mint_url());
        let p2 = test_proof_info(test_keyset_id(), 2, test_mint_url());
        let p3 = test_proof_info(test_keyset_id(), 4, test_mint_url());
        db.update_proofs(vec![p1.clone(), p2.clone(), p3.clone()], vec![])
            .await
            .expect("store test proofs");

        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![
                proof_state(p3.y, State::Spent),
                proof_state(p1.y, State::Pending),
                proof_state(p2.y, State::Unspent),
            ],
        }));

        wallet
            .sync_proofs_state(vec![p1.proof, p2.proof, p3.proof])
            .await
            .expect("sync should match states by Y");

        let stored = load_states(&db, &[p1.y, p2.y, p3.y]).await;
        assert_eq!(stored.get(&p1.y), Some(&State::Pending));
        assert_eq!(stored.get(&p2.y), Some(&State::Unspent));
        assert_eq!(stored.get(&p3.y), Some(&State::Spent));
    }

    #[tokio::test]
    async fn sync_proofs_state_overwrites_local_pending_spent_and_reserved_states() {
        let (db, mock_client, wallet) = setup_wallet().await;

        let mut p_pending_spent = test_proof_info(test_keyset_id(), 8, test_mint_url());
        p_pending_spent.state = State::PendingSpent;
        let mut p_reserved = test_proof_info(test_keyset_id(), 16, test_mint_url());
        p_reserved.state = State::Reserved;
        db.update_proofs(vec![p_pending_spent.clone(), p_reserved.clone()], vec![])
            .await
            .expect("store test proofs");

        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![
                proof_state(p_reserved.y, State::Unspent),
                proof_state(p_pending_spent.y, State::Unspent),
            ],
        }));

        wallet
            .sync_proofs_state(vec![p_pending_spent.proof, p_reserved.proof])
            .await
            .expect("sync should apply mint states");

        let stored = load_states(&db, &[p_pending_spent.y, p_reserved.y]).await;
        assert_eq!(stored.get(&p_pending_spent.y), Some(&State::Unspent));
        assert_eq!(stored.get(&p_reserved.y), Some(&State::Unspent));
    }

    #[tokio::test]
    async fn sync_proofs_state_deduplicates_duplicate_input_proofs() {
        let (db, mock_client, wallet) = setup_wallet().await;

        let p1 = test_proof_info(test_keyset_id(), 1, test_mint_url());
        let p2 = test_proof_info(test_keyset_id(), 2, test_mint_url());
        db.update_proofs(vec![p1.clone(), p2.clone()], vec![])
            .await
            .expect("store test proofs");

        mock_client.set_check_state_response(Ok(CheckStateResponse {
            states: vec![
                proof_state(p2.y, State::Spent),
                proof_state(p1.y, State::Pending),
            ],
        }));

        wallet
            .sync_proofs_state(vec![p1.proof.clone(), p1.proof, p2.proof])
            .await
            .expect("duplicate input proofs should be deduplicated");

        let requests = mock_client.check_state_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].ys, vec![p1.y, p2.y]);

        let stored = load_states(&db, &[p1.y, p2.y]).await;
        assert_eq!(stored.get(&p1.y), Some(&State::Pending));
        assert_eq!(stored.get(&p2.y), Some(&State::Spent));
    }

    #[tokio::test]
    async fn sync_proofs_state_rejects_invalid_responses_without_mutating_store() {
        let (db, mock_client, wallet) = setup_wallet().await;

        let p1 = test_proof_info(test_keyset_id(), 1, test_mint_url());
        let mut p2 = test_proof_info(test_keyset_id(), 2, test_mint_url());
        p2.state = State::Pending;
        let unexpected = test_proof_info(test_keyset_id(), 4, test_mint_url());

        db.update_proofs(vec![p1.clone(), p2.clone()], vec![])
            .await
            .expect("store test proofs");

        let invalid_cases = [
            ("empty", vec![]),
            ("missing y", vec![proof_state(p1.y, State::Spent)]),
            (
                "unexpected y same len",
                vec![
                    proof_state(p1.y, State::Spent),
                    proof_state(unexpected.y, State::Spent),
                ],
            ),
            (
                "extra unexpected y",
                vec![
                    proof_state(p1.y, State::Spent),
                    proof_state(p2.y, State::Spent),
                    proof_state(unexpected.y, State::Spent),
                ],
            ),
            (
                "duplicate y replacing another",
                vec![
                    proof_state(p1.y, State::Spent),
                    proof_state(p1.y, State::Unspent),
                ],
            ),
            (
                "duplicate y appended",
                vec![
                    proof_state(p1.y, State::Spent),
                    proof_state(p2.y, State::Spent),
                    proof_state(p1.y, State::Unspent),
                ],
            ),
        ];

        for (label, states) in invalid_cases {
            mock_client.set_check_state_response(Ok(CheckStateResponse { states }));
            let err = wallet
                .sync_proofs_state(vec![p1.proof.clone(), p2.proof.clone()])
                .await
                .expect_err(label);
            assert!(
                matches!(err, Error::InvalidMintResponse(_)),
                "expected InvalidMintResponse for {label}, got {err:?}"
            );

            let stored = load_states(&db, &[p1.y, p2.y]).await;
            assert_eq!(stored.get(&p1.y), Some(&State::Unspent), "{label}");
            assert_eq!(stored.get(&p2.y), Some(&State::Pending), "{label}");
        }
    }
}
