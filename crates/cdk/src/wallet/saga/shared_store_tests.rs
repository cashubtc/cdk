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
use cdk_common::nuts::{
    CurrencyUnit, PreMintSecrets, Proofs, ProofsMethods, PublicKey, SecretKey, SpendingConditions,
    State,
};
use cdk_common::wallet::{
    KeysetLoadPolicy, OperationData, ProofInfo, TransactionId, TransactionStatus,
};
use cdk_sqlite::{SqliteConfig, WalletSqliteDatabase};
use tokio::sync::Notify;

use crate::amount::SplitTarget;
use crate::wallet::test_utils::{
    create_test_wallet_with_mock_seed, test_keyset, test_keyset_id, test_mint_url, test_proof_info,
    GatedCall, GatedWalletDatabase, MockMintConnector,
};
use crate::wallet::{PreparedSend, ReceiveOptions, SendOptions};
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
    swap_wallet(db).await.0
}

/// A wallet instance on `db` whose mint signs swaps, together with its client.
async fn swap_wallet(db: Db) -> (Arc<Wallet>, Arc<MockMintConnector>) {
    swap_wallet_with_seed(db, [7; 64]).await
}

async fn swap_wallet_with_seed(db: Db, seed: [u8; 64]) -> (Arc<Wallet>, Arc<MockMintConnector>) {
    let client = Arc::new(MockMintConnector::new());
    client.reset_default_mint_state();
    client.enable_mint_signing();
    let other_proof = test_proof_info(test_keyset_id(), 1, test_mint_url());
    client.set_proof_state(other_proof.y, State::Unspent);
    let wallet = create_test_wallet_with_mock_seed(db, client.clone(), seed).await;
    wallet.keysets(KeysetLoadPolicy::default()).await.unwrap();
    (Arc::new(wallet), client)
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
async fn fund_swap(db: &Db, wallet: &Wallet) -> PublicKey {
    let keyset_id = wallet.active_keyset().await.unwrap().id;
    let proof = test_proof_info(keyset_id, 8, test_mint_url());
    let y = proof.y;
    db.update_proofs(vec![proof], vec![]).await.unwrap();
    y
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

/// Park the next swap request of `client` once the mint has answered it.
fn pause_swap(client: &MockMintConnector) -> Gate {
    let (reached, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *client.post_swap_pause.lock().unwrap() = Some((reached.clone(), release.clone()));
    Gate { reached, release }
}

/// Swap one 8 sat proof for 5 sat to send and 3 sat of change.
async fn swap(wallet: &Wallet) -> Result<Option<Proofs>, Error> {
    let inputs = wallet.get_unspent_proofs().await?;
    wallet
        .swap(
            Some(Amount::from(5)),
            Default::default(),
            inputs,
            None,
            false,
            false,
        )
        .await
}

/// Send the 5 sat of a recovered swap and return the proofs of the token.
async fn send_swapped(wallet: &Wallet) -> Result<Vec<PublicKey>, Error> {
    let prepared = wallet
        .prepare_send(Amount::from(5), Default::default())
        .await?;
    let ys = prepared.proofs_to_send().ys()?;
    assert!(prepared.proofs_to_swap().is_empty());
    prepared.confirm(None).await?;
    Ok(ys)
}

/// The proofs of a delivered token are still marked, and cannot be sent again.
async fn assert_delivered_once(db: &Db, wallet: &Wallet, delivered: Vec<PublicKey>) {
    for proof in db.get_proofs_by_ys(delivered).await.unwrap() {
        assert_eq!(proof.state, State::PendingSpent);
    }
    assert!(matches!(
        send_swapped(wallet).await,
        Err(Error::InsufficientFunds)
    ));
}

/// Two instances recover the same interrupted swap. The proofs the first one
/// stores are sent before the second one is done.
#[tokio::test]
async fn second_recovery_of_a_swap_keeps_a_delivered_token() {
    let store = Store::new();
    let db = store.open().await;
    let (owner, owner_client) = swap_wallet(store.open().await).await;
    fund_swap(&db, &owner).await;
    let interrupted = pause_swap(&owner_client);
    let worker = tokio::spawn(async move { swap(&owner).await });
    interrupted.reached().await;
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());

    let (slow, slow_client) = swap_wallet(store.open().await).await;
    let gate = pause_swap(&slow_client);
    let recovery = tokio::spawn(async move { slow.recover_incomplete_sagas().await });
    gate.reached().await;
    let (fast, _) = swap_wallet(store.open().await).await;
    assert_eq!(fast.recover_incomplete_sagas().await.unwrap().recovered, 1);
    let delivered = send_swapped(&fast).await.unwrap();
    gate.open();

    let report = recovery.await.unwrap().unwrap();
    assert_delivered_once(&db, &fast, delivered).await;
    assert_eq!((report.recovered, report.skipped), (0, 1));
}

/// Recovery finishes a swap that is still running, and its proofs are sent
/// before the swap itself is done.
#[tokio::test]
async fn swap_finished_by_recovery_keeps_a_delivered_token() {
    let store = Store::new();
    let db = store.open().await;
    let (owner, owner_client) = swap_wallet(store.open().await).await;
    fund_swap(&db, &owner).await;
    let gate = pause_swap(&owner_client);
    let running = tokio::spawn(async move { swap(&owner).await });
    gate.reached().await;

    let (other, _) = swap_wallet(store.open().await).await;
    assert_eq!(other.recover_incomplete_sagas().await.unwrap().recovered, 1);
    let delivered = send_swapped(&other).await.unwrap();
    gate.open();

    let result = running.await.unwrap();
    assert_delivered_once(&db, &other, delivered).await;
    assert!(matches!(result, Err(Error::ConcurrentUpdate)));
}

/// Recovery undoes a swap that the mint then completes. Nobody else can store
/// the new proofs, so the swap has to.
#[tokio::test]
async fn swap_undone_by_recovery_still_stores_its_proofs() {
    let store = Store::new();
    let db = store.open().await;
    let (owner, owner_client) = swap_wallet(store.open().await).await;
    let input = fund_swap(&db, &owner).await;
    let gate = pause_swap(&owner_client);
    let running = tokio::spawn(async move { swap(&owner).await });
    gate.reached().await;

    let (other, other_client) = swap_wallet(store.open().await).await;
    other_client.set_post_swap_response(Err(Error::Timeout));
    let report = other.recover_incomplete_sagas().await.unwrap();
    assert_eq!(report.compensated, 1);
    gate.open();

    let sent = running.await.unwrap().unwrap().unwrap();
    assert_eq!(sent.total_amount().unwrap(), Amount::from(5));
    assert_eq!(
        db.get_proofs_by_ys(sent.ys().unwrap()).await.unwrap().len(),
        sent.len()
    );
    assert_eq!(other.total_balance().await.unwrap(), Amount::from(3));
    assert_eq!(proof(&db, input).await.0, State::Spent);
}

/// Recovery read the swap before its request went out. It must not release the
/// inputs of the request.
#[tokio::test]
async fn stale_recovery_keeps_the_inputs_of_a_requested_swap() {
    let store = Store::new();
    let db = store.open().await;
    let (owner_db, reached, release) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::SagaUpdate);
    let before_request = Gate { reached, release };
    let (owner, owner_client) = swap_wallet(owner_db).await;
    let input = fund_swap(&db, &owner).await;
    let in_flight = pause_swap(&owner_client);
    let running = tokio::spawn(async move { swap(&owner).await });
    before_request.reached().await;

    let (recovery_db, reached, release) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::SagaSnapshot);
    let snapshot = Gate { reached, release };
    let (recoverer, _) = swap_wallet(recovery_db).await;
    let recovery = tokio::spawn(async move { recoverer.recover_incomplete_sagas().await });
    snapshot.reached().await;
    before_request.open();
    in_flight.reached().await;
    snapshot.open();

    let report = recovery.await.unwrap().unwrap();
    assert_eq!(proof(&db, input).await.0, State::Reserved);
    assert_eq!((report.compensated, report.skipped), (0, 1));
    in_flight.open();
    assert!(running.await.unwrap().unwrap().is_some());
}

