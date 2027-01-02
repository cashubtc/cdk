//! Regression tests for melt rollback and recovery saga deletion failures.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cdk_common::database::mint::{
    Acquired, CompletedOperationsDatabase, CompletedOperationsTransaction, LockedMeltQuotes,
    MeltRequestInfo, ProofsDatabase, ProofsTransaction, QuotesDatabase, QuotesTransaction,
    SagaDatabase, SagaTransaction, SignaturesDatabase, SignaturesTransaction,
};
use cdk_common::database::{
    self, DbTransactionFinalizer, DynMintDatabase, DynMintTransaction, KVStoreDatabase,
    KVStoreTransaction, MintDatabase, MintTransaction,
};
use cdk_common::melt::MeltQuoteRequest;
use cdk_common::mint::{
    MeltFinalizationData, MeltQuote, MeltSagaState, MintQuote, Operation, OperationKind,
    ProofsWithState, Saga, SagaStateEnum,
};
use cdk_common::nut00::KnownMethod;
use cdk_common::nuts::nut17::Kind;
use cdk_common::nuts::{
    BlindSignature, BlindedMessage, CurrencyUnit, Id, MeltQuoteBolt11Request,
    MeltQuoteBolt11Response, MeltQuoteState, MeltRequest, NotificationPayload, PaymentMethod,
    Proof, Proofs, ProofsMethods, PublicKey, State,
};
use cdk_common::payment::{MakePaymentResponse, PaymentIdentifier};
use cdk_common::pub_sub::ActiveSubscription;
use cdk_common::subscription::{Params, SubId};
use cdk_common::{Amount, QuoteId};
use cdk_fake_wallet::{create_fake_invoice, FakeInvoiceDescription};
use uuid::Uuid;

use crate::mint::melt::melt_saga::MeltSaga;
use crate::mint::melt::shared;
use crate::mint::subscription::{MintPubSubSpec, PubSubManager};
use crate::test_helpers::mint::{create_test_blinded_messages, create_test_mint, mint_test_proofs};

#[derive(Debug, Default)]
struct FaultCounters {
    fail_delete_saga_remaining: AtomicUsize,
    fail_commit_remaining: AtomicUsize,
    fail_rollback_remaining: AtomicUsize,
    fail_get_blind_signatures_and_secret_remaining: AtomicUsize,
    delete_saga_calls: AtomicUsize,
    commit_calls: AtomicUsize,
    rollback_calls: AtomicUsize,
    update_melt_quote_state_calls: AtomicUsize,
    update_proofs_state_calls: AtomicUsize,
    add_blind_signatures_calls: AtomicUsize,
    add_completed_operation_calls: AtomicUsize,
}

impl FaultCounters {
    fn reset_observations(&self) {
        self.delete_saga_calls.store(0, Ordering::SeqCst);
        self.commit_calls.store(0, Ordering::SeqCst);
        self.rollback_calls.store(0, Ordering::SeqCst);
        self.update_melt_quote_state_calls
            .store(0, Ordering::SeqCst);
        self.update_proofs_state_calls.store(0, Ordering::SeqCst);
        self.add_blind_signatures_calls.store(0, Ordering::SeqCst);
        self.add_completed_operation_calls
            .store(0, Ordering::SeqCst);
    }

    fn take_failure(counter: &AtomicUsize) -> bool {
        loop {
            let current = counter.load(Ordering::SeqCst);
            if current == 0 {
                return false;
            }
            if counter
                .compare_exchange(current, current - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return true;
            }
        }
    }

    fn assert_no_settlement_writes(&self) {
        assert_eq!(self.update_melt_quote_state_calls.load(Ordering::SeqCst), 0);
        assert_eq!(self.update_proofs_state_calls.load(Ordering::SeqCst), 0);
        assert_eq!(self.add_blind_signatures_calls.load(Ordering::SeqCst), 0);
        assert_eq!(self.add_completed_operation_calls.load(Ordering::SeqCst), 0);
    }
}

/// Delegating `MintDatabase` wrapper that injects `delete_saga` / `commit` /
/// `rollback` / change-read failures and enforces PostgreSQL-style
/// aborted-transaction semantics: once a statement fails inside a transaction,
/// `commit()` returns an error until the transaction is explicitly rolled back.
struct FaultInjectingMintDb {
    inner: DynMintDatabase,
    counters: Arc<FaultCounters>,
}

impl FaultInjectingMintDb {
    fn wrap(inner: DynMintDatabase) -> (DynMintDatabase, Arc<FaultCounters>) {
        let counters = Arc::new(FaultCounters::default());
        let db: DynMintDatabase = Arc::new(Self {
            inner,
            counters: Arc::clone(&counters),
        });
        (db, counters)
    }
}

struct FaultInjectingMintTx {
    inner: DynMintTransaction,
    counters: Arc<FaultCounters>,
    aborted: bool,
}

impl FaultInjectingMintTx {
    fn check_not_aborted(&self) -> Result<(), database::Error> {
        if self.aborted {
            Err(database::Error::Internal(
                "current transaction is aborted, commands ignored until end of transaction block"
                    .to_string(),
            ))
        } else {
            Ok(())
        }
    }
}

macro_rules! delegate_tx_impl {
    (
        impl $trait:ident $(<$($gen:ty),*>)? for FaultInjectingMintTx {
            $(type Err = $assoc_err:ty;)?
            $(extra { $($custom:item)* })?
            $(async fn $name:ident(&mut self $(, $arg:ident : $ty:ty)*) -> Result<$ret:ty, $err:ty>;)*
        }
    ) => {
        #[async_trait]
        impl $trait $(<$($gen),*>)? for FaultInjectingMintTx {
            $(type Err = $assoc_err;)?
            $($($custom)*)?
            $(
                async fn $name(&mut self $(, $arg: $ty)*) -> Result<$ret, $err> {
                    self.check_not_aborted()?;
                    self.inner.$name($($arg),*).await
                }
            )*
        }
    };
}

macro_rules! delegate_db_impl {
    (
        impl $trait:ident $(<$($gen:ty),*>)? for FaultInjectingMintDb {
            $(type Err = $assoc_err:ty;)?
            $(extra { $($custom:item)* })?
            $(async fn $name:ident(&self $(, $arg:ident : $ty:ty)*) -> Result<$ret:ty, $err:ty>;)*
        }
    ) => {
        #[async_trait]
        impl $trait $(<$($gen),*>)? for FaultInjectingMintDb {
            $(type Err = $assoc_err;)?
            $($($custom)*)?
            $(
                async fn $name(&self $(, $arg: $ty)*) -> Result<$ret, $err> {
                    self.inner.$name($($arg),*).await
                }
            )*
        }
    };
}

#[async_trait]
impl DbTransactionFinalizer for FaultInjectingMintTx {
    type Err = database::Error;

    async fn commit(self: Box<Self>) -> Result<(), Self::Err> {
        if self.aborted {
            let _ = self.inner.rollback().await;
            return Err(database::Error::Internal(
                "cannot commit an aborted transaction".to_string(),
            ));
        }
        if FaultCounters::take_failure(&self.counters.fail_commit_remaining) {
            let _ = self.inner.rollback().await;
            return Err(database::Error::Internal(
                "injected commit failure".to_string(),
            ));
        }
        self.counters.commit_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.commit().await
    }

