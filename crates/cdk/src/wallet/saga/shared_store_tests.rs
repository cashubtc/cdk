//! Wallet instances that share one SQLite file.
//!
//! Every instance opens its own connection pool, as separate processes do. The
//! gated database parks one instance at a chosen call, so each test runs the
//! other instance at an exact point.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use cdk_common::database::{self, WalletDatabase};
use cdk_common::nuts::{PublicKey, State};
use cdk_common::wallet::{KeysetLoadPolicy, TransactionId, TransactionStatus};
use cdk_sqlite::{SqliteConfig, WalletSqliteDatabase};
use tokio::sync::Notify;

use crate::wallet::test_utils::{
    create_test_wallet_with_mock_seed, test_keyset, test_keyset_id, test_mint_url, test_proof_info,
    GatedCall, GatedWalletDatabase, MockMintConnector,
};
use crate::wallet::{PreparedSend, SendOptions};
use crate::{Amount, Error, Wallet};

type Db = Arc<dyn WalletDatabase<database::Error> + Send + Sync>;

/// How long to wait for a parked call. Only a call that is never made should
/// run into it, even on a busy machine.
const PARKED_CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// One SQLite wallet file, removed when the test ends.
struct Store(PathBuf);

impl Store {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("cdk-shared-store-{}.sqlite", uuid::Uuid::new_v4())))
    }

    async fn open(&self) -> Db {
        let config = SqliteConfig::file(&self.0).unwrap();
        Arc::new(WalletSqliteDatabase::new(config).await.unwrap())
    }

    /// A wallet instance with its own connections to the store.
    async fn wallet(&self) -> Arc<Wallet> {
        wallet_on(self.open().await).await
    }

    /// A wallet instance that parks at `call` until the returned gate opens it.
    async fn gated_wallet(&self, call: GatedCall) -> (Arc<Wallet>, Gate) {
        let (db, reached, release) = GatedWalletDatabase::releasable(self.open().await, call);
        (wallet_on(db).await, Gate { reached, release })
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

struct Gate {
    reached: Arc<Notify>,
    release: Arc<Notify>,
}

impl Gate {
    async fn reached(&self) {
        tokio::time::timeout(PARKED_CALL_TIMEOUT, self.reached.notified())
            .await
            .expect("the parked call is reached");
    }

    fn open(&self) {
        self.release.notify_one();
    }
}

async fn wallet_on(db: Db) -> Arc<Wallet> {
    wallet_with_client(db).await.0
}

async fn wallet_with_client(db: Db) -> (Arc<Wallet>, Arc<MockMintConnector>) {
    let client = Arc::new(MockMintConnector::new());
    client.reset_default_mint_state();
    let mut keyset = test_keyset();
    keyset.input_fee_ppk = 0;
    client.set_active_keyset(keyset);
    // Once one proof has a state, the mock reports every other one as unspent.
    let other_proof = test_proof_info(test_keyset_id(), 1, test_mint_url());
    client.set_proof_state(other_proof.y, State::Unspent);
    let wallet = create_test_wallet_with_mock_seed(db, client.clone(), [7; 64]).await;
    wallet.keysets(KeysetLoadPolicy::default()).await.unwrap();
    (Arc::new(wallet), client)
}

/// Like [`wallet_on`], with a mint that signs swaps.
async fn signing_wallet_on(db: Db) -> Arc<Wallet> {
    let client = Arc::new(MockMintConnector::new());
    client.reset_default_mint_state();
    client.enable_mint_signing();
    let other_proof = test_proof_info(test_keyset_id(), 1, test_mint_url());
    client.set_proof_state(other_proof.y, State::Unspent);
    let wallet = create_test_wallet_with_mock_seed(db, client, [7; 64]).await;
    wallet.keysets(KeysetLoadPolicy::default()).await.unwrap();
    Arc::new(wallet)
}

/// Store a single 2 sat proof, so every send in a test needs the same one.
async fn fund(db: &Db) -> PublicKey {
    let proof = test_proof_info(test_keyset_id(), 2, test_mint_url());
    let y = proof.y;
    db.update_proofs(vec![proof], vec![]).await.unwrap();
    y
}

async fn prepare(wallet: &Wallet) -> Result<PreparedSend<'_>, Error> {
    wallet
        .prepare_send(Amount::from(2), Default::default())
        .await
}

async fn send(wallet: &Wallet) -> Result<uuid::Uuid, Error> {
    send_amount(wallet, 2).await
}

async fn send_amount(wallet: &Wallet, amount: u64) -> Result<uuid::Uuid, Error> {
    let prepared = wallet
        .prepare_send(Amount::from(amount), Default::default())
        .await?;
    let operation_id = prepared.operation_id();
    prepared.confirm(None).await?;
    Ok(operation_id)
}

async fn proof(db: &Db, y: PublicKey) -> (State, Option<uuid::Uuid>) {
    let stored = db.get_proofs_by_ys(vec![y]).await.unwrap();
    assert_eq!(stored.len(), 1);
    (stored[0].state, stored[0].used_by_operation)
}

