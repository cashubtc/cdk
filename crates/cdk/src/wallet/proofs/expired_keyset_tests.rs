//! Proofs on an expired keyset are unspendable, so the wallet must exclude them
//! from selection, listings, and balances while still reconciling them with the mint.
use std::collections::HashMap;
use std::sync::Arc;

use cdk_common::database::WalletDatabase;
use cdk_common::wallet::{ProofInfo, Transaction, TransactionDirection, TransactionStatus};

use crate::nuts::{
    CheckStateResponse, CurrencyUnit, KeySet, KeySetInfo, ProofId, ProofState, ProofsMethods, State,
};
use crate::wallet::melt::saga::MeltSaga;
use crate::wallet::send::saga::SendSaga;
use crate::wallet::send::SendOptions;
use crate::wallet::test_utils::{
    create_test_db, create_test_wallet_with_mock, make_expired_keyset, make_inactive_keyset,
    test_keyset, test_melt_quote, test_mint_url, test_proof_info, MockMintConnector,
};
use crate::{Amount, Wallet};

const ACTIVE_AMOUNT: u64 = 8;
const INACTIVE_AMOUNT: u64 = 4;
const EXPIRED_AMOUNT: u64 = 16;

fn info(keyset: &KeySet, active: bool) -> KeySetInfo {
    KeySetInfo {
        id: keyset.id,
        unit: keyset.unit.clone(),
        active,
        input_fee_ppk: keyset.input_fee_ppk,
        final_expiry: keyset.final_expiry,
        hybrid: None,
    }
}

struct Fixture {
    wallet: Wallet,
    client: Arc<MockMintConnector>,
    db: Arc<dyn WalletDatabase<cdk_common::database::Error> + Send + Sync>,
    active: KeySet,
    inactive: KeySet,
    expired: KeySet,
}

impl Fixture {
    /// Builds a wallet holding one unspent proof on an active keyset, one on an
    /// inactive but unexpired keyset, and one on an expired keyset.
    async fn new() -> Self {
        Self::with_expired_keyset(true).await
    }

    async fn with_expired_keyset(include_expired: bool) -> Self {
        let db = create_test_db().await;
        let client = Arc::new(MockMintConnector::new());

        let active = test_keyset();
        let inactive = make_inactive_keyset();
        let expired = make_expired_keyset();

        let mut mint_keysets = vec![active.clone(), inactive.clone()];
        let mut keysets = vec![info(&active, true), info(&inactive, false)];
        let mut proofs = vec![
            test_proof_info(active.id, ACTIVE_AMOUNT, test_mint_url()),
            test_proof_info(inactive.id, INACTIVE_AMOUNT, test_mint_url()),
        ];
        if include_expired {
            mint_keysets.push(expired.clone());
            keysets.push(info(&expired, false));
            proofs.push(test_proof_info(expired.id, EXPIRED_AMOUNT, test_mint_url()));
        }

        client.set_mint_keys_response(Ok(mint_keysets));
        let wallet = create_test_wallet_with_mock(db.clone(), client.clone()).await;

        db.add_mint(test_mint_url(), None).await.unwrap();
        db.add_mint_keysets(test_mint_url(), keysets).await.unwrap();
        db.add_keys(active.clone()).await.unwrap();
        db.add_keys(inactive.clone()).await.unwrap();
        if include_expired {
            db.add_keys(expired.clone()).await.unwrap();
        }
        db.update_proofs(proofs, vec![]).await.unwrap();

        Self {
            wallet,
            client,
            db,
            active,
            inactive,
            expired,
        }
    }

    async fn set_state(&self, keyset_id: crate::nuts::Id, state: State) {
        let mut stored: Vec<ProofInfo> = self
            .db
            .get_proofs(None, None, None, None)
            .await
            .unwrap()
            .into_iter()
            .filter(|p| p.proof.keyset_id == keyset_id)
            .collect();
        for proof in stored.iter_mut() {
            proof.state = state;
        }
        self.db.update_proofs(stored, vec![]).await.unwrap();
    }
}

#[tokio::test]
async fn unspent_proofs_exclude_expired_keysets_and_keep_inactive_ones() {
    let fixture = Fixture::new().await;

    let proofs = fixture.wallet.get_unspent_proofs().await.unwrap();

    let ids: Vec<_> = proofs.iter().map(|p| p.keyset_id).collect();
    assert!(ids.contains(&fixture.active.id));
    assert!(ids.contains(&fixture.inactive.id));
    assert!(!ids.contains(&fixture.expired.id));
}

#[tokio::test]
async fn total_balance_excludes_expired_keysets() {
    let fixture = Fixture::new().await;

    let balance = fixture.wallet.total_balance().await.unwrap();

    assert_eq!(balance, Amount::from(ACTIVE_AMOUNT + INACTIVE_AMOUNT));
    assert_eq!(
        balance,
        fixture
            .wallet
            .get_unspent_proofs()
            .await
            .unwrap()
            .total_amount()
            .unwrap()
    );
}