    async fn rollback(self: Box<Self>) -> Result<(), Self::Err> {
        self.counters.rollback_calls.fetch_add(1, Ordering::SeqCst);
        let res = self.inner.rollback().await;
        if FaultCounters::take_failure(&self.counters.fail_rollback_remaining) {
            return Err(database::Error::Internal(
                "injected rollback failure".to_string(),
            ));
        }
        res
    }
}

delegate_tx_impl! {
    impl QuotesTransaction for FaultInjectingMintTx {
        type Err = database::Error;
        extra {
            async fn update_melt_quote_state(
                &mut self,
                quote: &mut Acquired<MeltQuote>,
                new_state: MeltQuoteState,
                payment_proof: Option<String>,
            ) -> Result<MeltQuoteState, Self::Err> {
                self.check_not_aborted()?;
                self.counters
                    .update_melt_quote_state_calls
                    .fetch_add(1, Ordering::SeqCst);
                self.inner
                    .update_melt_quote_state(quote, new_state, payment_proof)
                    .await
            }
        }
        async fn add_melt_request(&mut self, quote_id: &QuoteId, inputs_amount: Amount<CurrencyUnit>, inputs_fee: Amount<CurrencyUnit>) -> Result<(), Self::Err>;
        async fn add_blinded_messages(&mut self, quote_id: Option<&QuoteId>, blinded_messages: &[BlindedMessage], operation: &Operation) -> Result<(), Self::Err>;
        async fn delete_blinded_messages(&mut self, blinded_secrets: &[PublicKey]) -> Result<(), Self::Err>;
        async fn get_melt_request_and_blinded_messages(&mut self, quote_id: &QuoteId) -> Result<Option<MeltRequestInfo>, Self::Err>;
        async fn delete_melt_request(&mut self, quote_id: &QuoteId) -> Result<(), Self::Err>;
        async fn get_mint_quote(&mut self, quote_id: &QuoteId) -> Result<Option<Acquired<MintQuote>>, Self::Err>;
        async fn get_mint_quotes_by_ids(&mut self, quote_ids: &[QuoteId]) -> Result<Vec<Option<Acquired<MintQuote>>>, Self::Err>;
        async fn add_mint_quote(&mut self, quote: MintQuote) -> Result<Acquired<MintQuote>, Self::Err>;
        async fn update_mint_quote(&mut self, quote: &mut Acquired<MintQuote>) -> Result<(), Self::Err>;
        async fn get_melt_quote(&mut self, quote_id: &QuoteId) -> Result<Option<Acquired<MeltQuote>>, Self::Err>;
        async fn add_melt_quote(&mut self, quote: MeltQuote) -> Result<(), Self::Err>;
        async fn get_melt_quotes_by_request_lookup_id(&mut self, request_lookup_id: &PaymentIdentifier) -> Result<Vec<Acquired<MeltQuote>>, Self::Err>;
        async fn lock_melt_quote_and_related(&mut self, quote_id: &QuoteId) -> Result<LockedMeltQuotes, Self::Err>;
        async fn update_melt_quote_request_lookup_id(&mut self, quote: &mut Acquired<MeltQuote>, new_request_lookup_id: &PaymentIdentifier) -> Result<(), Self::Err>;
        async fn unlock_melt_quote(&mut self, quote_id: &QuoteId, lock_token: &str) -> Result<bool, Self::Err>;
        async fn force_unlock_melt_quote(&mut self, quote_id: &QuoteId) -> Result<bool, Self::Err>;
        async fn melt_lease_time(&mut self) -> Result<u64, Self::Err>;
        async fn claim_melt_quote_lease(&mut self, quote_id: &QuoteId, lock_token: &str, lease_seconds: u64) -> Result<Option<MeltQuote>, Self::Err>;
        async fn renew_melt_quote_lease(&mut self, quote_id: &QuoteId, lock_token: &str, lease_seconds: u64) -> Result<bool, Self::Err>;
        async fn get_mint_quote_by_request(&mut self, request: &str) -> Result<Option<Acquired<MintQuote>>, Self::Err>;
        async fn get_mint_quote_by_request_lookup_id(&mut self, request_lookup_id: &PaymentIdentifier) -> Result<Option<Acquired<MintQuote>>, Self::Err>;
    }
}

delegate_tx_impl! {
    impl SignaturesTransaction for FaultInjectingMintTx {
        type Err = database::Error;
        extra {
            async fn add_blind_signatures(
                &mut self,
                blinded_messages: &[PublicKey],
                blind_signatures: &[BlindSignature],
                quote_id: Option<QuoteId>,
            ) -> Result<(), Self::Err> {
                self.check_not_aborted()?;
                self.counters
                    .add_blind_signatures_calls
                    .fetch_add(1, Ordering::SeqCst);
                self.inner
                    .add_blind_signatures(blinded_messages, blind_signatures, quote_id)
                    .await
            }
        }
        async fn get_blind_signatures(&mut self, blinded_messages: &[PublicKey]) -> Result<Vec<Option<BlindSignature>>, Self::Err>;
    }
}

delegate_tx_impl! {
    impl ProofsTransaction for FaultInjectingMintTx {
        type Err = database::Error;
        extra {
            async fn update_proofs_state(
                &mut self,
                proofs: &mut Acquired<ProofsWithState>,
                new_state: State,
            ) -> Result<(), Self::Err> {
                self.check_not_aborted()?;
                self.counters
                    .update_proofs_state_calls
                    .fetch_add(1, Ordering::SeqCst);
                self.inner.update_proofs_state(proofs, new_state).await
            }
        }
        async fn add_proofs(&mut self, proof: Proofs, quote_id: Option<QuoteId>, operation: &Operation) -> Result<Acquired<ProofsWithState>, Self::Err>;
        async fn get_proofs(&mut self, ys: &[PublicKey]) -> Result<Acquired<ProofsWithState>, Self::Err>;
        async fn remove_proofs(&mut self, ys: &[PublicKey], quote_id: Option<QuoteId>) -> Result<(), Self::Err>;
        async fn get_proof_ys_by_quote_id(&mut self, quote_id: &QuoteId) -> Result<Vec<PublicKey>, Self::Err>;
        async fn get_proof_ys_by_operation_id(&mut self, operation_id: &Uuid) -> Result<Vec<PublicKey>, Self::Err>;
    }
}

delegate_tx_impl! {
    impl KVStoreTransaction<database::Error> for FaultInjectingMintTx {
        async fn kv_read(&mut self, primary_namespace: &str, secondary_namespace: &str, key: &str) -> Result<Option<Vec<u8>>, database::Error>;
        async fn kv_write(&mut self, primary_namespace: &str, secondary_namespace: &str, key: &str, value: &[u8]) -> Result<(), database::Error>;
        async fn kv_write_if_absent(&mut self, primary_namespace: &str, secondary_namespace: &str, key: &str, value: &[u8]) -> Result<bool, database::Error>;
        async fn kv_remove(&mut self, primary_namespace: &str, secondary_namespace: &str, key: &str) -> Result<(), database::Error>;
        async fn kv_write_if_equals(&mut self, primary_namespace: &str, secondary_namespace: &str, key: &str, expected: &[u8], replacement: &[u8]) -> Result<bool, database::Error>;
        async fn kv_list(&mut self, primary_namespace: &str, secondary_namespace: &str) -> Result<Vec<String>, database::Error>;
    }
}