/// A send whose saga was claimed by recovery returns no token.
#[tokio::test]
async fn send_confirmed_after_recovery_claimed_it_returns_no_token() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let sender = store.wallet().await;
    // The first call recovery makes once it has claimed the saga.
    let (recoverer, gate) = store.gated_wallet(GatedCall::TransactionRead).await;

    let prepared = prepare(&sender).await.unwrap();
    let recovery = tokio::spawn(async move { recoverer.recover_incomplete_sagas().await });
    gate.reached().await;
    let first = prepared.confirm(None).await;
    gate.open();
    recovery.await.unwrap().unwrap();
    let second = send(&sender).await;

    assert!(
        first.is_err() || second.is_err(),
        "two sends returned a token for the same proof"
    );
    assert!(matches!(first, Err(Error::ConcurrentUpdate)));
    assert_eq!(
        proof(&db, y).await,
        (State::PendingSpent, Some(second.unwrap()))
    );
}

/// Recovery with an outdated saga leaves a finished send alone.
#[tokio::test]
async fn stale_recovery_keeps_the_proofs_of_a_created_token() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let sender = store.wallet().await;
    let (recoverer, gate) = store.gated_wallet(GatedCall::SagaSnapshot).await;

    let prepared = prepare(&sender).await.unwrap();
    let operation_id = prepared.operation_id();
    let recovery = tokio::spawn(async move { recoverer.recover_incomplete_sagas().await });
    gate.reached().await;
    prepared.confirm(None).await.unwrap();
    gate.open();
    let report = recovery.await.unwrap().unwrap();

    assert_eq!(report.compensated, 0);
    assert_eq!(
        proof(&db, y).await,
        (State::PendingSpent, Some(operation_id))
    );
    let transaction = db
        .get_transaction(TransactionId::from_saga_id(operation_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(transaction.status, TransactionStatus::Pending);
    assert!(matches!(send(&sender).await, Err(Error::InsufficientFunds)));
}

/// A send that lost its saga changes neither proofs nor transactions.
#[tokio::test]
async fn send_that_lost_its_saga_leaves_the_proof_to_the_next_send() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let (sender, gate) = store.gated_wallet(GatedCall::SagaUpdate).await;
    let other = store.wallet().await;

    let first = tokio::spawn(async move { send(&sender).await });
    gate.reached().await;
    let report = other.recover_incomplete_sagas().await.unwrap();
    assert_eq!(report.compensated, 1);
    let second = prepare(&other).await.unwrap();
    gate.open();

    assert!(matches!(first.await.unwrap(), Err(Error::ConcurrentUpdate)));
    assert_eq!(
        proof(&db, y).await,
        (State::Reserved, Some(second.operation_id()))
    );
    assert!(db
        .list_transactions(None, None, None)
        .await
        .unwrap()
        .is_empty());
}

/// A reservation does not outlive its saga.
#[tokio::test]
async fn reservation_without_a_saga_is_released() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let (sender, gate) = store.gated_wallet(GatedCall::ProofReservation).await;

    let sending = tokio::spawn(async move { send(&sender).await });
    gate.reached().await;
    store
        .wallet()
        .await
        .recover_incomplete_sagas()
        .await
        .unwrap();
    gate.open();

    assert!(matches!(
        sending.await.unwrap(),
        Err(Error::ConcurrentUpdate)
    ));
    assert_eq!(proof(&db, y).await, (State::Unspent, None));
}

/// A send that stops after its claim but before its token is recorded is undone
/// by recovery after a restart, and the proof can be sent.
#[tokio::test]
async fn send_interrupted_before_its_token_was_recorded_is_undone() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let (sender, gate) = store.gated_wallet(GatedCall::TransactionWrite).await;
    let worker = tokio::spawn(async move { send(&sender).await });
    gate.reached().await;
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());

    let restarted = store.wallet().await;
    let report = restarted.recover_incomplete_sagas().await.unwrap();
    assert_eq!(report.compensated, 1);
    assert!(restarted.get_pending_sends().await.unwrap().is_empty());
    assert_eq!(proof(&db, y).await, (State::Unspent, None));
    send(&restarted).await.unwrap();
}

/// What another send does while the first one is parked.
#[derive(Clone, Copy)]
enum OtherSend {
    Nothing,
    Completes,
    IsCancelled,
}

/// A confirm that loses its saga at `parked_at`, between its claim and its
/// commit, returns no token, and the proof has exactly one owner afterwards.
async fn recovery_during_confirm(parked_at: GatedCall, other_send: OtherSend) {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let (sender, gate) = store.gated_wallet(parked_at).await;
    let other = store.wallet().await;

    let late = tokio::spawn(async move { send(&sender).await });
    gate.reached().await;
    let report = other.recover_incomplete_sagas().await.unwrap();
    assert_eq!(report.compensated, 1);

    let mut delivered = None;
    let mut prepared = None;
    match other_send {
        OtherSend::Nothing => {}
        OtherSend::Completes => delivered = Some(send(&other).await.unwrap()),
        OtherSend::IsCancelled => prepared = Some(prepare(&other).await.unwrap()),
    }
    gate.open();
    assert!(matches!(late.await.unwrap(), Err(Error::ConcurrentUpdate)));
    if let Some(prepared) = prepared {
        prepared.cancel().await.unwrap();
    }

    let next = send(&other).await;
    let owner = match delivered {
        Some(operation_id) => {
            assert!(matches!(next, Err(Error::InsufficientFunds)));
            operation_id
        }
        None => next.unwrap(),
    };
    assert_eq!(proof(&db, y).await, (State::PendingSpent, Some(owner)));

    let transactions = db.list_transactions(None, None, None).await.unwrap();
    assert_eq!(transactions.len(), 2);
    for transaction in transactions {
        let expected = match transaction.saga_id == Some(owner) {
            true => TransactionStatus::Pending,
            false => TransactionStatus::Failed,
        };
        assert_eq!(transaction.status, expected);
    }
}