#[tokio::test]
async fn total_balance_sums_everything_when_no_keyset_is_expired() {
    let fixture = Fixture::with_expired_keyset(false).await;

    let balance = fixture.wallet.total_balance().await.unwrap();

    assert_eq!(balance, Amount::from(ACTIVE_AMOUNT + INACTIVE_AMOUNT));
}

#[tokio::test]
async fn total_expired_balance_reports_the_stranded_amount() {
    let fixture = Fixture::new().await;

    assert_eq!(
        fixture.wallet.total_expired_balance().await.unwrap(),
        Amount::from(EXPIRED_AMOUNT)
    );
}

#[tokio::test]
async fn total_expired_balance_is_zero_without_an_expired_keyset() {
    let fixture = Fixture::with_expired_keyset(false).await;

    assert_eq!(
        fixture.wallet.total_expired_balance().await.unwrap(),
        Amount::ZERO
    );
}

#[tokio::test]
async fn get_all_proofs_with_returns_expired_keysets_too() {
    let fixture = Fixture::new().await;

    let proofs = fixture
        .wallet
        .get_all_proofs_with(None, None)
        .await
        .unwrap();

    assert_eq!(proofs.len(), 3);
    assert_eq!(
        proofs.total_amount().unwrap(),
        Amount::from(ACTIVE_AMOUNT + INACTIVE_AMOUNT + EXPIRED_AMOUNT)
    );
}

#[tokio::test]
async fn total_expired_balance_ignores_pending_spent_proofs() {
    let fixture = Fixture::new().await;
    fixture
        .set_state(fixture.expired.id, State::PendingSpent)
        .await;

    assert_eq!(
        fixture.wallet.total_expired_balance().await.unwrap(),
        Amount::ZERO
    );
}

#[tokio::test]
async fn balances_partition_the_stored_proofs() {
    let fixture = Fixture::new().await;
    fixture
        .set_state(fixture.inactive.id, State::Reserved)
        .await;
    fixture.set_state(fixture.expired.id, State::Pending).await;

    let total = fixture.wallet.total_balance().await.unwrap()
        + fixture.wallet.total_pending_balance().await.unwrap()
        + fixture.wallet.total_reserved_balance().await.unwrap()
        + fixture.wallet.total_expired_balance().await.unwrap();

    assert_eq!(
        total,
        Amount::from(ACTIVE_AMOUNT + INACTIVE_AMOUNT + EXPIRED_AMOUNT)
    );
}

#[tokio::test]
async fn pending_and_reserved_listings_exclude_expired_keysets() {
    let fixture = Fixture::new().await;
    fixture.set_state(fixture.active.id, State::Pending).await;
    fixture.set_state(fixture.expired.id, State::Pending).await;

    let pending = fixture.wallet.get_pending_proofs().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].keyset_id, fixture.active.id);
    assert_eq!(
        fixture.wallet.total_pending_balance().await.unwrap(),
        Amount::from(ACTIVE_AMOUNT)
    );

    fixture.set_state(fixture.expired.id, State::Reserved).await;
    assert!(fixture
        .wallet
        .get_reserved_proofs()
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        fixture.wallet.total_reserved_balance().await.unwrap(),
        Amount::ZERO
    );
}

#[tokio::test]
async fn a_wallet_with_no_cached_keysets_still_reports_a_balance() {
    let db = create_test_db().await;
    let client = Arc::new(MockMintConnector::new());
    let wallet = create_test_wallet_with_mock(db, client).await;

    assert_eq!(wallet.total_balance().await.unwrap(), Amount::ZERO);
    assert!(wallet.get_unspent_proofs().await.unwrap().is_empty());
}

#[tokio::test]
async fn expired_keyset_ids_are_scoped_to_wallet_unit() {
    let fixture = Fixture::with_expired_keyset(false).await;

    let mut expired_usd = make_expired_keyset();
    expired_usd.unit = CurrencyUnit::Usd;
    expired_usd.id = crate::nuts::Id::v2_from_data(
        &expired_usd.keys,
        &expired_usd.unit,
        expired_usd.input_fee_ppk,
        expired_usd.final_expiry,
    );

    fixture
        .db
        .add_mint_keysets(test_mint_url(), vec![info(&expired_usd, false)])
        .await
        .unwrap();

    assert!(
        fixture
            .wallet
            .expired_keyset_ids()
            .await
            .unwrap()
            .is_empty(),
        "an expired USD keyset must not appear in a Sat wallet's expired_keyset_ids"
    );
}