/// A swap that stalls after its claim, parked right before it stores its
/// proofs, while another instance finishes it and sends them.
async fn swap_stalled_after_its_claim(
    store: &Store,
    db: &Db,
) -> (
    tokio::task::JoinHandle<Result<Option<Proofs>, Error>>,
    Gate,
    Arc<Wallet>,
    Arc<MockMintConnector>,
    Vec<PublicKey>,
    uuid::Uuid,
) {
    let (gated, reached, release) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::ProofInsert);
    let gate = Gate { reached, release };
    let owner = signing_wallet_on(gated).await;
    fund_swap(db, &owner).await;
    let running = tokio::spawn(async move { swap(&owner).await });
    gate.reached().await;

    let (other, client) = swap_wallet(store.open().await).await;
    assert_eq!(other.recover_incomplete_sagas().await.unwrap().recovered, 1);
    let delivered = send_swapped(&other).await.unwrap();
    let operation_id = other.get_pending_sends().await.unwrap()[0];
    (running, gate, other, client, delivered, operation_id)
}

/// A swap that stalls between its claim and its write changes no proof that
/// another instance has stored since.
#[tokio::test]
async fn swap_stalled_after_its_claim_keeps_a_delivered_token() {
    let store = Store::new();
    let db = store.open().await;
    let (running, gate, other, _, delivered, _) = swap_stalled_after_its_claim(&store, &db).await;
    gate.open();

    let result = running.await.unwrap();
    assert_delivered_once(&db, &other, delivered).await;
    assert!(matches!(result, Err(Error::ConcurrentUpdate)));
}

/// The same after the token was redeemed and its proofs were checked with the
/// mint: a spent proof does not come back.
#[tokio::test]
async fn swap_stalled_after_its_claim_does_not_revive_spent_proofs() {
    let store = Store::new();
    let db = store.open().await;
    let (running, gate, other, client, delivered, operation_id) =
        swap_stalled_after_its_claim(&store, &db).await;
    for y in &delivered {
        client.set_proof_state(*y, State::Spent);
    }
    assert!(other.check_send_status(operation_id).await.unwrap());
    gate.open();

    assert!(matches!(
        running.await.unwrap(),
        Err(Error::ConcurrentUpdate)
    ));
    for y in delivered {
        assert_eq!(proof(&db, y).await.0, State::Spent);
    }
    assert_eq!(other.total_balance().await.unwrap(), Amount::from(3));
}

/// Recovering a swap whose proofs are already stored changes none of them.
#[tokio::test]
async fn recovery_that_stalled_changes_no_stored_proof() {
    let store = Store::new();
    let db = store.open().await;
    let (owner, owner_client) = swap_wallet(store.open().await).await;
    fund_swap(&db, &owner).await;
    let interrupted = pause_swap(&owner_client);
    let worker = tokio::spawn(async move { swap(&owner).await });
    interrupted.reached().await;
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());

    let (gated, reached, release) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::ProofInsert);
    let gate = Gate { reached, release };
    let slow = signing_wallet_on(gated).await;
    let recovery = tokio::spawn(async move { slow.recover_incomplete_sagas().await });
    gate.reached().await;
    let (fast, _) = swap_wallet(store.open().await).await;
    assert_eq!(fast.recover_incomplete_sagas().await.unwrap().recovered, 1);
    let delivered = send_swapped(&fast).await.unwrap();
    gate.open();

    recovery.await.unwrap().unwrap();
    assert_delivered_once(&db, &fast, delivered).await;
}

/// Recovery finishes the swap of an interrupted send, whose inputs belong to
/// the send.
#[tokio::test]
async fn recovery_finishes_the_swap_of_an_interrupted_send() {
    let store = Store::new();
    let db = store.open().await;
    let (sender, sender_client) = swap_wallet(store.open().await).await;
    let input = fund_swap(&db, &sender).await;
    let gate = pause_swap(&sender_client);
    let sending = tokio::spawn(async move { send_amount(&sender, 5).await });
    gate.reached().await;
    sending.abort();
    assert!(sending.await.unwrap_err().is_cancelled());

    let (other, other_client) = swap_wallet(store.open().await).await;
    other_client.set_proof_state(input, State::Spent);
    let saga = db
        .get_incomplete_sagas()
        .await
        .unwrap()
        .into_iter()
        .find_map(|saga| match saga.data {
            OperationData::Swap(data) => data.blinded_messages,
            _ => None,
        })
        .unwrap();
    other_client.restore_with(&saga);
    let report = other.recover_incomplete_sagas().await.unwrap();

    assert_eq!((report.recovered, report.failed), (1, 0));
    let unspent = db
        .get_proofs(None, None, Some(vec![State::Unspent]), None)
        .await
        .unwrap();
    assert!(unspent.len() >= 4);
}

/// Recovering a swap whose outputs were spent and are no longer stored does not
/// add them as spendable.
#[tokio::test]
async fn recovery_does_not_revive_spent_proofs_that_are_gone() {
    let store = Store::new();
    let db = store.open().await;
    let (owner, owner_client) = swap_wallet(store.open().await).await;
    let input = fund_swap(&db, &owner).await;
    let interrupted = pause_swap(&owner_client);
    let worker = tokio::spawn(async move { swap(&owner).await });
    interrupted.reached().await;
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    let saga = db.get_incomplete_sagas().await.unwrap().remove(0);
    let inputs = db.get_proofs_by_ys(vec![input]).await.unwrap();

    // An older version finished the swap, but stopped before it deleted the
    // saga. The proofs were spent and removed since.
    let (first, _) = swap_wallet(store.open().await).await;
    first.recover_incomplete_sagas().await.unwrap();
    let outputs = unowned(&db, State::Unspent).await;
    assert!(!outputs.is_empty());
    db.update_proofs(inputs, outputs.clone()).await.unwrap();
    db.add_saga(saga).await.unwrap();

    let (second, client) = swap_wallet(store.open().await).await;
    for y in &outputs {
        client.set_proof_state(*y, State::Spent);
    }
    let report = second.recover_incomplete_sagas().await.unwrap();

    assert_eq!(report.recovered, 1);
    assert_eq!(second.total_balance().await.unwrap(), Amount::ZERO);
    for y in outputs {
        assert_eq!(proof(&db, y).await.0, State::Spent);
    }
}