#[tokio::test]
async fn recovery_before_the_transaction_is_recorded() {
    recovery_during_confirm(GatedCall::TransactionWrite, OtherSend::Nothing).await;
}

#[tokio::test]
async fn recovery_before_the_transaction_is_recorded_then_another_send() {
    recovery_during_confirm(GatedCall::TransactionWrite, OtherSend::Completes).await;
}

#[tokio::test]
async fn recovery_before_the_transaction_is_recorded_then_a_cancelled_send() {
    recovery_during_confirm(GatedCall::TransactionWrite, OtherSend::IsCancelled).await;
}

#[tokio::test]
async fn recovery_before_the_commit() {
    recovery_during_confirm(GatedCall::SecondSagaUpdate, OtherSend::Nothing).await;
}

#[tokio::test]
async fn recovery_before_the_commit_then_another_send() {
    recovery_during_confirm(GatedCall::SecondSagaUpdate, OtherSend::Completes).await;
}

#[tokio::test]
async fn recovery_before_the_commit_then_a_cancelled_send() {
    recovery_during_confirm(GatedCall::SecondSagaUpdate, OtherSend::IsCancelled).await;
}

/// A send that stops after marking its proofs but before its commit is undone,
/// and is never seen as a pending send.
#[tokio::test]
async fn send_interrupted_before_its_commit_is_undone() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let (sender, gate) = store.gated_wallet(GatedCall::SecondSagaUpdate).await;
    let worker = tokio::spawn(async move { send(&sender).await });
    gate.reached().await;
    let (state, owner) = proof(&db, y).await;
    assert_eq!(state, State::PendingSpent);
    let restarted = store.wallet().await;
    assert!(restarted.get_pending_sends().await.unwrap().is_empty());
    restarted.revoke_send(owner.unwrap()).await.unwrap_err();
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());

    let report = restarted.recover_incomplete_sagas().await.unwrap();
    assert_eq!(report.compensated, 1);
    assert_eq!(proof(&db, y).await, (State::Unspent, None));
    send(&restarted).await.unwrap();
}

/// Confirming the same prepared send twice creates one token, and the call that
/// loses leaves the transaction of the other alone.
#[tokio::test]
async fn second_confirm_of_a_send_leaves_the_first_alone() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let (slow, gate) = store.gated_wallet(GatedCall::SagaUpdate).await;
    let fast = store.wallet().await;

    let prepared = prepare(&fast).await.unwrap();
    let operation_id = prepared.operation_id();
    let (amount, options, to_swap, to_send, swap_fee, send_fee) = (
        prepared.amount(),
        prepared.options().clone(),
        prepared.proofs_to_swap().clone(),
        prepared.proofs_to_send().clone(),
        prepared.swap_fee(),
        prepared.send_fee(),
    );
    let loser = tokio::spawn(async move {
        slow.confirm_send(
            operation_id,
            amount,
            options,
            to_swap,
            to_send,
            swap_fee,
            send_fee,
            None,
        )
        .await
    });
    gate.reached().await;
    let first = prepared.confirm(None).await;
    gate.open();
    let second = loser.await.unwrap();

    assert_eq!(
        usize::from(first.is_ok()) + usize::from(second.is_ok()),
        1,
        "exactly one confirm returns a token"
    );
    assert!(matches!(
        first.err().or(second.err()),
        Some(Error::ConcurrentUpdate)
    ));
    assert_eq!(
        proof(&db, y).await,
        (State::PendingSpent, Some(operation_id))
    );
    let transaction = db
        .get_transaction(TransactionId::from_saga_id(operation_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(transaction.status, TransactionStatus::Pending);
}

/// Cancelling a send that is already committed releases nothing.
#[tokio::test]
async fn cancel_that_lost_to_a_confirm_releases_nothing() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let (sender, gate) = store.gated_wallet(GatedCall::ProofTransition).await;
    let other = store.wallet().await;

    let prepared = prepare(&other).await.unwrap();
    let operation_id = prepared.operation_id();
    let to_send = prepared.proofs_to_send().clone();
    let options = prepared.options().clone();
    let confirm = tokio::spawn(async move {
        sender
            .confirm_send(
                operation_id,
                Amount::from(2),
                options,
                vec![],
                to_send,
                Amount::ZERO,
                Amount::ZERO,
                None,
            )
            .await
    });
    gate.reached().await;
    assert!(prepared.cancel().await.is_err());
    gate.open();

    confirm.await.unwrap().unwrap();
    assert_eq!(
        proof(&db, y).await,
        (State::PendingSpent, Some(operation_id))
    );
}