#[tokio::test]
async fn send_prepare_excludes_expired_proofs_and_prioritizes_inactive_ones() {
    let fixture = Fixture::new().await;

    // 16 sats is only reachable by including the expired proof; prepare must refuse it.
    let err = SendSaga::new(&fixture.wallet)
        .prepare(Amount::from(EXPIRED_AMOUNT), SendOptions::default())
        .await
        .expect_err("expired proofs must not be selected for send");
    assert!(
        matches!(err, crate::Error::InsufficientFunds),
        "expected InsufficientFunds, got {err:?}"
    );

    // 4 sats can be covered by the inactive-but-unexpired proof, which stays prioritized.
    let prepared = SendSaga::new(&fixture.wallet)
        .prepare(Amount::from(INACTIVE_AMOUNT), SendOptions::default())
        .await
        .expect("inactive but unexpired proof must remain spendable");
    assert_eq!(prepared.proofs_to_send().len(), 1);
    assert_eq!(prepared.proofs_to_send()[0].keyset_id, fixture.inactive.id);
}

#[tokio::test]
async fn melt_prepare_excludes_expired_proofs() {
    let fixture = Fixture::new().await;

    let mut quote = test_melt_quote();
    quote.amount = Amount::from(EXPIRED_AMOUNT);
    quote.fee_reserve = Amount::ZERO;
    let quote_id = quote.id.clone();
    fixture.db.add_melt_quote(quote).await.unwrap();

    let err = MeltSaga::new(&fixture.wallet)
        .prepare(&quote_id, HashMap::new())
        .await
        .map(|_| ())
        .expect_err("expired proofs must not be selected for melt");
    assert!(
        matches!(err, crate::Error::InsufficientFunds),
        "expected InsufficientFunds, got {err:?}"
    );
}

#[tokio::test]
async fn pending_expired_proofs_are_still_reconciled_with_the_mint() {
    let fixture = Fixture::new().await;
    let mut still_pending_expired =
        test_proof_info(fixture.expired.id, EXPIRED_AMOUNT, test_mint_url());
    still_pending_expired.state = State::Pending;
    let still_pending_expired_y = still_pending_expired.y;
    fixture
        .db
        .update_proofs(vec![still_pending_expired], vec![])
        .await
        .unwrap();

    fixture.set_state(fixture.active.id, State::Pending).await;
    fixture.set_state(fixture.expired.id, State::Pending).await;

    let stored = fixture.db.get_proofs(None, None, None, None).await.unwrap();
    let spent_expired_y: ProofId = stored
        .iter()
        .find(|p| p.proof.keyset_id == fixture.expired.id && p.y != still_pending_expired_y)
        .map(|p| p.y)
        .unwrap();
    let active_y: ProofId = stored
        .iter()
        .find(|p| p.proof.keyset_id == fixture.active.id)
        .map(|p| p.y)
        .unwrap();

    fixture
        .client
        .set_check_state_response(Ok(CheckStateResponse {
            states: vec![
                ProofState {
                    y: spent_expired_y,
                    state: State::Spent,
                    witness: None,
                    input_digest: None,
                },
                ProofState {
                    y: still_pending_expired_y,
                    state: State::Pending,
                    witness: None,
                    input_digest: None,
                },
                ProofState {
                    y: active_y,
                    state: State::Pending,
                    witness: None,
                    input_digest: None,
                },
            ],
        }));

    let remaining = fixture.wallet.check_all_pending_proofs().await.unwrap();

    assert_eq!(remaining, Amount::from(ACTIVE_AMOUNT));
    assert_eq!(
        remaining,
        fixture.wallet.total_pending_balance().await.unwrap()
    );
    let left = fixture.db.get_proofs(None, None, None, None).await.unwrap();
    assert!(!left.iter().any(|p| p.y == spent_expired_y));
    assert!(left.iter().any(|p| p.y == still_pending_expired_y));
}

#[tokio::test]
async fn reverting_a_legacy_transaction_reconciles_expired_proofs() {
    let fixture = Fixture::new().await;
    fixture
        .set_state(fixture.expired.id, State::PendingSpent)
        .await;

    let stored = fixture.db.get_proofs(None, None, None, None).await.unwrap();
    let expired = stored
        .iter()
        .find(|p| p.proof.keyset_id == fixture.expired.id)
        .unwrap();

    let transaction = Transaction {
        mint_url: test_mint_url(),
        direction: TransactionDirection::Outgoing,
        amount: Amount::from(EXPIRED_AMOUNT),
        fee: Amount::ZERO,
        unit: CurrencyUnit::Sat,
        ys: vec![expired.y],
        timestamp: 0,
        memo: None,
        metadata: HashMap::new(),
        quote_id: None,
        payment_request: None,
        payment_proof: None,
        payment_method: None,
        saga_id: None,
        status: TransactionStatus::Pending,
    };
    let transaction_id = transaction.id();
    fixture.db.add_transaction(transaction).await.unwrap();

    fixture
        .client
        .set_check_state_response(Ok(CheckStateResponse {
            states: vec![ProofState {
                y: expired.y,
                state: State::Spent,
                witness: None,
                input_digest: None,
            }],
        }));

    fixture
        .wallet
        .revert_transaction(transaction_id)
        .await
        .unwrap();

    let left = fixture.db.get_proofs(None, None, None, None).await.unwrap();
    assert!(
        !left.iter().any(|p| p.y == expired.y),
        "the expired proof the mint reported spent should have been removed"
    );
}