/// A swap that finds some of its proofs stored, while the 4 sat one is missing.
/// `mint_state` is what the mint reports for that one, or `None` if the swap
/// stops before it knows. Returns the wallet that stored them and the missing Y.
async fn swap_with_some_proofs_stored(
    db: &Db,
    store: &Store,
    mint_state: Option<State>,
) -> (Arc<Wallet>, PublicKey) {
    let (gated, reached, release) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::ProofInsert);
    let gate = Gate { reached, release };
    let (owner, client) = swap_wallet(gated).await;
    fund_swap(db, &owner).await;
    let running = tokio::spawn(async move { swap(&owner).await });
    gate.reached().await;
    let (other, _) = swap_wallet(store.open().await).await;
    other.recover_incomplete_sagas().await.unwrap();
    let stored = db.get_proofs(None, None, Some(vec![State::Unspent]), None);
    let missing = stored
        .await
        .unwrap()
        .into_iter()
        .find(|proof| proof.proof.amount == Amount::from(4))
        .unwrap();
    db.update_proofs(vec![], vec![missing.y]).await.unwrap();
    match mint_state {
        Some(state) => client.set_proof_state(missing.y, state),
        None => client.set_check_state_response(Err(Error::Timeout)),
    }
    gate.open();

    let error = running.await.unwrap().unwrap_err();
    match mint_state {
        Some(_) => assert!(matches!(error, Error::ConcurrentUpdate)),
        None => assert!(matches!(error, Error::Timeout)),
    }
    (other, missing.y)
}

/// The missing proof becomes available, since the swap hands out none of them.
#[tokio::test]
async fn swap_with_some_proofs_stored_adds_the_missing_one() {
    let store = Store::new();
    let db = store.open().await;
    let (wallet, missing) = swap_with_some_proofs_stored(&db, &store, Some(State::Unspent)).await;

    assert_eq!(proof(&db, missing).await, (State::Unspent, None));
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(8));
}

/// It does not come back as spendable if it was spent.
#[tokio::test]
async fn swap_with_some_proofs_stored_does_not_revive_a_spent_one() {
    let store = Store::new();
    let db = store.open().await;
    let (wallet, missing) = swap_with_some_proofs_stored(&db, &store, Some(State::Spent)).await;

    assert_eq!(proof(&db, missing).await, (State::Spent, None));
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(4));
}

/// A swap that stops right after it found some of its proofs stored leaves
/// nothing locked.
#[tokio::test]
async fn swap_interrupted_with_some_proofs_stored_locks_nothing() {
    let store = Store::new();
    let db = store.open().await;
    let (wallet, _) = swap_with_some_proofs_stored(&db, &store, None).await;

    assert!(unowned(&db, State::Reserved).await.is_empty());
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(4));
}

/// Recovery finishes a swap of which only some proofs are stored, as after an
/// interrupted restore of the wallet.
#[tokio::test]
async fn recovery_completes_a_swap_with_some_proofs_stored() {
    let store = Store::new();
    let db = store.open().await;
    let (owner, owner_client) = swap_wallet(store.open().await).await;
    let input = fund_swap(&db, &owner).await;
    let interrupted = pause_swap(&owner_client);
    let worker = tokio::spawn(async move { swap(&owner).await });
    interrupted.reached().await;
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    let saga = db.get_incomplete_sagas().await.unwrap().remove(0);
    let inputs = db.get_proofs_by_ys(vec![input]).await.unwrap();
    let (first, _) = swap_wallet(store.open().await).await;
    first.recover_incomplete_sagas().await.unwrap();
    let missing = unowned(&db, State::Unspent).await.remove(0);
    db.update_proofs(inputs, vec![missing]).await.unwrap();
    db.add_saga(saga).await.unwrap();

    let (second, _) = swap_wallet(store.open().await).await;
    let report = second.recover_incomplete_sagas().await.unwrap();

    assert_eq!(report.recovered, 1);
    assert_eq!(proof(&db, missing).await, (State::Unspent, None));
    assert_eq!(second.total_balance().await.unwrap(), Amount::from(8));
}

/// A token of 5 sat that this wallet sent, with the proofs it is made of. 3 sat
/// stay in the wallet.
async fn own_token(db: &Db, wallet: &Wallet) -> (String, Vec<PublicKey>) {
    fund_swap(db, wallet).await;
    let prepared = wallet
        .prepare_send(Amount::from(5), Default::default())
        .await
        .unwrap();
    let token = prepared.confirm(None).await.unwrap();
    let ys = unowned(db, State::PendingSpent).await;
    assert_eq!(ys.len(), 2);
    (token.to_string(), ys)
}

/// Receiving a token of its own that is spent does not touch its proofs.
#[tokio::test]
async fn receiving_a_spent_token_of_its_own_keeps_it_spent() {
    let store = Store::new();
    let db = store.open().await;
    let wallet = signing_wallet_on(store.open().await).await;
    let (token, ys) = own_token(&db, &wallet).await;
    db.update_proofs_state(ys.clone(), State::Spent)
        .await
        .unwrap();

    let result = wallet.receive(&token, Default::default()).await;

    assert!(matches!(result, Err(Error::TokenAlreadySpent)));
    for y in ys {
        assert_eq!(proof(&db, y).await, (State::Spent, None));
    }
}

/// A token of its own stays handed out if receiving it fails.
#[tokio::test]
async fn failed_receive_of_its_own_token_keeps_it_handed_out() {
    let store = Store::new();
    let db = store.open().await;
    let (wallet, client) = swap_wallet(store.open().await).await;
    let (token, ys) = own_token(&db, &wallet).await;
    client.set_post_swap_response(Err(Error::DuplicateInputs));

    wallet
        .receive(&token, Default::default())
        .await
        .unwrap_err();

    for y in ys {
        assert_eq!(proof(&db, y).await, (State::PendingSpent, None));
    }
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(3));
}