delegate_tx_impl! {
    impl SagaTransaction for FaultInjectingMintTx {
        type Err = database::Error;
        extra {
            async fn delete_saga(&mut self, operation_id: &Uuid) -> Result<(), Self::Err> {
                self.check_not_aborted()?;
                self.counters
                    .delete_saga_calls
                    .fetch_add(1, Ordering::SeqCst);
                if FaultCounters::take_failure(&self.counters.fail_delete_saga_remaining) {
                    self.aborted = true;
                    return Err(database::Error::Internal(
                        "injected delete_saga failure".to_string(),
                    ));
                }
                self.inner.delete_saga(operation_id).await
            }
        }
        async fn get_saga(&mut self, operation_id: &Uuid) -> Result<Option<Saga>, Self::Err>;
        async fn get_saga_for_update(&mut self, operation_id: &Uuid) -> Result<Option<Acquired<Saga>>, Self::Err>;
        async fn add_saga(&mut self, saga: &Saga) -> Result<(), Self::Err>;
        async fn update_acquired_saga(&mut self, saga: &mut Acquired<Saga>, new_state: SagaStateEnum) -> Result<(), Self::Err>;
        async fn update_acquired_saga_with_finalization_data(&mut self, saga: &mut Acquired<Saga>, new_state: SagaStateEnum, finalization_data: Option<&MeltFinalizationData>) -> Result<(), Self::Err>;
    }
}

#[async_trait]
impl CompletedOperationsTransaction for FaultInjectingMintTx {
    type Err = database::Error;

    async fn add_completed_operation(
        &mut self,
        operation: &Operation,
        fee_by_keyset: &HashMap<Id, Amount>,
    ) -> Result<(), Self::Err> {
        self.check_not_aborted()?;
        self.counters
            .add_completed_operation_calls
            .fetch_add(1, Ordering::SeqCst);
        self.inner
            .add_completed_operation(operation, fee_by_keyset)
            .await
    }
}

delegate_tx_impl! {
    impl MintTransaction<database::Error> for FaultInjectingMintTx {
        async fn lock_quotes(&mut self, quote_ids: &[QuoteId]) -> Result<bool, database::Error>;
    }
}

delegate_db_impl! {
    impl KVStoreDatabase for FaultInjectingMintDb {
        type Err = database::Error;
        async fn kv_read(&self, primary_namespace: &str, secondary_namespace: &str, key: &str) -> Result<Option<Vec<u8>>, Self::Err>;
        async fn kv_list(&self, primary_namespace: &str, secondary_namespace: &str) -> Result<Vec<String>, Self::Err>;
    }
}

delegate_db_impl! {
    impl QuotesDatabase for FaultInjectingMintDb {
        type Err = database::Error;
        async fn get_mint_quote(&self, quote_id: &QuoteId) -> Result<Option<MintQuote>, Self::Err>;
        async fn try_update_mint_quote_last_checked(&self, quote_id: &QuoteId, last_checked: u64, min_interval: u64) -> Result<bool, Self::Err>;
        async fn get_mint_quotes_by_ids(&self, quote_ids: &[QuoteId]) -> Result<Vec<Option<MintQuote>>, Self::Err>;
        async fn get_mint_quote_by_request(&self, request: &str) -> Result<Option<MintQuote>, Self::Err>;
        async fn get_mint_quote_by_request_lookup_id(&self, request_lookup_id: &PaymentIdentifier) -> Result<Option<MintQuote>, Self::Err>;
        async fn get_mint_quotes(&self) -> Result<Vec<MintQuote>, Self::Err>;
        async fn get_melt_quote(&self, quote_id: &QuoteId) -> Result<Option<MeltQuote>, Self::Err>;
        async fn get_melt_quotes(&self) -> Result<Vec<MeltQuote>, Self::Err>;
    }
}

delegate_db_impl! {
    impl ProofsDatabase for FaultInjectingMintDb {
        type Err = database::Error;
        async fn get_proofs_by_ys(&self, ys: &[PublicKey]) -> Result<Vec<Option<Proof>>, Self::Err>;
        async fn get_proof_ys_by_quote_id(&self, quote_id: &QuoteId) -> Result<Vec<PublicKey>, Self::Err>;
        async fn get_proofs_states(&self, ys: &[PublicKey]) -> Result<Vec<Option<State>>, Self::Err>;
        async fn get_proofs_by_keyset_id(&self, keyset_id: &Id) -> Result<(Proofs, Vec<Option<State>>), Self::Err>;
        async fn get_total_redeemed(&self) -> Result<HashMap<Id, Amount>, Self::Err>;
        async fn get_proof_ys_by_operation_id(&self, operation_id: &Uuid) -> Result<Vec<PublicKey>, Self::Err>;
    }
}

delegate_db_impl! {
    impl SignaturesDatabase for FaultInjectingMintDb {
        type Err = database::Error;
        extra {
            async fn get_blind_signatures_and_secret_for_quote(
                &self,
                quote_id: &QuoteId,
            ) -> Result<Vec<(BlindSignature, PublicKey)>, Self::Err> {
                if FaultCounters::take_failure(
                    &self.counters.fail_get_blind_signatures_and_secret_remaining,
                ) {
                    return Err(database::Error::Internal(
                        "injected get_blind_signatures_and_secret_for_quote failure".to_string(),
                    ));
                }
                self.inner
                    .get_blind_signatures_and_secret_for_quote(quote_id)
                    .await
            }
        }
        async fn get_blind_signatures(&self, blinded_messages: &[PublicKey]) -> Result<Vec<Option<BlindSignature>>, Self::Err>;
        async fn get_blind_signatures_for_keyset(&self, keyset_id: &Id) -> Result<Vec<BlindSignature>, Self::Err>;
        async fn get_blind_signatures_for_quote(&self, quote_id: &QuoteId) -> Result<Vec<BlindSignature>, Self::Err>;
        async fn get_total_issued(&self) -> Result<HashMap<Id, Amount>, Self::Err>;
        async fn get_blinded_secrets_by_operation_id(&self, operation_id: &Uuid) -> Result<Vec<PublicKey>, Self::Err>;
    }
}

delegate_db_impl! {
    impl SagaDatabase for FaultInjectingMintDb {
        type Err = database::Error;
        async fn get_melt_saga_by_quote_id(&self, quote_id: &QuoteId) -> Result<Option<Saga>, Self::Err>;
        async fn get_incomplete_sagas(&self, operation_kind: OperationKind) -> Result<Vec<Saga>, Self::Err>;
    }
}

delegate_db_impl! {
    impl CompletedOperationsDatabase for FaultInjectingMintDb {
        type Err = database::Error;
        async fn get_completed_operation(&self, operation_id: &Uuid) -> Result<Option<Operation>, Self::Err>;
        async fn get_completed_operations_by_kind(&self, operation_kind: OperationKind) -> Result<Vec<Operation>, Self::Err>;
        async fn get_completed_operations(&self) -> Result<Vec<Operation>, Self::Err>;
    }
}