/// A cancel that lost its saga leaves the proofs to their new owner.
#[tokio::test]
async fn cancel_that_lost_its_saga_releases_nothing() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let other = store.wallet().await;
    let prepared = prepare(&other).await.unwrap();
    let (operation_id, to_send) = (prepared.operation_id(), prepared.proofs_to_send().clone());

    // Parked at its claim, so it has already seen a prepared send.
    let (cancelling, gate) = store.gated_wallet(GatedCall::SagaUpdate).await;
    let cancel =
        tokio::spawn(async move { cancelling.cancel_send(operation_id, vec![], to_send).await });
    gate.reached().await;
    prepared.confirm(None).await.unwrap();
    gate.open();

    assert!(matches!(
        cancel.await.unwrap(),
        Err(Error::ConcurrentUpdate)
    ));
    assert_eq!(
        proof(&db, y).await,
        (State::PendingSpent, Some(operation_id))
    );
    assert_eq!(other.get_pending_sends().await.unwrap(), vec![operation_id]);
}

/// A send returns no token if its proofs cannot be marked, and recovery undoes
/// it.
#[tokio::test]
async fn send_fails_if_its_proofs_cannot_be_marked() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let (sender, _gate) = store.gated_wallet(GatedCall::FailingProofTransition).await;

    assert!(matches!(send(&sender).await, Err(Error::Database(_))));
    assert!(sender.get_pending_sends().await.unwrap().is_empty());

    let restarted = store.wallet().await;
    restarted.recover_incomplete_sagas().await.unwrap();
    assert_eq!(proof(&db, y).await, (State::Unspent, None));
    send(&restarted).await.unwrap();
}

/// A send returns no token for a proof that is spent before it is marked.
#[tokio::test]
async fn send_with_a_spent_proof_returns_no_token() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let (sender, gate) = store.gated_wallet(GatedCall::ProofTransition).await;
    let sending = tokio::spawn(async move { send(&sender).await });
    gate.reached().await;
    db.update_proofs_state(vec![y], State::Spent).await.unwrap();
    gate.open();

    assert!(matches!(
        sending.await.unwrap(),
        Err(Error::ConcurrentUpdate)
    ));
    assert_eq!(proof(&db, y).await.0, State::Spent);
    assert!(db.get_incomplete_sagas().await.unwrap().is_empty());
}

/// A send returns no token for a proof that it did not mark itself.
#[tokio::test]
async fn send_with_a_proof_marked_by_another_returns_no_token() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let (sender, gate) = store.gated_wallet(GatedCall::ProofTransition).await;
    let sending = tokio::spawn(async move { send(&sender).await });
    gate.reached().await;
    store_again(&db, y).await;
    db.update_proofs_state(vec![y], State::PendingSpent)
        .await
        .unwrap();
    gate.open();

    assert!(matches!(
        sending.await.unwrap(),
        Err(Error::ConcurrentUpdate)
    ));
    assert_eq!(proof(&db, y).await, (State::PendingSpent, None));
}

/// The state older versions leave when a send is interrupted: prepared, with
/// its proof already marked as pending spent.
async fn interrupted_send_of_an_older_version(store: &Store, db: &Db) -> PublicKey {
    let y = fund(db).await;
    let wallet = store.wallet().await;
    let _interrupted = prepare(&wallet).await.unwrap();
    db.update_proofs_state(vec![y], State::PendingSpent)
        .await
        .unwrap();
    y
}

/// Recovery that is late only changes proofs its saga still owns.
#[tokio::test]
async fn late_recovery_keeps_the_proof_of_a_newer_send() {
    let store = Store::new();
    let db = store.open().await;
    let y = interrupted_send_of_an_older_version(&store, &db).await;

    let (late, late_gate) = store.gated_wallet(GatedCall::ProofTransition).await;
    let late = tokio::spawn(async move { late.recover_incomplete_sagas().await });
    late_gate.reached().await;
    let (other, other_gate) = store.gated_wallet(GatedCall::SagaDelete).await;
    let other = tokio::spawn(async move { other.recover_incomplete_sagas().await });
    other_gate.reached().await;

    let sender = store.wallet().await;
    let operation_id = send(&sender).await.unwrap();
    late_gate.open();
    late.await.unwrap().unwrap();
    other_gate.open();
    other.await.unwrap().unwrap();

    assert_eq!(
        proof(&db, y).await,
        (State::PendingSpent, Some(operation_id))
    );
    assert!(matches!(send(&sender).await, Err(Error::InsufficientFunds)));
}

/// Recovery still undoes an interrupted send of an older version.
#[tokio::test]
async fn interrupted_send_of_an_older_version_is_undone() {
    let store = Store::new();
    let db = store.open().await;
    let y = interrupted_send_of_an_older_version(&store, &db).await;

    let restarted = store.wallet().await;
    let report = restarted.recover_incomplete_sagas().await.unwrap();
    assert_eq!(report.compensated, 1);
    assert_eq!(proof(&db, y).await, (State::Unspent, None));
    send(&restarted).await.unwrap();
}