/// The same if the receive is interrupted and recovery undoes it.
#[tokio::test]
async fn undone_receive_of_its_own_token_keeps_it_handed_out() {
    let store = Store::new();
    let db = store.open().await;
    let (wallet, client) = swap_wallet(store.open().await).await;
    let (token, ys) = own_token(&db, &wallet).await;
    let gate = pause_swap(&client);
    let receiving = tokio::spawn(async move { wallet.receive(&token, Default::default()).await });
    gate.reached().await;
    receiving.abort();
    assert!(receiving.await.unwrap_err().is_cancelled());

    let (restarted, client) = swap_wallet(store.open().await).await;
    client.set_post_swap_response(Err(Error::Timeout));
    restarted.recover_incomplete_sagas().await.unwrap();

    for y in ys {
        assert_eq!(proof(&db, y).await, (State::PendingSpent, None));
    }
    assert_eq!(restarted.total_balance().await.unwrap(), Amount::from(3));
}

/// A receive of its own token takes no proof that another send got meanwhile.
#[tokio::test]
async fn receive_of_its_own_token_keeps_the_proofs_of_a_newer_send() {
    let store = Store::new();
    let db = store.open().await;
    let wallet = signing_wallet_on(store.open().await).await;
    let (token, ys) = own_token(&db, &wallet).await;
    db.update_proofs_state(ys.clone(), State::Unspent)
        .await
        .unwrap();
    // The receive has read the proofs, but not reserved them yet.
    let (gated, reached, release) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::ProofReservation);
    let gate = Gate { reached, release };
    let receiver = signing_wallet_on(gated).await;
    let receiving = tokio::spawn(async move { receiver.receive(&token, Default::default()).await });
    gate.reached().await;
    let newer = send_amount(&wallet, 8).await.unwrap();
    gate.open();

    receiving.await.unwrap().unwrap_err();
    for y in ys {
        assert_eq!(proof(&db, y).await, (State::PendingSpent, Some(newer)));
    }
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::ZERO);
}

/// Proofs of its own token that were spendable are spendable again if the
/// receive fails or is undone, and nobody else can select them until then.
#[tokio::test]
async fn failed_receive_of_spendable_proofs_releases_them() {
    for interrupted in [false, true] {
        let store = Store::new();
        let db = store.open().await;
        let (wallet, client) = swap_wallet(store.open().await).await;
        let (token, ys) = own_token(&db, &wallet).await;
        db.update_proofs_state(ys.clone(), State::Unspent)
            .await
            .unwrap();
        let gate = pause_swap(&client);
        client.set_post_swap_response(Err(Error::DuplicateInputs));
        let receiving =
            tokio::spawn(async move { wallet.receive(&token, Default::default()).await });
        gate.reached().await;
        let (other, other_client) = swap_wallet(store.open().await).await;
        assert_eq!(other.total_balance().await.unwrap(), Amount::from(3));
        if interrupted {
            receiving.abort();
            assert!(receiving.await.unwrap_err().is_cancelled());
            other_client.set_post_swap_response(Err(Error::Timeout));
            other.recover_incomplete_sagas().await.unwrap();
        } else {
            gate.open();
            receiving.await.unwrap().unwrap_err();
        }

        for y in ys {
            assert_eq!(proof(&db, y).await.0, State::Unspent);
        }
        let sagas = db.get_incomplete_sagas().await.unwrap();
        assert!(!sagas
            .iter()
            .any(|saga| matches!(saga.data, OperationData::Receive(_))));
        other_client.set_post_swap_response(Err(Error::Timeout));
        send_amount(&other, 8).await.unwrap();
    }
}

/// An interrupted receive of its own token that the mint has processed is
/// finished by recovery. Recovering it once more does not bring back proofs
/// that were sent since.
async fn check_recovery_finishes_the_receive_of_its_own_token(metadata: HashMap<String, String>) {
    let store = Store::new();
    let db = store.open().await;
    let (wallet, client) = swap_wallet(store.open().await).await;
    let (token, ys) = own_token(&db, &wallet).await;
    let options = ReceiveOptions {
        metadata,
        ..Default::default()
    };
    let gate = pause_swap(&client);
    let receiving = tokio::spawn(async move { wallet.receive(&token, options).await });
    gate.reached().await;
    receiving.abort();
    assert!(receiving.await.unwrap_err().is_cancelled());
    let sagas = db.get_incomplete_sagas().await.unwrap();
    let is_receive = |data: &OperationData| matches!(data, OperationData::Receive(_));
    let saga = sagas.into_iter().find(|saga| is_receive(&saga.data));
    let saga = saga.unwrap();
    let transactions = db.list_transactions(None, None, None).await.unwrap();
    let mut transactions = transactions.into_iter();
    let pending = transactions
        .find(|transaction| transaction.saga_id == Some(saga.id))
        .unwrap();
    let transaction_id = pending.id();

    let restarted = signing_wallet_on(store.open().await).await;
    restarted.recover_incomplete_sagas().await.unwrap();
    for y in &ys {
        assert_eq!(proof(&db, *y).await.0, State::Spent);
    }
    let balance = restarted.total_balance().await.unwrap();
    assert!(balance > Amount::from(3));
    let completed = db.get_transaction(transaction_id).await.unwrap().unwrap();
    assert_eq!(completed.status, TransactionStatus::Completed);

    // As if recovery had stopped right after it stored the proofs.
    let sent = send_amount(&restarted, balance.into()).await.unwrap();
    db.add_transaction(pending).await.unwrap();
    db.add_saga(saga).await.unwrap();
    restarted.recover_incomplete_sagas().await.unwrap();

    assert_eq!(restarted.total_balance().await.unwrap(), Amount::ZERO);
    for proof in db.get_reserved_proofs(&sent).await.unwrap() {
        assert_eq!(proof.state, State::PendingSpent);
    }
}

#[tokio::test]
async fn recovery_finishes_the_receive_of_its_own_token() {
    check_recovery_finishes_the_receive_of_its_own_token(HashMap::new()).await;
}

/// The metadata of a receive can give its transaction an ID of its own.
#[tokio::test]
async fn recovery_finishes_the_receive_of_a_transaction_with_another_id() {
    let metadata = HashMap::from([("batch_quote_id".to_string(), "quote".to_string())]);
    check_recovery_finishes_the_receive_of_its_own_token(metadata).await;
}

/// Receiving a token once more does not take the proofs away from the first
/// receive, which recovery can still finish.
#[tokio::test]
async fn second_receive_of_a_token_leaves_the_first_recoverable() {
    let store = Store::new();
    let db = store.open().await;
    let (token, ys) = foreign_token().await;

    let (first, client) = swap_wallet(store.open().await).await;
    let gate = pause_swap(&client);
    let received = token.clone();
    let receiving = tokio::spawn(async move { first.receive(&received, Default::default()).await });
    gate.reached().await;
    receiving.abort();
    assert!(receiving.await.unwrap_err().is_cancelled());
    let owner = proof(&db, ys[0]).await;
    assert_eq!(owner.0, State::Pending);

    let (second, client) = swap_wallet(store.open().await).await;
    client.set_post_swap_response(Err(Error::TokenAlreadySpent));
    second
        .receive(&token, Default::default())
        .await
        .unwrap_err();
    for y in ys {
        assert_eq!(proof(&db, y).await, owner);
    }

    let restarted = signing_wallet_on(store.open().await).await;
    restarted.recover_incomplete_sagas().await.unwrap();
    assert!(restarted.total_balance().await.unwrap() > Amount::ZERO);
}