delegate_db_impl! {
    impl MintDatabase<database::Error> for FaultInjectingMintDb {
        extra {
            async fn begin_transaction(&self) -> Result<DynMintTransaction, database::Error> {
                let inner = self.inner.begin_transaction().await?;
                Ok(Box::new(FaultInjectingMintTx {
                    inner,
                    counters: Arc::clone(&self.counters),
                    aborted: false,
                }))
            }
        }
        async fn close(&self) -> Result<(), database::Error>;
    }
}

fn make_paid_invoice(amount_sat: u64) -> cdk_common::Bolt11Invoice {
    let description = FakeInvoiceDescription {
        pay_invoice_state: MeltQuoteState::Paid,
        check_payment_state: MeltQuoteState::Paid,
        pay_err: false,
        check_err: false,
    };
    let amount_msats = amount_sat.checked_mul(1_000).expect("msat overflow");
    create_fake_invoice(amount_msats, serde_json::to_string(&description).unwrap())
}

async fn create_melt_quote(mint: &Arc<crate::mint::Mint>, amount_sat: u64) -> QuoteId {
    mint.get_melt_quote(MeltQuoteRequest::Bolt11(MeltQuoteBolt11Request {
        request: make_paid_invoice(amount_sat),
        unit: CurrencyUnit::Sat,
        options: None,
    }))
    .await
    .unwrap()
    .quote()
    .unwrap()
    .clone()
}

async fn get_melt_request_info(
    db: &DynMintDatabase,
    quote_id: &QuoteId,
) -> Option<MeltRequestInfo> {
    let mut tx = db.begin_transaction().await.unwrap();
    let info = tx
        .get_melt_request_and_blinded_messages(quote_id)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    info
}

async fn recv_melt_quote_event(
    sub: &mut ActiveSubscription<MintPubSubSpec>,
) -> MeltQuoteBolt11Response<QuoteId> {
    let event = tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .unwrap()
        .unwrap();
    let NotificationPayload::MeltQuoteBolt11Response(resp) = event.into_inner() else {
        panic!("expected melt quote notification");
    };
    resp
}

async fn subscribe_melt_quote(
    pubsub: &Arc<PubSubManager>,
    quote_id: &QuoteId,
    sub_id: &str,
    expected_initial_state: MeltQuoteState,
) -> (
    ActiveSubscription<MintPubSubSpec>,
    MeltQuoteBolt11Response<QuoteId>,
) {
    let mut sub = pubsub
        .subscribe(Params {
            kind: Kind::Bolt11MeltQuote,
            filters: vec![quote_id.to_string()],
            id: Arc::new(SubId::from(sub_id)),
        })
        .unwrap();
    let initial = recv_melt_quote_event(&mut sub).await;
    assert_eq!(initial.state, expected_initial_state);
    (sub, initial)
}

async fn assert_no_event(sub: &mut ActiveSubscription<MintPubSubSpec>, msg: &str) {
    assert!(
        tokio::time::timeout(Duration::from_millis(100), sub.recv())
            .await
            .is_err(),
        "{msg}"
    );
}