/// The funds of a send whose token got lost can be revoked.
#[tokio::test]
async fn send_whose_token_got_lost_can_be_revoked() {
    let store = Store::new();
    let db = store.open().await;
    let sender = signing_wallet_on(store.open().await).await;
    let keyset_id = sender.active_keyset().await.unwrap().id;
    let funds = test_proof_info(keyset_id, 2, test_mint_url());
    let y = funds.y;
    db.update_proofs(vec![funds], vec![]).await.unwrap();
    let operation_id = send(&sender).await.unwrap();

    let restarted = signing_wallet_on(store.open().await).await;
    assert_eq!(
        restarted.get_pending_sends().await.unwrap(),
        vec![operation_id]
    );
    let revoked = restarted.revoke_send(operation_id).await.unwrap();

    assert_eq!(revoked, Amount::from(2));
    assert_eq!(restarted.total_balance().await.unwrap(), Amount::from(2));
    assert_eq!(proof(&db, y).await.0, State::Spent);
    assert!(restarted.get_pending_sends().await.unwrap().is_empty());
}

/// Store a single 8 sat proof, so a send of 5 sat has to swap and leaves 3 sat.
async fn fund_swap(db: &Db, wallet: &Wallet) {
    let keyset_id = wallet.active_keyset().await.unwrap().id;
    let proof = test_proof_info(keyset_id, 8, test_mint_url());
    db.update_proofs(vec![proof], vec![]).await.unwrap();
}

/// Stored proofs in `state` that no operation owns.
async fn unowned(db: &Db, state: State) -> Vec<PublicKey> {
    let proofs = db.get_proofs(None, None, Some(vec![state]), None).await;
    let unowned = proofs
        .unwrap()
        .into_iter()
        .filter(|proof| proof.used_by_operation.is_none());
    unowned.map(|proof| proof.y).collect()
}

/// A send of 5 sat that has swapped and is parked before it holds the outputs.
async fn parked_swapped_send(
    store: &Store,
    db: &Db,
) -> (
    tokio::task::JoinHandle<Result<uuid::Uuid, Error>>,
    Gate,
    Vec<PublicKey>,
) {
    let (gated, reached, release) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::ProofLookup);
    let gate = Gate { reached, release };
    let sender = signing_wallet_on(gated).await;
    fund_swap(db, &sender).await;
    let sending = tokio::spawn(async move { send_amount(&sender, 5).await });
    gate.reached().await;
    let outputs = unowned(db, State::Reserved).await;
    assert_eq!(outputs.len(), 2);
    (sending, gate, outputs)
}

/// A send that swapped holds its proofs before it returns a token, whatever
/// state recovery of the swap stored them in.
#[tokio::test]
async fn swapped_send_holds_its_proofs() {
    let store = Store::new();
    let db = store.open().await;
    let (sending, gate, outputs) = parked_swapped_send(&store, &db).await;
    db.update_proofs_state(outputs.clone(), State::Unspent)
        .await
        .unwrap();
    gate.open();

    sending.await.unwrap().unwrap();
    for y in outputs {
        assert_eq!(proof(&db, y).await.0, State::PendingSpent);
    }
}

/// A send that swapped returns no token if another send has its proofs.
#[tokio::test]
async fn swapped_send_that_lost_its_proofs_returns_no_token() {
    let store = Store::new();
    let db = store.open().await;
    let (sending, gate, outputs) = parked_swapped_send(&store, &db).await;
    db.update_proofs_state(outputs, State::Unspent)
        .await
        .unwrap();
    let other = signing_wallet_on(store.open().await).await;
    let operation_id = send_amount(&other, 5).await.unwrap();
    let delivered = db.get_reserved_proofs(&operation_id).await.unwrap();
    gate.open();

    assert!(matches!(
        sending.await.unwrap(),
        Err(Error::ConcurrentUpdate)
    ));
    assert_eq!(delivered.len(), 2);
    for sent in delivered {
        assert_eq!(
            proof(&db, sent.y).await,
            (State::PendingSpent, Some(operation_id))
        );
    }
}

/// A send that swapped returns no token if its proofs cannot be held.
#[tokio::test]
async fn swapped_send_fails_if_its_proofs_cannot_be_held() {
    let store = Store::new();
    let db = store.open().await;
    let (failing, _, _) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::FailingProofLookup);
    let sender = signing_wallet_on(failing).await;
    fund_swap(&db, &sender).await;

    assert!(matches!(
        send_amount(&sender, 5).await,
        Err(Error::Database(_))
    ));
    assert!(sender.get_pending_sends().await.unwrap().is_empty());
}

/// A send that can hold only some of its proofs leaves the others available.
#[tokio::test]
async fn swapped_send_holds_all_of_its_proofs_or_none() {
    let store = Store::new();
    let db = store.open().await;
    let (sending, gate, outputs) = parked_swapped_send(&store, &db).await;
    let [taken, free] = outputs[..] else {
        panic!("two outputs");
    };
    db.update_proofs_state(outputs, State::Unspent)
        .await
        .unwrap();
    let other = uuid::Uuid::new_v4();
    db.reserve_proofs(vec![taken], &other).await.unwrap();
    gate.open();

    assert!(matches!(
        sending.await.unwrap(),
        Err(Error::ConcurrentUpdate)
    ));
    assert_eq!(proof(&db, taken).await, (State::Reserved, Some(other)));
    assert_eq!(proof(&db, free).await, (State::Unspent, None));
}