/// Recovery that saw a receive before its swap request leaves it alone once the
/// request is sent.
#[tokio::test]
async fn stale_recovery_keeps_the_inputs_of_a_requested_receive() {
    let store = Store::new();
    let db = store.open().await;
    let sender = signing_wallet_on(store.open().await).await;
    let (token, ys) = own_token(&db, &sender).await;
    db.update_proofs_state(ys.clone(), State::Unspent)
        .await
        .unwrap();

    // The receive has its proofs, but not sent its request yet.
    let (gated, reached, release) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::SagaUpdate);
    let before_request = Gate { reached, release };
    let (wallet, client) = swap_wallet(gated).await;
    let in_flight = pause_swap(&client);
    let receiving = tokio::spawn(async move { wallet.receive(&token, Default::default()).await });
    before_request.reached().await;
    let owner = proof(&db, ys[0]).await;
    assert_eq!(owner.0, State::Reserved);

    let (gated, reached, release) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::SagaSnapshot);
    let snapshot = Gate { reached, release };
    let recoverer = signing_wallet_on(gated).await;
    let recovery = tokio::spawn(async move { recoverer.recover_incomplete_sagas().await });
    snapshot.reached().await;
    before_request.open();
    in_flight.reached().await;
    snapshot.open();
    let report = recovery.await.unwrap().unwrap();

    assert_eq!(report.compensated, 0);
    for y in &ys {
        assert_eq!(proof(&db, *y).await, owner);
    }
    assert!(db.get_saga(&owner.1.unwrap()).await.unwrap().is_some());
    in_flight.open();
    receiving.await.unwrap().unwrap();
    for y in ys {
        assert_eq!(proof(&db, y).await.0, State::Spent);
    }
}

/// A token of 5 sat from another wallet, with the proofs it is made of.
async fn foreign_token() -> (String, Vec<PublicKey>) {
    let elsewhere = Store::new();
    let (sender, _) = swap_wallet_with_seed(elsewhere.open().await, [8; 64]).await;
    own_token(&elsewhere.open().await, &sender).await
}

/// A receive that recovery undid before it stored its proofs leaves none behind.
#[tokio::test]
async fn receive_undone_by_recovery_leaves_no_proof() {
    let store = Store::new();
    let db = store.open().await;
    let (token, _) = foreign_token().await;
    let (gated, reached, release) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::ProofInsert);
    let gate = Gate { reached, release };
    let wallet = signing_wallet_on(gated).await;
    let receiving = tokio::spawn(async move { wallet.receive(&token, Default::default()).await });
    gate.reached().await;
    let recoverer = signing_wallet_on(store.open().await).await;
    let report = recoverer.recover_incomplete_sagas().await.unwrap();
    assert_eq!(report.compensated, 1);
    gate.open();

    assert!(matches!(
        receiving.await.unwrap(),
        Err(Error::ConcurrentUpdate)
    ));
    let stored = db.get_proofs(None, None, None, None).await.unwrap();
    assert!(stored.is_empty());
}

/// Undoing a receive late does not remove the proofs of a newer one.
#[tokio::test]
async fn late_undo_of_a_receive_keeps_the_proofs_of_a_newer_one() {
    let store = Store::new();
    let db = store.open().await;
    let (token, ys) = foreign_token().await;
    // The first receive fails, and stalls while it undoes itself.
    let (gated, reached, release) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::ProofTransition);
    let gate = Gate { reached, release };
    let (first, client) = swap_wallet(gated).await;
    client.set_post_swap_response(Err(Error::DuplicateInputs));
    let received = token.clone();
    let failing = tokio::spawn(async move { first.receive(&received, Default::default()).await });
    gate.reached().await;

    // Recovery undoes it as well, and the token is received again.
    let (second, client) = swap_wallet(store.open().await).await;
    let report = second.recover_incomplete_sagas().await.unwrap();
    assert_eq!(report.compensated, 1);
    let in_flight = pause_swap(&client);
    let receiving = tokio::spawn(async move { second.receive(&token, Default::default()).await });
    in_flight.reached().await;
    let owner = proof(&db, ys[0]).await;
    assert_eq!(owner.0, State::Pending);
    gate.open();
    failing.await.unwrap().unwrap_err();

    for y in ys {
        assert_eq!(proof(&db, y).await, owner);
    }
    in_flight.open();
    receiving.await.unwrap().unwrap();
}

/// The mint refuses the request of an operation, but has answered the same one
/// from recovery. The inputs stay reserved until recovery is done, even if it
/// cannot finish on its first attempt.
async fn check_refused_request_is_left_to_recovery(receive: bool, recovery_fails: bool) {
    let store = Store::new();
    let db = store.open().await;
    let (wallet, client) = swap_wallet(store.open().await).await;
    let (inputs, token) = if receive {
        let (token, ys) = own_token(&db, &wallet).await;
        db.update_proofs_state(ys.clone(), State::Unspent)
            .await
            .unwrap();
        // Only the receive is left to recover, not the send of the token.
        for saga in db.get_incomplete_sagas().await.unwrap() {
            db.delete_saga(&saga.id).await.unwrap();
        }
        (ys, Some(token))
    } else {
        (vec![fund_swap(&db, &wallet).await], None)
    };
    client.set_post_swap_response(Err(Error::HttpError(
        Some(429),
        "too many requests".to_string(),
    )));
    let refused = pause_swap(&client);
    let running = tokio::spawn(async move {
        match token {
            Some(token) => wallet.receive(&token, Default::default()).await.map(|_| ()),
            None => swap(&wallet).await.map(|_| ()),
        }
    });
    refused.reached().await;

    let (recoverer, client) = swap_wallet(store.open().await).await;
    if recovery_fails {
        client.set_check_state_response(Err(Error::Timeout));
    }
    let answered = pause_swap(&client);
    let recovery = tokio::spawn(async move { recoverer.recover_incomplete_sagas().await });
    answered.reached().await;
    refused.open();
    running.await.unwrap().unwrap_err();

    let (state, operation_id) = proof(&db, inputs[0]).await;
    assert_eq!(state, State::Reserved);
    let operation_id = operation_id.unwrap();
    for y in &inputs {
        assert_eq!(proof(&db, *y).await, (state, Some(operation_id)));
    }
    answered.open();
    recovery.await.unwrap().unwrap();
    let saga = db.get_saga(&operation_id).await.unwrap();
    assert_eq!(saga.is_some(), recovery_fails);
    let next = signing_wallet_on(store.open().await).await;
    next.recover_incomplete_sagas().await.unwrap();

    for y in inputs {
        assert_eq!(proof(&db, y).await.0, State::Spent);
    }
    assert_eq!(next.total_balance().await.unwrap(), Amount::from(8));
    assert!(db.get_saga(&operation_id).await.unwrap().is_none());
}