async fn setup_pending_melt_for_rollback(
    mint: &Arc<crate::mint::Mint>,
) -> (QuoteId, Vec<PublicKey>, Vec<PublicKey>, Uuid) {
    let db = mint.localstore();
    let pubsub = mint.pubsub_manager();
    let quote_id = create_melt_quote(mint, 90).await;
    let proofs = mint_test_proofs(mint, Amount::from(200)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let (change_outputs, _) = create_test_blinded_messages(mint, Amount::from(110))
        .await
        .unwrap();
    let blinded_secrets: Vec<PublicKey> = change_outputs.iter().map(|b| b.blinded_secret).collect();

    let melt_request = MeltRequest::new(quote_id.clone(), proofs, Some(change_outputs));
    let verification = mint.verify_inputs(melt_request.inputs()).await.unwrap();
    let saga = MeltSaga::new(Arc::clone(mint), Arc::clone(&db), Arc::clone(&pubsub));
    let setup = saga
        .setup_melt(
            &melt_request,
            verification,
            PaymentMethod::Known(KnownMethod::Bolt11),
        )
        .await
        .unwrap();
    drop(setup);

    let operation_id = db
        .get_melt_saga_by_quote_id(&quote_id)
        .await
        .unwrap()
        .expect("melt saga should exist")
        .operation_id;
    (quote_id, input_ys, blinded_secrets, operation_id)
}

async fn setup_completed_melt_with_change(
    mint: &Arc<crate::mint::Mint>,
) -> (
    QuoteId,
    Vec<BlindSignature>,
    Amount<CurrencyUnit>,
    Vec<PublicKey>,
) {
    let quote_id = create_melt_quote(mint, 90).await;
    let proofs = mint_test_proofs(mint, Amount::from(200)).await.unwrap();
    let input_ys = proofs.ys().unwrap();
    let (change_outputs, _) = create_test_blinded_messages(mint, Amount::from(110))
        .await
        .unwrap();
    let melt_request = MeltRequest::new(quote_id.clone(), proofs, Some(change_outputs));

    let resp = mint.melt(&melt_request).await.unwrap().await.unwrap();
    let expected_change = resp
        .change()
        .cloned()
        .expect("completed melt should return change signatures");
    assert!(!expected_change.is_empty());

    let change_total = Amount::try_sum(expected_change.iter().map(|sig| sig.amount)).unwrap();
    let total_spent = (Amount::from(200) - change_total).with_unit(CurrencyUnit::Sat);
    (quote_id, expected_change, total_spent, input_ys)
}

struct PaidQuoteFixture {
    quote_id: QuoteId,
    op_id: Uuid,
    quote: MeltQuote,
    lookup_id: PaymentIdentifier,
    expected_change: Option<Vec<BlindSignature>>,
    unsigned_count: usize,
}

async fn setup_paid_missing_proofs_fixture(
    mint: &Arc<crate::mint::Mint>,
    inputs_sat: u64,
    signed_change_sat: Option<u64>,
    unsigned_blank_sat: Option<u64>,
    payment_proof: &str,
    handoff_total_spent: Option<Amount<CurrencyUnit>>,
) -> PaidQuoteFixture {
    let db = mint.localstore();
    let quote_id = create_melt_quote(mint, 90).await;
    let op_id = Uuid::now_v7();

    let signed_change = match signed_change_sat {
        Some(sat) => {
            let (outputs, _) = create_test_blinded_messages(mint, Amount::from(sat))
                .await
                .unwrap();
            let sigs = mint
                .signatory
                .blind_sign(outputs.clone(), cdk_common::work_pool::Admission::Unbounded)
                .await
                .unwrap();
            let secrets: Vec<PublicKey> = outputs.iter().map(|b| b.blinded_secret).collect();
            Some((secrets, sigs))
        }
        None => None,
    };

    let unsigned_outputs = match unsigned_blank_sat {
        Some(sat) => Some(
            create_test_blinded_messages(mint, Amount::from(sat))
                .await
                .unwrap()
                .0,
        ),
        None => None,
    };
    let unsigned_count = unsigned_outputs.as_ref().map_or(0, Vec::len);

    let initial_quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
    let lookup_id = initial_quote.request_lookup_id.clone().unwrap();

    let mut tx = db.begin_transaction().await.unwrap();
    let mut locked = tx.get_melt_quote(&quote_id).await.unwrap().unwrap();
    tx.update_melt_quote_state(&mut locked, MeltQuoteState::Pending, None)
        .await
        .unwrap();
    tx.update_melt_quote_state(
        &mut locked,
        MeltQuoteState::Paid,
        Some(payment_proof.to_string()),
    )
    .await
    .unwrap();
    tx.add_melt_request(
        &quote_id,
        Amount::from(inputs_sat).with_unit(CurrencyUnit::Sat),
        Amount::ZERO.with_unit(CurrencyUnit::Sat),
    )
    .await
    .unwrap();
    if let Some(ref outputs) = unsigned_outputs {
        let operation = Operation::new_melt(
            Amount::from(inputs_sat),
            Amount::from(90),
            PaymentMethod::Known(KnownMethod::Bolt11),
        );
        tx.add_blinded_messages(Some(&quote_id), outputs, &operation)
            .await
            .unwrap();
    }
    if let Some((ref secrets, ref sigs)) = signed_change {
        tx.add_blind_signatures(secrets, sigs, Some(quote_id.clone()))
            .await
            .unwrap();
    }
    let saga = Saga::new_melt(op_id, MeltSagaState::Finalizing, quote_id.to_string());
    tx.add_saga(&saga).await.unwrap();
    if let Some(total_spent) = handoff_total_spent {
        let mut acquired_saga = tx
            .get_saga_for_update(&op_id)
            .await
            .unwrap()
            .expect("saga should exist");
        let handoff = MeltFinalizationData {
            total_spent,
            payment_lookup_id: lookup_id.clone(),
            payment_proof: Some(payment_proof.to_string()),
        };
        tx.update_acquired_saga_with_finalization_data(
            &mut acquired_saga,
            SagaStateEnum::Melt(MeltSagaState::Finalizing),
            Some(&handoff),
        )
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();

    let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
    let expected_change =
        crate::mint::Mint::load_quote_change_with_dleq(&db, &mint.signatory, &quote_id)
            .await
            .unwrap();

    PaidQuoteFixture {
        quote_id,
        op_id,
        quote,
        lookup_id,
        expected_change,
        unsigned_count,
    }
}

#[tokio::test]
async fn rollback_melt_quote_delete_saga_failure_rolls_back_and_emits_no_notifications() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let pubsub = mint.pubsub_manager();
    let (quote_id, input_ys, blinded_secrets, operation_id) =
        setup_pending_melt_for_rollback(&mint).await;
    let lock_token = operation_id.to_string();

    let mut proof_sub = pubsub
        .subscribe(Params {
            kind: Kind::ProofState,
            filters: input_ys.iter().map(ToString::to_string).collect(),
            id: Arc::new(SubId::from("rollback-proof-sub")),
        })
        .unwrap();
    for _ in &input_ys {
        let event = tokio::time::timeout(Duration::from_secs(5), proof_sub.recv())
            .await
            .unwrap()
            .unwrap();
        let NotificationPayload::ProofState(state) = event.into_inner() else {
            panic!("expected proof state snapshot");
        };
        assert_eq!(state.state, State::Pending);
    }

    let (mut quote_sub, _) = subscribe_melt_quote(
        &pubsub,
        &quote_id,
        "rollback-quote-sub",
        MeltQuoteState::Pending,
    )
    .await;

    let (faulty_db, counters) = FaultInjectingMintDb::wrap(Arc::clone(&db));
    counters
        .fail_delete_saga_remaining
        .store(1, Ordering::SeqCst);

    let err = shared::rollback_melt_quote(
        &faulty_db,
        &pubsub,
        &quote_id,
        &input_ys,
        &blinded_secrets,
        &operation_id,
    )
    .await
    .expect_err("rollback must propagate delete_saga failure");
    assert!(
        err.to_string().contains("injected delete_saga failure"),
        "unexpected error: {err}"
    );
    assert_eq!(counters.rollback_calls.load(Ordering::SeqCst), 1);
    assert_eq!(counters.commit_calls.load(Ordering::SeqCst), 0);

    let stored_quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
    assert_eq!(stored_quote.state, MeltQuoteState::Pending);
    assert_eq!(stored_quote.melt_lock, lock_token);
    assert!(db
        .get_proofs_states(&input_ys)
        .await
        .unwrap()
        .iter()
        .all(|s| *s == Some(State::Pending)));
    assert!(db
        .get_melt_saga_by_quote_id(&quote_id)
        .await
        .unwrap()
        .is_some());

    assert_no_event(
        &mut proof_sub,
        "failed rollback must not publish proof notifications",
    )
    .await;
    assert_no_event(
        &mut quote_sub,
        "failed rollback must not publish quote notifications",
    )
    .await;

    // Retry succeeds cleanly and publishes the committed state changes.
    counters.reset_observations();
    shared::rollback_melt_quote(
        &faulty_db,
        &pubsub,
        &quote_id,
        &input_ys,
        &blinded_secrets,
        &operation_id,
    )
    .await
    .expect("rollback retry should succeed");

    assert_eq!(counters.commit_calls.load(Ordering::SeqCst), 1);
    assert_eq!(counters.rollback_calls.load(Ordering::SeqCst), 0);
    let stored_quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
    assert_eq!(stored_quote.state, MeltQuoteState::Unpaid);
    assert!(stored_quote.melt_lock.is_empty());
    assert!(db
        .get_proofs_states(&input_ys)
        .await
        .unwrap()
        .iter()
        .all(Option::is_none));
    assert!(db
        .get_melt_saga_by_quote_id(&quote_id)
        .await
        .unwrap()
        .is_none());

    for _ in &input_ys {
        let event = tokio::time::timeout(Duration::from_secs(5), proof_sub.recv())
            .await
            .unwrap()
            .unwrap();
        let NotificationPayload::ProofState(state) = event.into_inner() else {
            panic!("expected proof state notification");
        };
        assert_eq!(state.state, State::Unspent);
    }
    assert_eq!(
        recv_melt_quote_event(&mut quote_sub).await.state,
        MeltQuoteState::Unpaid
    );
}

#[tokio::test]
async fn finalize_recovery_missing_melt_request_preserves_change_and_retries_cleanup() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let pubsub = mint.pubsub_manager();

    let (quote_id, expected_change, total_spent, _) = setup_completed_melt_with_change(&mint).await;
    let completed_quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
    assert_eq!(completed_quote.state, MeltQuoteState::Paid);
    let lookup_id = completed_quote.request_lookup_id.clone().unwrap();
    let completed_before = db
        .get_completed_operations_by_kind(OperationKind::Melt)
        .await
        .unwrap()
        .len();
    assert_eq!(completed_before, 1);

    let operation_id = Uuid::now_v7();
    let orphaned_saga = Saga::new_melt(
        operation_id,
        MeltSagaState::Finalizing,
        quote_id.to_string(),
    );
    let mut tx = db.begin_transaction().await.unwrap();
    tx.add_saga(&orphaned_saga).await.unwrap();
    tx.commit().await.unwrap();

    let (faulty_db, counters) = FaultInjectingMintDb::wrap(Arc::clone(&db));
    counters
        .fail_delete_saga_remaining
        .store(1, Ordering::SeqCst);

    let recovered = shared::finalize_melt_quote(
        &mint,
        &faulty_db,
        &pubsub,
        &completed_quote,
        total_spent.clone(),
        completed_quote.payment_proof.clone(),
        &lookup_id,
        Some(operation_id),
    )
    .await
    .expect("cleanup failure must not block access to stored change");

    assert_eq!(recovered, Some(expected_change.clone()));
    assert_eq!(counters.rollback_calls.load(Ordering::SeqCst), 1);
    assert_eq!(counters.commit_calls.load(Ordering::SeqCst), 0);
    counters.assert_no_settlement_writes();
    assert!(db
        .get_melt_saga_by_quote_id(&quote_id)
        .await
        .unwrap()
        .is_some());

    // Later retry removes the orphaned saga without repeating settlement.
    counters.reset_observations();
    let retried = shared::finalize_melt_quote(
        &mint,
        &faulty_db,
        &pubsub,
        &completed_quote,
        total_spent,
        completed_quote.payment_proof.clone(),
        &lookup_id,
        Some(operation_id),
    )
    .await
    .expect("retry should succeed");

    assert_eq!(retried, Some(expected_change));
    assert_eq!(counters.commit_calls.load(Ordering::SeqCst), 1);
    assert_eq!(counters.rollback_calls.load(Ordering::SeqCst), 0);
    counters.assert_no_settlement_writes();
    assert!(db
        .get_melt_saga_by_quote_id(&quote_id)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        db.get_completed_operations_by_kind(OperationKind::Melt)
            .await
            .unwrap()
            .len(),
        completed_before
    );
}