/// Undoing a send releases the outputs of its swap that it held.
#[tokio::test]
async fn undoing_a_swapped_send_releases_its_held_proofs() {
    let store = Store::new();
    let db = store.open().await;
    let (before_commit, at_transaction, _keep_parked) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::TransactionWrite);
    let (gated, reached, release) =
        GatedWalletDatabase::releasable(before_commit, GatedCall::ProofLookup);
    let gate = Gate { reached, release };
    let sender = signing_wallet_on(gated).await;
    fund_swap(&db, &sender).await;
    let sending = tokio::spawn(async move { send_amount(&sender, 5).await });
    gate.reached().await;
    let outputs = unowned(&db, State::Reserved).await;
    db.update_proofs_state(outputs.clone(), State::Unspent)
        .await
        .unwrap();
    gate.open();
    tokio::time::timeout(PARKED_CALL_TIMEOUT, at_transaction.notified())
        .await
        .expect("the parked call is reached");
    sending.abort();
    assert!(sending.await.unwrap_err().is_cancelled());
    for y in &outputs {
        let (state, owner) = proof(&db, *y).await;
        assert_eq!(state, State::Reserved);
        assert!(owner.is_some());
    }

    let restarted = signing_wallet_on(store.open().await).await;
    restarted.recover_incomplete_sagas().await.unwrap();

    assert_eq!(restarted.total_balance().await.unwrap(), Amount::from(8));
    send_amount(&restarted, 5).await.unwrap();
}

/// Recovery protects the proofs of a swapped send that are stored as unspent.
#[tokio::test]
async fn recovery_protects_the_proofs_of_a_swapped_send() {
    let store = Store::new();
    let db = store.open().await;
    let wallet = signing_wallet_on(store.open().await).await;
    fund_swap(&db, &wallet).await;
    send_amount(&wallet, 5).await.unwrap();
    let sent = unowned(&db, State::PendingSpent).await;
    db.update_proofs_state(sent.clone(), State::Unspent)
        .await
        .unwrap();

    wallet.recover_incomplete_sagas().await.unwrap();

    for y in sent {
        assert_eq!(proof(&db, y).await, (State::PendingSpent, None));
    }
    assert!(matches!(
        send_amount(&wallet, 5).await,
        Err(Error::InsufficientFunds)
    ));
}

/// Recovery finds a reserved proof, and the send that reserved it is redeemed
/// before recovery looks for its saga. The proof must stay spent.
#[tokio::test]
async fn reservation_cleanup_keeps_the_proof_of_a_send_that_completes() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let sender = store.wallet().await;
    let prepared = prepare(&sender).await.unwrap();
    let operation_id = prepared.operation_id();

    let (recovering, gate) = store.gated_wallet(GatedCall::SagaRead).await;
    let recovery = tokio::spawn(async move { recovering.recover_incomplete_sagas().await });
    gate.reached().await;
    prepared.confirm(None).await.unwrap();
    db.update_proofs_state(vec![y], State::Spent).await.unwrap();
    db.delete_saga(&operation_id).await.unwrap();
    gate.open();

    recovery.await.unwrap().unwrap();
    assert_eq!(proof(&db, y).await.0, State::Spent);
}

/// Recovery of an older version's send that is late leaves nothing behind that
/// the reservation cleanup would release.
#[tokio::test]
async fn reservation_cleanup_after_a_late_recovery_keeps_a_newer_send() {
    let store = Store::new();
    let db = store.open().await;
    let y = interrupted_send_of_an_older_version(&store, &db).await;
    let (late, gate) = store.gated_wallet(GatedCall::ProofTransition).await;
    let late = tokio::spawn(async move { late.recover_incomplete_sagas().await });
    gate.reached().await;

    let sender = store.wallet().await;
    sender.recover_incomplete_sagas().await.unwrap();
    let operation_id = send(&sender).await.unwrap();
    gate.open();
    late.await.unwrap().unwrap();
    sender.recover_incomplete_sagas().await.unwrap();

    assert_eq!(
        proof(&db, y).await,
        (State::PendingSpent, Some(operation_id))
    );
}