#[tokio::test]
async fn refused_swap_is_left_to_recovery() {
    check_refused_request_is_left_to_recovery(false, false).await;
}

#[tokio::test]
async fn refused_swap_is_left_to_a_later_recovery() {
    check_refused_request_is_left_to_recovery(false, true).await;
}

#[tokio::test]
async fn refused_receive_is_left_to_recovery() {
    check_refused_request_is_left_to_recovery(true, false).await;
}

#[tokio::test]
async fn refused_receive_is_left_to_a_later_recovery() {
    check_refused_request_is_left_to_recovery(true, true).await;
}

/// Recovery that claimed a swap before the mint processed it does not release
/// the inputs afterwards.
#[tokio::test]
async fn recovery_keeps_the_inputs_of_a_swap_that_went_through() {
    let store = Store::new();
    let db = store.open().await;
    let (wallet, client) = swap_wallet(store.open().await).await;
    let input = fund_swap(&db, &wallet).await;
    let in_flight = pause_swap(&client);
    let running = tokio::spawn(async move { swap(&wallet).await });
    in_flight.reached().await;

    // Recovery gets no answer, and is told that the inputs are not spent.
    let (recoverer, client) = swap_wallet(store.open().await).await;
    client.set_post_swap_response(Err(Error::Timeout));
    let unanswered = pause_swap(&client);
    let recovery = tokio::spawn(async move { recoverer.recover_incomplete_sagas().await });
    unanswered.reached().await;
    in_flight.open();
    running.await.unwrap().unwrap();
    unanswered.open();
    let report = recovery.await.unwrap().unwrap();

    assert_eq!(report.compensated, 0);
    assert_eq!(proof(&db, input).await.0, State::Spent);
}

/// Proofs that a receive stores while recovery undoes it never become spendable.
#[tokio::test]
async fn receive_undone_while_it_stores_its_proofs_leaves_none() {
    let store = Store::new();
    let db = store.open().await;
    let (token, ys) = foreign_token().await;
    // Parks before it stores its proofs, and once more right after.
    let (inner, reached, release) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::ProofInsert);
    let before = Gate { reached, release };
    let (gated, reached, release) = GatedWalletDatabase::releasable(inner, GatedCall::SagaUpdate);
    let after = Gate { reached, release };
    let wallet = signing_wallet_on(gated).await;
    let receiving = tokio::spawn(async move { wallet.receive(&token, Default::default()).await });
    before.reached().await;

    // Recovery has read the proofs of the receive, which has none yet.
    let (gated, reached, release) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::ProofTransition);
    let undo = Gate { reached, release };
    let recoverer = signing_wallet_on(gated).await;
    let recovery = tokio::spawn(async move { recoverer.recover_incomplete_sagas().await });
    undo.reached().await;
    before.open();
    after.reached().await;
    undo.open();
    assert_eq!(recovery.await.unwrap().unwrap().compensated, 1);

    for y in ys {
        assert_eq!(proof(&db, y).await.0, State::Pending);
    }
    after.open();
    assert!(matches!(
        receiving.await.unwrap(),
        Err(Error::ConcurrentUpdate)
    ));
    let stored = db.get_proofs(None, None, None, None).await.unwrap();
    assert!(stored.is_empty());
}

/// Recovery completes every transaction of a receive, also if an older one
/// created another under the ID of the saga.
#[tokio::test]
async fn recovery_completes_every_transaction_of_a_receive() {
    let store = Store::new();
    let db = store.open().await;
    let (wallet, client) = swap_wallet(store.open().await).await;
    let (token, _) = own_token(&db, &wallet).await;
    let options = ReceiveOptions {
        metadata: HashMap::from([("batch_quote_id".to_string(), "quote".to_string())]),
        ..Default::default()
    };
    let gate = pause_swap(&client);
    let receiving = tokio::spawn(async move { wallet.receive(&token, options).await });
    gate.reached().await;
    receiving.abort();
    assert!(receiving.await.unwrap_err().is_cancelled());
    let transactions = db.list_transactions(None, None, None).await.unwrap();
    let mut second = transactions
        .into_iter()
        .find(|transaction| transaction.metadata.contains_key("batch_quote_id"))
        .unwrap();
    let saga_id = second.saga_id.unwrap();
    second.metadata.clear();
    db.add_transaction(second).await.unwrap();

    let restarted = signing_wallet_on(store.open().await).await;
    restarted.recover_incomplete_sagas().await.unwrap();

    let mut transactions = db.list_transactions(None, None, None).await.unwrap();
    transactions.retain(|transaction| transaction.saga_id == Some(saga_id));
    assert_eq!(transactions.len(), 2);
    for transaction in transactions {
        assert_eq!(transaction.status, TransactionStatus::Completed);
    }
}

/// Recovery during a receive leaves no second transaction, and none pending.
#[tokio::test]
async fn receive_undone_before_its_request_leaves_one_failed_transaction() {
    let store = Store::new();
    let db = store.open().await;
    let (token, _) = foreign_token().await;
    let (gated, reached, release) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::TransactionWrite);
    let gate = Gate { reached, release };
    let wallet = signing_wallet_on(gated).await;
    let options = ReceiveOptions {
        metadata: HashMap::from([("batch_quote_id".to_string(), "quote".to_string())]),
        ..Default::default()
    };
    let receiving = tokio::spawn(async move { wallet.receive(&token, options).await });
    gate.reached().await;
    let recoverer = signing_wallet_on(store.open().await).await;
    recoverer.recover_incomplete_sagas().await.unwrap();
    gate.open();
    receiving.await.unwrap().unwrap_err();

    let transactions = db.list_transactions(None, None, None).await.unwrap();
    assert_eq!(transactions.len(), 1);
    assert_eq!(transactions[0].status, TransactionStatus::Failed);
}