#[tokio::test]
async fn finalize_recovery_missing_input_proofs_preserves_change_and_retries_cleanup() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let pubsub = mint.pubsub_manager();

    let (_, _, _, input_ys) = setup_completed_melt_with_change(&mint).await;
    assert!(!input_ys.is_empty());
    let completed_before = db
        .get_completed_operations_by_kind(OperationKind::Melt)
        .await
        .unwrap()
        .len();

    let fx = setup_paid_missing_proofs_fixture(
        &mint,
        100,
        Some(8),
        None,
        "preimage-missing-proofs",
        None,
    )
    .await;
    assert!(db
        .get_proof_ys_by_quote_id(&fx.quote_id)
        .await
        .unwrap()
        .is_empty());
    let expected_change = fx.expected_change.clone().expect("stored change");

    let (mut quote_sub, initial_resp) = subscribe_melt_quote(
        &pubsub,
        &fx.quote_id,
        "missing-proofs-recovery-sub",
        MeltQuoteState::Pending,
    )
    .await;
    assert!(initial_resp.change.is_none());

    let (faulty_db, counters) = FaultInjectingMintDb::wrap(Arc::clone(&db));
    counters
        .fail_delete_saga_remaining
        .store(1, Ordering::SeqCst);

    let recovered = shared::finalize_melt_quote(
        &mint,
        &faulty_db,
        &pubsub,
        &fx.quote,
        Amount::from(90).with_unit(CurrencyUnit::Sat),
        fx.quote.payment_proof.clone(),
        &fx.lookup_id,
        Some(fx.op_id),
    )
    .await
    .expect("cleanup failure must not block stored change on missing-proofs path");

    assert_eq!(recovered, Some(expected_change.clone()));
    // Inspection tx rolls back before reading change; cleanup tx rolls back on delete_saga error.
    assert_eq!(counters.rollback_calls.load(Ordering::SeqCst), 2);
    assert_eq!(counters.commit_calls.load(Ordering::SeqCst), 0);
    counters.assert_no_settlement_writes();
    assert!(db
        .get_melt_saga_by_quote_id(&fx.quote_id)
        .await
        .unwrap()
        .is_some());
    assert_no_event(
        &mut quote_sub,
        "failed cleanup must not publish Paid notification",
    )
    .await;
    assert!(
        crate::mint::Mint::load_settled_melt_response(&db, &mint.signatory, &fx.quote_id)
            .await
            .unwrap()
            .is_none()
    );

    // Retry removes leftover melt_request and saga atomically and emits Paid + change.
    counters.reset_observations();
    let retried = shared::finalize_melt_quote(
        &mint,
        &faulty_db,
        &pubsub,
        &fx.quote,
        Amount::from(90).with_unit(CurrencyUnit::Sat),
        fx.quote.payment_proof.clone(),
        &fx.lookup_id,
        Some(fx.op_id),
    )
    .await
    .expect("retry should remove orphaned saga and leftover melt_request");

    assert_eq!(retried, Some(expected_change.clone()));
    assert_eq!(counters.commit_calls.load(Ordering::SeqCst), 1);
    assert_eq!(counters.rollback_calls.load(Ordering::SeqCst), 1);
    assert!(db
        .get_melt_saga_by_quote_id(&fx.quote_id)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        db.get_completed_operations_by_kind(OperationKind::Melt)
            .await
            .unwrap()
            .len(),
        completed_before
    );

    let terminal_resp = recv_melt_quote_event(&mut quote_sub).await;
    assert_eq!(terminal_resp.state, MeltQuoteState::Paid);
    assert_eq!(terminal_resp.change, Some(expected_change.clone()));

    let checked = mint.check_melt_quote(&fx.quote_id, None).await.unwrap();
    assert_eq!(checked.state(), MeltQuoteState::Paid);
    assert_eq!(checked.change(), Some(&expected_change));
    let settled = crate::mint::Mint::load_settled_melt_response(&db, &mint.signatory, &fx.quote_id)
        .await
        .unwrap()
        .expect("settled response must be available after leftover melt_request cleanup");
    assert_eq!(settled.state(), MeltQuoteState::Paid);
    assert_eq!(settled.change(), Some(&expected_change));
}

#[tokio::test]
async fn finalize_recovery_missing_input_proofs_preserves_unsigned_change_outputs() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let pubsub = mint.pubsub_manager();

    let fx = setup_paid_missing_proofs_fixture(&mint, 200, None, Some(8), "preimage", None).await;

    let (faulty_db, counters) = FaultInjectingMintDb::wrap(Arc::clone(&db));
    let err = shared::finalize_melt_quote(
        &mint,
        &faulty_db,
        &pubsub,
        &fx.quote,
        Amount::from(90).with_unit(CurrencyUnit::Sat),
        fx.quote.payment_proof.clone(),
        &fx.lookup_id,
        Some(fx.op_id),
    )
    .await
    .expect_err("unsigned change outputs must not be discarded during missing-proofs recovery");

    assert!(matches!(err, crate::Error::Internal), "got {err:?}");
    assert_eq!(counters.rollback_calls.load(Ordering::SeqCst), 1);
    assert_eq!(counters.commit_calls.load(Ordering::SeqCst), 0);
    assert_eq!(counters.delete_saga_calls.load(Ordering::SeqCst), 0);
    assert!(db
        .get_melt_saga_by_quote_id(&fx.quote_id)
        .await
        .unwrap()
        .is_some());

    let preserved = get_melt_request_info(&db, &fx.quote_id)
        .await
        .expect("melt_request must be preserved when unsigned change outputs remain");
    assert_eq!(preserved.change_outputs.len(), fx.unsigned_count);
}