/// Proofs that a send held after recovery had removed its saga are released by
/// the next recovery, if the send stops there.
#[tokio::test]
async fn reservation_cleanup_releases_what_an_undone_send_held() {
    let store = Store::new();
    let db = store.open().await;
    let (at_transaction, stopped, _keep_parked) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::TransactionWrite);
    let (gated, reached, release) =
        GatedWalletDatabase::releasable(at_transaction, GatedCall::ProofLookup);
    let gate = Gate { reached, release };
    let sender = signing_wallet_on(gated).await;
    fund_swap(&db, &sender).await;
    let sending = tokio::spawn(async move { send_amount(&sender, 5).await });
    gate.reached().await;
    let outputs = unowned(&db, State::Reserved).await;
    db.update_proofs_state(outputs.clone(), State::Unspent)
        .await
        .unwrap();
    let other = signing_wallet_on(store.open().await).await;
    let report = other.recover_incomplete_sagas().await.unwrap();
    assert_eq!(report.compensated, 1);
    gate.open();
    tokio::time::timeout(PARKED_CALL_TIMEOUT, stopped.notified())
        .await
        .expect("the parked call is reached");
    sending.abort();
    assert!(sending.await.unwrap_err().is_cancelled());
    assert!(db.get_incomplete_sagas().await.unwrap().is_empty());
    for y in &outputs {
        let (state, owner) = proof(&db, *y).await;
        assert_eq!(state, State::Reserved);
        assert!(owner.is_some());
    }

    other.recover_incomplete_sagas().await.unwrap();

    for y in outputs {
        assert_eq!(proof(&db, y).await, (State::Unspent, None));
    }
    send_amount(&other, 5).await.unwrap();
}

/// A send that held proofs after recovery had removed its saga releases them
/// itself.
#[tokio::test]
async fn undone_send_releases_what_it_held() {
    let store = Store::new();
    let db = store.open().await;
    let (sending, gate, outputs) = parked_swapped_send(&store, &db).await;
    db.update_proofs_state(outputs.clone(), State::Unspent)
        .await
        .unwrap();
    let other = signing_wallet_on(store.open().await).await;
    other.recover_incomplete_sagas().await.unwrap();
    gate.open();

    assert!(matches!(
        sending.await.unwrap(),
        Err(Error::ConcurrentUpdate)
    ));
    for y in outputs {
        assert_eq!(proof(&db, y).await, (State::Unspent, None));
    }
}

/// The proofs of a delivered token stay out of the balance after its send is
/// closed, even if they are stored as reserved.
async fn check_cleanup_keeps_a_delivered_token(metadata: HashMap<String, String>) {
    let store = Store::new();
    let db = store.open().await;
    let proofs = [(); 2].map(|_| test_proof_info(test_keyset_id(), 1, test_mint_url()));
    let [redeemed, outstanding] = proofs.each_ref().map(|proof| proof.y);
    db.update_proofs(proofs.to_vec(), vec![]).await.unwrap();
    let sender = store.wallet().await;
    let options = SendOptions {
        metadata,
        ..Default::default()
    };
    let prepared = sender.prepare_send(Amount::from(2), options).await.unwrap();
    let operation_id = prepared.operation_id();
    prepared.confirm(None).await.unwrap();
    db.update_proofs_state(vec![redeemed, outstanding], State::Reserved)
        .await
        .unwrap();

    // The recipient has redeemed one of the two proofs, so this closes the send.
    let (wallet, client) = wallet_with_client(store.open().await).await;
    client.set_proof_state(redeemed, State::Spent);
    wallet.revoke_send(operation_id).await.unwrap_err();
    assert!(db.get_saga(&operation_id).await.unwrap().is_none());
    assert_eq!(
        proof(&db, outstanding).await,
        (State::Reserved, Some(operation_id))
    );

    wallet.recover_incomplete_sagas().await.unwrap();

    assert_eq!(
        proof(&db, outstanding).await,
        (State::Reserved, Some(operation_id))
    );
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::ZERO);
    assert!(matches!(send(&wallet).await, Err(Error::InsufficientFunds)));
}

#[tokio::test]
async fn reservation_cleanup_keeps_the_proofs_of_a_delivered_token() {
    check_cleanup_keeps_a_delivered_token(HashMap::new()).await;
}

/// The metadata of a send can give its transaction an ID of its own.
#[tokio::test]
async fn reservation_cleanup_finds_a_transaction_with_another_id() {
    let metadata = HashMap::from([("batch_quote_id".to_string(), "quote".to_string())]);
    check_cleanup_keeps_a_delivered_token(metadata).await;
}

/// One transaction of an operation that did not fail is enough to keep its
/// proofs, whatever the others say.
#[tokio::test]
async fn reservation_cleanup_looks_at_every_transaction() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let wallet = store.wallet().await;
    let operation_id = send(&wallet).await.unwrap();
    let id = TransactionId::from_saga_id(operation_id);
    let mut transaction = db.get_transaction(id).await.unwrap().unwrap();
    transaction.status = TransactionStatus::Failed;
    db.add_transaction(transaction.clone()).await.unwrap();
    transaction.status = TransactionStatus::Completed;
    transaction
        .metadata
        .insert("batch_quote_id".to_string(), "quote".to_string());
    db.add_transaction(transaction).await.unwrap();
    db.delete_saga(&operation_id).await.unwrap();
    db.update_proofs_state(vec![y], State::Reserved)
        .await
        .unwrap();

    wallet.recover_incomplete_sagas().await.unwrap();

    assert_eq!(proof(&db, y).await, (State::Reserved, Some(operation_id)));
}