/// A receive that recovery undid at `undone_at`, and that then stops right after
/// it recorded its transaction, is undone by the next recovery.
async fn check_abandoned_receive_is_undone(undone_at: GatedCall) {
    let store = Store::new();
    let db = store.open().await;
    let (token, _) = foreign_token().await;
    let (inner, reached, release) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::SagaUpdate);
    let before_request = Gate { reached, release };
    let (gated, reached, release) = GatedWalletDatabase::releasable(inner, undone_at);
    let gate = Gate { reached, release };
    let wallet = signing_wallet_on(gated).await;
    let receiving = tokio::spawn(async move { wallet.receive(&token, Default::default()).await });
    gate.reached().await;
    let recoverer = signing_wallet_on(store.open().await).await;
    let report = recoverer.recover_incomplete_sagas().await.unwrap();
    assert_eq!(report.compensated, 1);
    gate.open();
    before_request.reached().await;
    receiving.abort();
    assert!(receiving.await.unwrap_err().is_cancelled());
    let recorded = db.list_transactions(None, None, None).await.unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].status, TransactionStatus::Pending);

    recoverer.recover_incomplete_sagas().await.unwrap();

    let transactions = db.list_transactions(None, None, None).await.unwrap();
    assert_eq!(transactions.len(), 1);
    assert_eq!(transactions[0].status, TransactionStatus::Failed);
    let stored = db.get_proofs(None, None, None, None).await.unwrap();
    assert!(stored.is_empty());
}

#[tokio::test]
async fn abandoned_receive_is_undone() {
    check_abandoned_receive_is_undone(GatedCall::TransactionWrite).await;
}

/// The same, if it stored its proofs after recovery had undone it.
#[tokio::test]
async fn abandoned_receive_leaves_no_proof() {
    check_abandoned_receive_is_undone(GatedCall::ProofInsert).await;
}

/// A receive that is still waiting for the mint is not taken for an abandoned one.
#[tokio::test]
async fn cleanup_leaves_a_running_receive_alone() {
    let store = Store::new();
    let db = store.open().await;
    let (token, _) = foreign_token().await;
    let (wallet, client) = swap_wallet(store.open().await).await;
    let gate = pause_swap(&client);
    let receiving = tokio::spawn(async move { wallet.receive(&token, Default::default()).await });
    gate.reached().await;
    let (recoverer, recovery_client) = swap_wallet(store.open().await).await;
    recovery_client.set_post_swap_response(Err(Error::Timeout));
    recovery_client.set_check_state_response(Err(Error::Timeout));
    let report = recoverer.recover_incomplete_sagas().await.unwrap();
    assert_eq!(report.skipped, 1);
    let transactions = db.list_transactions(None, None, None).await.unwrap();
    assert_eq!(transactions[0].status, TransactionStatus::Pending);
    gate.open();

    assert_eq!(receiving.await.unwrap().unwrap(), Amount::from(5));
    let transactions = db.list_transactions(None, None, None).await.unwrap();
    assert_eq!(transactions.len(), 1);
    assert_eq!(transactions[0].status, TransactionStatus::Completed);
}

/// Swap 8 sat for 5 sat to send, while something else stores the 2 sat output of
/// the change, as restoring the wallet does. Before that, recovery deletes the
/// saga of the swap if `undone`. Returns what the swap does. Its proofs to send
/// are always stored.
async fn run_swap_whose_change_is_stored(
    store: &Store,
    db: &Db,
    conditions: Option<SpendingConditions>,
    mint_answers: bool,
    undone: bool,
    record_fails: bool,
) -> Result<Option<Proofs>, Error> {
    let mut inner = store.open().await;
    if record_fails {
        inner = GatedWalletDatabase::releasable(inner, GatedCall::FailingLaterSagaInsert).0;
    }
    let (gated, reached, release) = GatedWalletDatabase::releasable(inner, GatedCall::ProofInsert);
    let gate = Gate { reached, release };
    let (wallet, client) = swap_wallet(gated).await;
    let input = fund_swap(db, &wallet).await;
    let request = pause_swap(&client);
    let swapping = tokio::spawn(async move {
        let inputs = wallet.get_unspent_proofs().await?;
        let amount = Some(Amount::from(5));
        let change_split = SplitTarget::Value(Amount::from(2));
        wallet
            .swap(amount, change_split, inputs, conditions, false, false)
            .await
    });
    request.reached().await;
    let saga = db.get_incomplete_sagas().await.unwrap().remove(0);
    let OperationData::Swap(data) = saga.data else {
        panic!("not a swap")
    };
    if undone {
        let (other, other_client) = swap_wallet(store.open().await).await;
        other_client.set_post_swap_response(Err(Error::Timeout));
        let report = other.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.compensated, 1);
    }
    request.open();
    gate.reached().await;

    let outputs = data.blinded_messages.unwrap();
    let change = outputs
        .iter()
        .find(|output| output.amount == Amount::from(2))
        .unwrap();
    let (start, end) = (data.counter_start.unwrap(), data.counter_end.unwrap());
    let secrets = PreMintSecrets::restore_batch(change.keyset_id, &[7; 64], start, end).unwrap();
    let derived = secrets
        .secrets
        .into_iter()
        .find(|secret| secret.blinded_message.blinded_secret == change.blinded_secret)
        .unwrap();
    let mut restored = test_proof_info(change.keyset_id, 2, test_mint_url()).proof;
    restored.secret = derived.secret;
    let restored =
        ProofInfo::new(restored, test_mint_url(), State::Unspent, CurrencyUnit::Sat).unwrap();
    let restored_y = restored.y;
    db.update_proofs(vec![restored], vec![]).await.unwrap();
    if !mint_answers {
        client.set_check_state_response(Err(Error::Timeout));
    }
    gate.open();

    let result = swapping.await.unwrap();
    let to_send = db.get_proofs(None, None, Some(vec![State::Reserved]), None);
    let to_send = to_send.await.unwrap();
    let total = Amount::try_sum(to_send.iter().map(|proof| proof.proof.amount)).unwrap();
    assert_eq!(total, Amount::from(5));
    assert_eq!(proof(db, restored_y).await, (State::Unspent, None));
    assert_eq!(proof(db, input).await.0, State::Spent);
    result
}

/// The same for a swap that succeeds. Returns the proofs to send.
async fn swap_whose_change_is_stored(
    store: &Store,
    db: &Db,
    conditions: Option<SpendingConditions>,
    mint_answers: bool,
    undone: bool,
) -> Proofs {
    let swap = run_swap_whose_change_is_stored(store, db, conditions, mint_answers, undone, false);
    let sent = swap.await.unwrap().unwrap();
    assert_eq!(sent.total_amount().unwrap(), Amount::from(5));
    let stored = db.get_proofs_by_ys(sent.ys().unwrap()).await.unwrap();
    assert_eq!(stored.len(), sent.len());
    assert!(stored.iter().all(|proof| proof.state == State::Reserved));
    sent
}

/// Locked proofs that only the caller of the swap can hand over still get there.
#[tokio::test]
async fn swap_whose_change_is_stored_hands_out_locked_proofs() {
    let store = Store::new();
    let db = store.open().await;
    let recipient = SecretKey::generate().public_key();
    let conditions = SpendingConditions::new_p2pk(recipient, None);
    swap_whose_change_is_stored(&store, &db, Some(conditions), true, false).await;

    let wallet = store.wallet().await;
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(3));
    assert!(db.get_incomplete_sagas().await.unwrap().is_empty());
}