#[tokio::test]
async fn rollback_melt_quote_preserves_delete_saga_error_when_rollback_also_fails() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let pubsub = mint.pubsub_manager();
    let (quote_id, input_ys, blinded_secrets, operation_id) =
        setup_pending_melt_for_rollback(&mint).await;

    let (mut quote_sub, _) = subscribe_melt_quote(
        &pubsub,
        &quote_id,
        "double-failure-quote-sub",
        MeltQuoteState::Pending,
    )
    .await;

    let (faulty_db, counters) = FaultInjectingMintDb::wrap(Arc::clone(&db));
    counters
        .fail_delete_saga_remaining
        .store(1, Ordering::SeqCst);
    counters.fail_rollback_remaining.store(1, Ordering::SeqCst);

    let err = shared::rollback_melt_quote(
        &faulty_db,
        &pubsub,
        &quote_id,
        &input_ys,
        &blinded_secrets,
        &operation_id,
    )
    .await
    .expect_err("rollback must return the original delete_saga failure");

    assert!(
        err.to_string().contains("injected delete_saga failure"),
        "rollback failure must not shadow delete_saga error: {err}"
    );
    assert_eq!(counters.commit_calls.load(Ordering::SeqCst), 0);
    assert_eq!(counters.rollback_calls.load(Ordering::SeqCst), 1);
    assert_no_event(&mut quote_sub, "double failure must not emit notifications").await;
}

#[tokio::test]
async fn finalize_recovery_pending_quote_with_missing_melt_request_or_proofs_returns_error() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let pubsub = mint.pubsub_manager();

    for (with_melt_request, label) in [
        (false, "pending quote missing melt_request"),
        (true, "pending quote missing input proofs"),
    ] {
        let quote_id = create_melt_quote(&mint, 90).await;
        let op_id = Uuid::now_v7();
        {
            let mut tx = db.begin_transaction().await.unwrap();
            let mut locked = tx.get_melt_quote(&quote_id).await.unwrap().unwrap();
            tx.update_melt_quote_state(&mut locked, MeltQuoteState::Pending, None)
                .await
                .unwrap();
            if with_melt_request {
                tx.add_melt_request(
                    &quote_id,
                    Amount::from(200).with_unit(CurrencyUnit::Sat),
                    Amount::ZERO.with_unit(CurrencyUnit::Sat),
                )
                .await
                .unwrap();
            }
            let saga = Saga::new_melt(op_id, MeltSagaState::Finalizing, quote_id.to_string());
            tx.add_saga(&saga).await.unwrap();
            tx.claim_melt_quote_lease(&quote_id, &op_id.to_string(), 60)
                .await
                .unwrap()
                .expect("lease should be claimed");
            tx.commit().await.unwrap();
        }
        let quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
        let lookup_id = quote.request_lookup_id.clone().unwrap();

        let (faulty_db, counters) = FaultInjectingMintDb::wrap(Arc::clone(&db));
        let err = shared::finalize_melt_quote(
            &mint,
            &faulty_db,
            &pubsub,
            &quote,
            Amount::from(90).with_unit(CurrencyUnit::Sat),
            None,
            &lookup_id,
            Some(op_id),
        )
        .await
        .expect_err(label);

        assert!(
            matches!(err, crate::Error::Internal),
            "{label}: got {err:?}"
        );
        assert_eq!(counters.rollback_calls.load(Ordering::SeqCst), 1);
        assert_eq!(counters.commit_calls.load(Ordering::SeqCst), 0);
        assert_eq!(counters.delete_saga_calls.load(Ordering::SeqCst), 0);
        assert!(db
            .get_melt_saga_by_quote_id(&quote_id)
            .await
            .unwrap()
            .is_some());
    }
}