/// A send that stops between reserving its proofs and checking its saga, which
/// recovery has removed, leaves a reservation that the next recovery releases.
#[tokio::test]
async fn reservation_cleanup_releases_an_interrupted_prepare() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let (before_check, at_check, _keep_parked) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::SagaRead);
    let (gated, reached, release) =
        GatedWalletDatabase::releasable(before_check, GatedCall::ProofReservation);
    let gate = Gate { reached, release };
    let sender = wallet_on(gated).await;
    let preparing = tokio::spawn(async move { send(&sender).await });
    gate.reached().await;
    let other = store.wallet().await;
    other.recover_incomplete_sagas().await.unwrap();
    gate.open();
    tokio::time::timeout(PARKED_CALL_TIMEOUT, at_check.notified())
        .await
        .expect("the parked call is reached");
    preparing.abort();
    assert!(preparing.await.unwrap_err().is_cancelled());
    let (state, owner) = proof(&db, y).await;
    assert_eq!(state, State::Reserved);
    assert!(db.get_saga(&owner.unwrap()).await.unwrap().is_none());

    other.recover_incomplete_sagas().await.unwrap();

    assert_eq!(proof(&db, y).await, (State::Unspent, None));
    send(&other).await.unwrap();
}

/// Store the proof again without an owner, as a swap that finishes late does
/// with its outputs.
async fn store_again(db: &Db, y: PublicKey) {
    let mut stored = db.get_proofs_by_ys(vec![y]).await.unwrap();
    stored[0].state = State::Unspent;
    stored[0].used_by_operation = None;
    db.update_proofs(stored, vec![]).await.unwrap();
}

/// A direct send holds its proofs before it returns a token, even if they were
/// stored again after it reserved them.
#[tokio::test]
async fn direct_send_holds_proofs_that_were_stored_again() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let (sender, gate) = store.gated_wallet(GatedCall::ProofLookup).await;
    let sending = tokio::spawn(async move { send(&sender).await });
    gate.reached().await;
    store_again(&db, y).await;
    gate.open();

    let operation_id = sending.await.unwrap().unwrap();
    assert_eq!(
        proof(&db, y).await,
        (State::PendingSpent, Some(operation_id))
    );
}

/// A direct send returns no token if another send has its proofs by then.
#[tokio::test]
async fn direct_send_that_lost_its_proofs_returns_no_token() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let (sender, gate) = store.gated_wallet(GatedCall::ProofLookup).await;
    let sending = tokio::spawn(async move { send(&sender).await });
    gate.reached().await;
    store_again(&db, y).await;
    let operation_id = send(&*store.wallet().await).await.unwrap();
    gate.open();

    assert!(matches!(
        sending.await.unwrap(),
        Err(Error::ConcurrentUpdate)
    ));
    assert_eq!(
        proof(&db, y).await,
        (State::PendingSpent, Some(operation_id))
    );
}

/// Recovery protects the proofs of a direct send that were stored again.
#[tokio::test]
async fn recovery_protects_the_proofs_of_a_direct_send() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let wallet = store.wallet().await;
    send(&wallet).await.unwrap();
    store_again(&db, y).await;

    wallet.recover_incomplete_sagas().await.unwrap();

    assert_eq!(proof(&db, y).await, (State::PendingSpent, None));
    assert!(matches!(send(&wallet).await, Err(Error::InsufficientFunds)));
}

/// A direct send returns no token if its proof is stored again after it was
/// held, and the proof stays available.
#[tokio::test]
async fn direct_send_whose_proof_was_stored_again_returns_no_token() {
    let store = Store::new();
    let db = store.open().await;
    let y = fund(&db).await;
    let (sender, gate) = store.gated_wallet(GatedCall::TransactionWrite).await;
    let sending = tokio::spawn(async move { send(&sender).await });
    gate.reached().await;
    store_again(&db, y).await;
    gate.open();

    assert!(matches!(
        sending.await.unwrap(),
        Err(Error::ConcurrentUpdate)
    ));
    send(&*store.wallet().await).await.unwrap();
}

/// A send whose proof is taken between its hold and its commit returns no token
/// and leaves nothing of itself behind.
#[tokio::test]
async fn send_that_lost_a_proof_before_its_commit_is_undone() {
    let store = Store::new();
    let db = store.open().await;
    let proofs = [(); 2].map(|_| test_proof_info(test_keyset_id(), 1, test_mint_url()));
    let [taken, free] = proofs.each_ref().map(|proof| proof.y);
    db.update_proofs(proofs.to_vec(), vec![]).await.unwrap();
    let (sender, gate) = store.gated_wallet(GatedCall::TransactionWrite).await;
    let sending = tokio::spawn(async move { send(&sender).await });
    gate.reached().await;
    let operation_id = proof(&db, free).await.1.unwrap();
    store_again(&db, taken).await;
    let other = store.wallet().await;
    let newer = send_amount(&other, 1).await.unwrap();
    gate.open();

    assert!(matches!(
        sending.await.unwrap(),
        Err(Error::ConcurrentUpdate)
    ));
    assert_eq!(proof(&db, taken).await, (State::PendingSpent, Some(newer)));
    assert_eq!(proof(&db, free).await, (State::Unspent, None));
    assert_eq!(other.get_pending_sends().await.unwrap(), vec![newer]);
    let transaction = db
        .get_transaction(TransactionId::from_saga_id(operation_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(transaction.status, TransactionStatus::Failed);
}