/// Locked proofs are stored even if the record for recovery cannot be written.
/// The swap succeeds unless its change is in neither place.
#[tokio::test]
async fn swap_that_cannot_record_its_outputs_stores_locked_proofs() {
    let recipient = SecretKey::generate().public_key();
    let conditions = SpendingConditions::new_p2pk(recipient, None);
    for mint_answers in [true, false] {
        let store = Store::new();
        let db = store.open().await;
        let conditions = Some(conditions.clone());
        let result =
            run_swap_whose_change_is_stored(&store, &db, conditions, mint_answers, false, true)
                .await;

        let balance = store.wallet().await.total_balance().await.unwrap();
        if mint_answers {
            let sent = result.unwrap().unwrap();
            assert_eq!(sent.total_amount().unwrap(), Amount::from(5));
            assert_eq!(balance, Amount::from(3));
        } else {
            assert!(matches!(result, Err(Error::Timeout)));
            assert_eq!(balance, Amount::from(2));
        }
    }
}

/// If the rest of the change cannot be stored, recovery does it later, and does
/// not touch the proofs that were handed out.
async fn check_change_is_left_to_recovery(conditions: Option<SpendingConditions>, undone: bool) {
    let store = Store::new();
    let db = store.open().await;
    let sent = swap_whose_change_is_stored(&store, &db, conditions, false, undone).await;

    let (wallet, client) = swap_wallet(store.open().await).await;
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(2));
    recover_recorded_outputs(&db, &wallet, &client).await;

    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(3));
    let stored = db.get_proofs_by_ys(sent.ys().unwrap()).await.unwrap();
    assert!(stored.iter().all(|proof| proof.state == State::Reserved));
}

/// Recover the only saga left, for which the mint restores all outputs it lists.
async fn recover_recorded_outputs(db: &Db, wallet: &Wallet, client: &MockMintConnector) {
    let mut sagas = db.get_incomplete_sagas().await.unwrap();
    assert_eq!(sagas.len(), 1);
    let OperationData::Swap(data) = sagas.remove(0).data else {
        panic!("not a swap")
    };
    client.restore_with(&data.blinded_messages.unwrap());
    let report = wallet.recover_incomplete_sagas().await.unwrap();
    assert_eq!(report.recovered, 1);
    assert!(db.get_incomplete_sagas().await.unwrap().is_empty());
}

#[tokio::test]
async fn change_that_a_swap_could_not_store_is_left_to_recovery() {
    check_change_is_left_to_recovery(None, false).await;
}

#[tokio::test]
async fn change_of_an_undone_swap_is_left_to_recovery() {
    check_change_is_left_to_recovery(None, true).await;
}

/// Recovery cannot rebuild the locked proofs, but does not need them.
#[tokio::test]
async fn change_of_a_swap_with_locked_proofs_is_left_to_recovery() {
    let recipient = SecretKey::generate().public_key();
    let conditions = SpendingConditions::new_p2pk(recipient, None);
    check_change_is_left_to_recovery(Some(conditions.clone()), false).await;
    check_change_is_left_to_recovery(Some(conditions), true).await;
}

/// The same for a swap that fails, as its proofs to send are partly stored.
#[tokio::test]
async fn proofs_that_a_failed_swap_could_not_store_are_left_to_recovery() {
    let store = Store::new();
    let db = store.open().await;
    let (_, missing) = swap_with_some_proofs_stored(&db, &store, None).await;

    let (wallet, client) = swap_wallet(store.open().await).await;
    recover_recorded_outputs(&db, &wallet, &client).await;

    assert_eq!(proof(&db, missing).await, (State::Unspent, None));
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(8));
}

/// A swap that hands out no proofs succeeds if recovery has stored its outputs.
#[tokio::test]
async fn swap_without_proofs_to_send_succeeds_if_recovery_was_first() {
    let store = Store::new();
    let db = store.open().await;
    let (owner, client) = swap_wallet(store.open().await).await;
    fund_swap(&db, &owner).await;
    let gate = pause_swap(&client);
    let swapping = tokio::spawn(async move {
        let inputs = owner.get_unspent_proofs().await?;
        owner
            .swap(None, Default::default(), inputs, None, false, false)
            .await
    });
    gate.reached().await;
    let (other, _) = swap_wallet(store.open().await).await;
    assert_eq!(other.recover_incomplete_sagas().await.unwrap().recovered, 1);
    gate.open();

    assert!(swapping.await.unwrap().unwrap().is_none());
    assert_eq!(other.total_balance().await.unwrap(), Amount::from(8));
}

/// A receive of an older version that stopped after its request, but before it
/// recorded a transaction.
async fn interrupted_receive_without_transaction(store: &Store, db: &Db) {
    let (token, _) = foreign_token().await;
    let (wallet, client) = swap_wallet(store.open().await).await;
    let request = pause_swap(&client);
    let receiving = tokio::spawn(async move { wallet.receive(&token, Default::default()).await });
    request.reached().await;
    receiving.abort();
    assert!(receiving.await.unwrap_err().is_cancelled());
    let recorded = db.list_transactions(None, None, None).await.unwrap();
    db.remove_transaction(recorded[0].id()).await.unwrap();
}

/// One completed transaction, and the received proofs once.
async fn assert_received_once(db: &Db, wallet: &Wallet) {
    let transactions = db.list_transactions(None, None, None).await.unwrap();
    assert_eq!(transactions.len(), 1);
    assert_eq!(transactions[0].status, TransactionStatus::Completed);
    assert_eq!(transactions[0].amount, Amount::from(5));
    assert!(db.get_incomplete_sagas().await.unwrap().is_empty());
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(5));
}

/// A recovery that stalls before it records the transaction, and stops right
/// after, does not make the receive another one completed look abandoned.
#[tokio::test]
async fn stalled_recovery_keeps_the_status_of_a_completed_receive() {
    let store = Store::new();
    let db = store.open().await;
    interrupted_receive_without_transaction(&store, &db).await;

    let (inner, reached, release) =
        GatedWalletDatabase::releasable(store.open().await, GatedCall::ProofInsert);
    let before_store = Gate { reached, release };
    let (gated, reached, release) =
        GatedWalletDatabase::releasable(inner, GatedCall::TransactionWrite);
    let before_record = Gate { reached, release };
    let stalled = signing_wallet_on(gated).await;
    let recovery = tokio::spawn(async move { stalled.recover_incomplete_sagas().await });
    before_record.reached().await;
    let other = signing_wallet_on(store.open().await).await;
    assert_eq!(other.recover_incomplete_sagas().await.unwrap().recovered, 1);
    assert_received_once(&db, &other).await;
    before_record.open();
    before_store.reached().await;
    recovery.abort();
    assert!(recovery.await.unwrap_err().is_cancelled());

    other.recover_incomplete_sagas().await.unwrap();
    assert_received_once(&db, &other).await;
}