#[tokio::test]
async fn finalize_recovery_commit_failure_preserves_change_and_allows_retry() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let pubsub = mint.pubsub_manager();

    let (quote_id, expected_change, total_spent, _) = setup_completed_melt_with_change(&mint).await;
    let completed_quote = db.get_melt_quote(&quote_id).await.unwrap().unwrap();
    let lookup_id = completed_quote.request_lookup_id.clone().unwrap();

    let operation_id = Uuid::now_v7();
    let orphaned_saga = Saga::new_melt(
        operation_id,
        MeltSagaState::Finalizing,
        quote_id.to_string(),
    );
    let mut tx = db.begin_transaction().await.unwrap();
    tx.add_saga(&orphaned_saga).await.unwrap();
    tx.commit().await.unwrap();

    let (faulty_db, counters) = FaultInjectingMintDb::wrap(Arc::clone(&db));
    counters.fail_commit_remaining.store(1, Ordering::SeqCst);

    let recovered = shared::finalize_melt_quote(
        &mint,
        &faulty_db,
        &pubsub,
        &completed_quote,
        total_spent.clone(),
        completed_quote.payment_proof.clone(),
        &lookup_id,
        Some(operation_id),
    )
    .await
    .expect("commit failure on saga cleanup must still return stored change");

    assert_eq!(recovered, Some(expected_change.clone()));
    assert!(db
        .get_melt_saga_by_quote_id(&quote_id)
        .await
        .unwrap()
        .is_some());

    let retried = shared::finalize_melt_quote(
        &mint,
        &faulty_db,
        &pubsub,
        &completed_quote,
        total_spent,
        completed_quote.payment_proof.clone(),
        &lookup_id,
        Some(operation_id),
    )
    .await
    .expect("retry after commit failure should succeed");

    assert_eq!(retried, Some(expected_change));
    assert!(db
        .get_melt_saga_by_quote_id(&quote_id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn finalize_recovery_missing_input_proofs_allows_surplus_unused_blank_outputs() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let pubsub = mint.pubsub_manager();

    // Case 1: Stored change covers the full refund (10 sat) + 1 surplus blank output.
    // Case 2: Zero change is due (inputs == total_spent == 90 sat) + 1 unused blank output.
    for (inputs_sat, signed_change_sat, proof, sub_id) in [
        (100, Some(10), "preimage-surplus", "surplus-blanks-sub"),
        (90, None, "preimage-zero-change", "zero-change-blanks-sub"),
    ] {
        let fx = setup_paid_missing_proofs_fixture(
            &mint,
            inputs_sat,
            signed_change_sat,
            Some(1),
            proof,
            None,
        )
        .await;
        let (mut quote_sub, _) =
            subscribe_melt_quote(&pubsub, &fx.quote_id, sub_id, MeltQuoteState::Pending).await;

        let recovered = shared::finalize_melt_quote(
            &mint,
            &db,
            &pubsub,
            &fx.quote,
            Amount::from(90).with_unit(CurrencyUnit::Sat),
            fx.quote.payment_proof.clone(),
            &fx.lookup_id,
            Some(fx.op_id),
        )
        .await
        .expect("unused blank outputs must not block recovery when refund is covered");

        assert_eq!(recovered, fx.expected_change);
        assert!(db
            .get_melt_saga_by_quote_id(&fx.quote_id)
            .await
            .unwrap()
            .is_none());
        assert!(get_melt_request_info(&db, &fx.quote_id).await.is_none());

        let terminal_resp = recv_melt_quote_event(&mut quote_sub).await;
        assert_eq!(terminal_resp.state, MeltQuoteState::Paid);
        assert_eq!(terminal_resp.change, fx.expected_change);

        let checked = mint.check_melt_quote(&fx.quote_id, None).await.unwrap();
        assert_eq!(checked.state(), MeltQuoteState::Paid);
        assert_eq!(checked.change(), fx.expected_change.as_ref());
    }
}

#[tokio::test]
async fn finalize_recovery_missing_input_proofs_retains_tracking_when_change_read_fails() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let pubsub = mint.pubsub_manager();

    let fx =
        setup_paid_missing_proofs_fixture(&mint, 100, Some(10), None, "preimage-read-fail", None)
            .await;
    let expected_change = fx.expected_change.clone().expect("stored change");
    let (mut quote_sub, _) = subscribe_melt_quote(
        &pubsub,
        &fx.quote_id,
        "change-read-fail-sub",
        MeltQuoteState::Pending,
    )
    .await;

    let (faulty_db, counters) = FaultInjectingMintDb::wrap(Arc::clone(&db));
    counters
        .fail_get_blind_signatures_and_secret_remaining
        .store(1, Ordering::SeqCst);

    let err = shared::finalize_melt_quote(
        &mint,
        &faulty_db,
        &pubsub,
        &fx.quote,
        Amount::from(90).with_unit(CurrencyUnit::Sat),
        fx.quote.payment_proof.clone(),
        &fx.lookup_id,
        Some(fx.op_id),
    )
    .await
    .expect_err("change read failure must fail before irreversible cleanup");
    assert!(
        err.to_string()
            .contains("injected get_blind_signatures_and_secret_for_quote failure"),
        "unexpected error: {err}"
    );
    assert_eq!(counters.commit_calls.load(Ordering::SeqCst), 0);
    assert!(db
        .get_melt_saga_by_quote_id(&fx.quote_id)
        .await
        .unwrap()
        .is_some());
    assert!(get_melt_request_info(&db, &fx.quote_id).await.is_some());
    assert_no_event(
        &mut quote_sub,
        "failed change read must not publish terminal notification",
    )
    .await;

    counters.reset_observations();
    let retried = shared::finalize_melt_quote(
        &mint,
        &faulty_db,
        &pubsub,
        &fx.quote,
        Amount::from(90).with_unit(CurrencyUnit::Sat),
        fx.quote.payment_proof.clone(),
        &fx.lookup_id,
        Some(fx.op_id),
    )
    .await
    .expect("retry after transient change read failure should succeed");

    assert_eq!(retried, Some(expected_change.clone()));
    assert_eq!(counters.commit_calls.load(Ordering::SeqCst), 1);
    assert!(db
        .get_melt_saga_by_quote_id(&fx.quote_id)
        .await
        .unwrap()
        .is_none());

    let terminal_resp = recv_melt_quote_event(&mut quote_sub).await;
    assert_eq!(terminal_resp.state, MeltQuoteState::Paid);
    assert_eq!(terminal_resp.change, Some(expected_change));
}

#[tokio::test]
async fn conflicting_successful_payment_event_preserves_handoff_and_allows_original_recovery() {
    let mint = create_test_mint().await.unwrap();
    let db = mint.localstore();
    let pubsub = mint.pubsub_manager();

    // Persist durable handoff in msat (90_000 msat == 90 sat) to verify
    // unit-converted amount comparison against incoming events.
    let original_proof = "original-preimage";
    let handoff_total = Amount::from(90_000).with_unit(CurrencyUnit::Msat);
    let fx = setup_paid_missing_proofs_fixture(
        &mint,
        100,
        Some(10),
        None,
        original_proof,
        Some(handoff_total.clone()),
    )
    .await;
    let expected_change = fx.expected_change.clone().expect("stored change");
    let original_handoff = MeltFinalizationData {
        total_spent: handoff_total,
        payment_lookup_id: fx.lookup_id.clone(),
        payment_proof: Some(original_proof.to_string()),
    };

    let (mut quote_sub, _) = subscribe_melt_quote(
        &pubsub,
        &fx.quote_id,
        "conflicting-event-sub",
        MeltQuoteState::Pending,
    )
    .await;

    // 1. Conflicting payment proof, and 2. conflicting total_spent must both be
    // rejected without overwriting finalization_data or emitting Paid.
    for (proof, spent_sat, label) in [
        ("conflicting-preimage", 90, "conflicting payment proof"),
        (original_proof, 80, "conflicting total_spent"),
    ] {
        let err = crate::mint::Mint::handle_successful_melt_payment_event(
            &mint,
            &db,
            &pubsub,
            &fx.quote_id,
            MakePaymentResponse {
                payment_lookup_id: fx.lookup_id.clone(),
                payment_proof: Some(proof.to_string()),
                status: MeltQuoteState::Paid,
                total_spent: Amount::from(spent_sat).with_unit(CurrencyUnit::Sat),
            },
        )
        .await
        .expect_err(label);
        assert!(
            matches!(err, crate::Error::PaidQuote),
            "{label}: got {err:?}"
        );
    }

    let preserved_saga = db
        .get_melt_saga_by_quote_id(&fx.quote_id)
        .await
        .unwrap()
        .expect("saga must remain intact after conflicting events");
    assert_eq!(preserved_saga.finalization_data, Some(original_handoff));
    assert!(get_melt_request_info(&db, &fx.quote_id).await.is_some());
    assert_no_event(
        &mut quote_sub,
        "conflicting payment events must not emit terminal notifications",
    )
    .await;

    // 3. Matching original settlement (90 sat == 90_000 msat) succeeds and emits Paid + change.
    crate::mint::Mint::handle_successful_melt_payment_event(
        &mint,
        &db,
        &pubsub,
        &fx.quote_id,
        MakePaymentResponse {
            payment_lookup_id: fx.lookup_id,
            payment_proof: Some(original_proof.to_string()),
            status: MeltQuoteState::Paid,
            total_spent: Amount::from(90).with_unit(CurrencyUnit::Sat),
        },
    )
    .await
    .expect("recovery with matching original settlement should succeed");

    assert!(db
        .get_melt_saga_by_quote_id(&fx.quote_id)
        .await
        .unwrap()
        .is_none());
    assert!(get_melt_request_info(&db, &fx.quote_id).await.is_none());

    let terminal_resp = recv_melt_quote_event(&mut quote_sub).await;
    assert_eq!(terminal_resp.state, MeltQuoteState::Paid);
    assert_eq!(terminal_resp.change, Some(expected_change.clone()));

    let checked = mint.check_melt_quote(&fx.quote_id, None).await.unwrap();
    assert_eq!(checked.state(), MeltQuoteState::Paid);
    assert_eq!(checked.change(), Some(&expected_change));
}
