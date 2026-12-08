//! Races between mint replicas that share one PostgreSQL database.
//!
//! Each test builds two mints on separate connection pools against the same
//! schema, the way two `cdk-mintd` replicas run, and drives them concurrently.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use cashu::dhke::construct_proofs;
use cashu::nuts::{MeltRequest, MintQuoteState, PreMintSecrets, Proofs, ProofsMethods, State};
use cashu::{Amount, Bolt11Invoice, CurrencyUnit, PaymentMethod};
use cdk::amount::SplitTarget;
use cdk::mint::{Mint, MintBuilder, MintInput, MintMeltLimits, UnitConfig};
use cdk::nuts::{MeltQuoteState, SwapRequest};
use cdk::types::{FeeReserve, QuoteTTL};
use cdk_common::database::mint::KeysDatabase;
use cdk_common::mint::{MeltSagaState, OperationKind, SagaStateEnum};
use cdk_common::nut00::KnownMethod;
use cdk_common::payment::{
    self, CreateIncomingPaymentResponse, Event, IncomingPaymentOptions, MakePaymentResponse,
    MintPayment, OutgoingPaymentOptions, PaymentIdentifier, PaymentQuoteResponse, SettingsResponse,
    WaitPaymentResponse,
};
use cdk_common::quote_id::QuoteId;
use cdk_common::{
    MeltQuoteBolt11Request, MeltQuoteRequest, MeltQuoteResponse, MintQuoteBolt11Request,
    MintQuoteBolt11Response,
};
use cdk_fake_wallet::{create_fake_invoice, FakeWallet};
use cdk_postgres::MintPgDatabase;
use futures::Stream;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

fn database_url() -> Result<String> {
    std::env::var("CDK_MINTD_DATABASE_URL")
        .or_else(|_| std::env::var("PG_DB_URL"))
        .context("set CDK_MINTD_DATABASE_URL or PG_DB_URL")
}

/// Connection string for a fresh schema shared by the replicas of one test.
fn fresh_schema(prefix: &str) -> Result<String> {
    Ok(format!(
        "{} schema={prefix}_{}",
        database_url()?,
        uuid::Uuid::new_v4().simple()
    ))
}

fn fake_wallet() -> FakeWallet {
    FakeWallet::new(
        FeeReserve {
            min_fee_reserve: 1.into(),
            percent_fee_reserve: 1.0,
        },
        HashMap::default(),
        HashSet::default(),
        0,
        CurrencyUnit::Sat,
    )
}

/// Melt dispatch the test holds open, with a status the test controls.
///
/// Both replicas share one instance, like two mints sharing one Lightning node.
struct GatedBackend {
    inner: FakeWallet,
    dispatch_gate: Arc<Notify>,
    dispatch_entered: Arc<Notify>,
    check_status: Mutex<MeltQuoteState>,
}

#[async_trait::async_trait]
impl MintPayment for GatedBackend {
    type Err = payment::Error;

    async fn get_settings(&self) -> Result<SettingsResponse, Self::Err> {
        self.inner.get_settings().await
    }

    async fn create_incoming_payment_request(
        &self,
        options: IncomingPaymentOptions,
    ) -> Result<CreateIncomingPaymentResponse, Self::Err> {
        self.inner.create_incoming_payment_request(options).await
    }

    async fn get_payment_quote(
        &self,
        unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<PaymentQuoteResponse, Self::Err> {
        self.inner.get_payment_quote(unit, options).await
    }

    async fn make_payment(
        &self,
        _unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<MakePaymentResponse, Self::Err> {
        let payment_lookup_id = match &options {
            OutgoingPaymentOptions::Bolt11(bolt11) => {
                PaymentIdentifier::PaymentHash(*bolt11.bolt11.payment_hash().as_ref())
            }
            _ => PaymentIdentifier::CustomId("gated".to_owned()),
        };
        self.dispatch_entered.notify_one();
        self.dispatch_gate.notified().await;
        Ok(MakePaymentResponse {
            payment_lookup_id,
            payment_proof: Some("preimage".to_owned()),
            status: MeltQuoteState::Paid,
            total_spent: Amount::new(100, CurrencyUnit::Sat),
        })
    }

    async fn check_incoming_payment_status(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<Vec<WaitPaymentResponse>, Self::Err> {
        self.inner
            .check_incoming_payment_status(payment_identifier)
            .await
    }

    async fn check_outgoing_payment(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<MakePaymentResponse, Self::Err> {
        let status = *self.check_status.lock().expect("status lock");
        Ok(MakePaymentResponse {
            payment_lookup_id: payment_identifier.clone(),
            payment_proof: None,
            status,
            total_spent: Amount::ZERO.with_unit(CurrencyUnit::Sat),
        })
    }

    async fn wait_payment_event(
        &self,
    ) -> Result<std::pin::Pin<Box<dyn Stream<Item = Event> + Send>>, Self::Err> {
        self.inner.wait_payment_event().await
    }

    fn is_payment_event_stream_active(&self) -> bool {
        self.inner.is_payment_event_stream_active()
    }

    fn cancel_payment_event_stream(&self) {
        self.inner.cancel_payment_event_stream();
    }
}

async fn build_mint<P>(db: Arc<MintPgDatabase>, backend: Arc<P>) -> Result<Arc<Mint>>
where
    P: MintPayment<Err = payment::Error> + Send + Sync + 'static,
{
    let mut builder = MintBuilder::new(db.clone()).with_urls(vec!["http://replica".to_owned()]);
    builder
        .add_payment_processor(
            CurrencyUnit::Sat,
            PaymentMethod::Known(KnownMethod::Bolt11),
            MintMeltLimits::new(1, 50_000),
            backend,
        )
        .await?;
    Ok(builder.build_with_seed(db, &[42; 64]).await?)
}

async fn mint_proofs(mint: &Arc<Mint>, amount: Amount) -> Result<Proofs> {
    let quote: MintQuoteBolt11Response<_> = mint
        .get_mint_quote(
            MintQuoteBolt11Request {
                amount,
                unit: CurrencyUnit::Sat,
                description: None,
                pubkey: None,
            }
            .into(),
        )
        .await?
        .into();
    let quote_id = QuoteId::from_str(&quote.quote)?;
    timeout(Duration::from_secs(10), async {
        loop {
            let check: MintQuoteBolt11Response<_> = mint
                .check_mint_quotes(std::slice::from_ref(&quote_id), None)
                .await?
                .first()
                .context("quote")?
                .clone()
                .into();
            if check.state == MintQuoteState::Paid {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;

    let keyset_id = *mint
        .get_active_keysets()
        .get(&CurrencyUnit::Sat)
        .context("active keyset")?;
    let keys = mint
        .keyset_pubkeys(&keyset_id)?
        .keysets
        .first()
        .context("keys")?
        .keys
        .clone();
    let fees: (u64, Vec<u64>) = (0, keys.iter().map(|a| a.0.to_u64()).collect());
    let premint = PreMintSecrets::random(keyset_id, amount, &SplitTarget::None, &fees.into())?;
    let response = mint
        .process_mint_request(MintInput::Single(
            cashu::nuts::MintRequest {
                quote: quote.quote,
                outputs: premint.blinded_messages(),
                signature: None,
            }
            .try_into()?,
        ))
        .await?;
    Ok(construct_proofs(
        response.signatures,
        premint.rs(),
        premint.secrets(),
        &keys,
    )?)
}

async fn create_melt_quote(mint: &Mint, invoice: &Bolt11Invoice) -> Result<QuoteId> {
    let response = mint
        .get_melt_quote(MeltQuoteRequest::Bolt11(MeltQuoteBolt11Request {
            request: invoice.clone(),
            unit: CurrencyUnit::Sat,
            options: None,
        }))
        .await?;
    Ok(response.quote().context("single quote")?.clone())
}

fn melt_state(response: &MeltQuoteResponse<QuoteId>) -> MeltQuoteState {
    match response {
        MeltQuoteResponse::Bolt11(response) => response.state,
        _ => MeltQuoteState::Unknown,
    }
}

/// Two replicas start with a unit configuration the database does not match.
///
/// Each builder reads the active keysets, sees the mismatch and rotates. The
/// check and the rotation are not atomic across processes, so both rotate.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a PostgreSQL test database"]
async fn concurrent_boot_rotates_mismatched_keyset_once() -> Result<()> {
    const ROUNDS: usize = 10;
    let mut double_rotations = 0;
    for _ in 0..ROUNDS {
        let config = fresh_schema("replica_boot")?;
        let seed_db = Arc::new(MintPgDatabase::new(config.as_str()).await?);
        // The first deployment creates the sat keyset with no input fee.
        build_mint(seed_db.clone(), Arc::new(fake_wallet())).await?;

        // A new release changes the fee, and both replicas start at once.
        let boot = |db: Arc<MintPgDatabase>| async move {
            let mut builder = MintBuilder::new(db.clone()).with_urls(vec!["http://r".to_owned()]);
            builder
                .add_payment_processor(
                    CurrencyUnit::Sat,
                    PaymentMethod::Known(KnownMethod::Bolt11),
                    MintMeltLimits::new(1, 50_000),
                    Arc::new(fake_wallet()),
                )
                .await?;
            let amounts = (0..32).map(|bit| 1u64 << bit).collect();
            builder.configure_unit(
                CurrencyUnit::Sat,
                UnitConfig {
                    amounts,
                    input_fee_ppk: 100,
                },
            )?;
            builder.build_with_seed(db, &[42; 64]).await
        };
        let db_a = Arc::new(MintPgDatabase::new(config.as_str()).await?);
        let db_b = Arc::new(MintPgDatabase::new(config.as_str()).await?);
        let (a, b) = tokio::join!(boot(db_a), boot(db_b));
        a?;
        b?;

        let mut tx = KeysDatabase::begin_transaction(seed_db.as_ref()).await?;
        let infos = tx.get_keyset_infos().await?;
        tx.rollback().await?;
        let sat_keysets = infos
            .into_iter()
            .filter(|info| info.unit == CurrencyUnit::Sat)
            .count();
        if sat_keysets > 2 {
            double_rotations += 1;
        }
    }
    ensure!(
        double_rotations == 0,
        "{double_rotations} of {ROUNDS} concurrent boots rotated the sat keyset more than once"
    );
    Ok(())
}

/// A peer polls a melt while its owner is still dispatching the payment,
/// and the backend already reports the payment as unpaid.
///
/// In one process the melt's in-memory lock holds the poll back. Across
/// processes only the database lease does: the poll must neither compensate
/// the inputs nor resolve the quote.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a PostgreSQL test database"]
async fn peer_poll_cannot_compensate_a_dispatching_melt() -> Result<()> {
    let config = fresh_schema("replica_melt")?;
    let backend = Arc::new(GatedBackend {
        inner: fake_wallet(),
        dispatch_gate: Arc::new(Notify::new()),
        dispatch_entered: Arc::new(Notify::new()),
        check_status: Mutex::new(MeltQuoteState::Unpaid),
    });
    let db_a = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let db_b = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let owner = build_mint(db_a, backend.clone()).await?;
    let peer = build_mint(db_b, backend.clone()).await?;
    owner.set_quote_ttl(QuoteTTL::new(10_000, 10_000)).await?;
    owner.start().await?;
    peer.start().await?;

    let proofs = mint_proofs(&owner, Amount::from(1_000)).await?;
    let input_ys = proofs.ys()?;
    let quote_id = create_melt_quote(&owner, &create_fake_invoice(100_000, String::new())).await?;
    let entered = backend.dispatch_entered.notified();
    let melt = owner
        .melt(&MeltRequest::new(quote_id.clone(), proofs, None))
        .await?;
    timeout(Duration::from_secs(10), entered).await?;

    // The peer polls repeatedly and runs its recovery pass while the owner
    // is inside `make_payment`.
    for _ in 0..5 {
        let response = peer.check_melt_quote(&quote_id, None).await?;
        ensure!(
            melt_state(&response) == MeltQuoteState::Pending,
            "peer resolved a melt that is still dispatching"
        );
    }
    peer.stop().await?;
    peer.start().await?;
    let states = owner.localstore().get_proofs_states(&input_ys).await?;
    ensure!(
        states.iter().all(|state| *state == Some(State::Pending)),
        "peer released the inputs of a dispatching melt: {states:?}"
    );

    backend.dispatch_gate.notify_one();
    let _ = timeout(Duration::from_secs(10), melt).await??;
    let quote = owner
        .localstore()
        .get_melt_quote(&quote_id)
        .await?
        .context("quote")?;
    ensure!(quote.state == MeltQuoteState::Paid);
    let states = owner.localstore().get_proofs_states(&input_ys).await?;
    ensure!(states.iter().all(|state| *state == Some(State::Spent)));
    ensure!(owner
        .localstore()
        .get_incomplete_sagas(OperationKind::Melt)
        .await?
        .iter()
        .all(|saga| saga.state != SagaStateEnum::Melt(MeltSagaState::PaymentAttempted)));
    owner.stop().await?;
    peer.stop().await?;
    Ok(())
}

/// Proof state subscribers on both replicas see each transition of a swap
/// exactly once when the mints deliver notifications through the database.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a PostgreSQL test database"]
async fn database_notifications_deliver_each_swap_transition_once() -> Result<()> {
    let config = fresh_schema("replica_notify")?;
    let db_a = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let db_b = Arc::new(MintPgDatabase::new(config.as_str()).await?);
    let mint_a = build_mint(db_a, Arc::new(fake_wallet())).await?;
    let mint_b = build_mint(db_b, Arc::new(fake_wallet())).await?;
    mint_a.set_quote_ttl(QuoteTTL::new(10_000, 10_000)).await?;
    for mint in [&mint_a, &mint_b] {
        mint.pubsub_manager().enable_database_notifications();
        mint.start().await?;
    }

    let proofs = mint_proofs(&mint_a, Amount::from(1023)).await?;
    let ys: Vec<String> = proofs.ys()?.into_iter().map(|y| y.to_string()).collect();
    let mut subscriptions = Vec::new();
    for (name, mint) in [("a", &mint_a), ("b", &mint_b)] {
        subscriptions.push((
            name,
            mint.pubsub_manager().subscribe(cdk::subscription::Params {
                kind: cdk::nuts::nut17::Kind::ProofState,
                filters: ys.clone(),
                id: Arc::new(format!("dup_{name}").into()),
            })?,
        ));
    }
    // Let the initial snapshots arrive before the swap.
    sleep(Duration::from_millis(300)).await;

    let keyset_id = *mint_a
        .get_active_keysets()
        .get(&CurrencyUnit::Sat)
        .context("keyset")?;
    let fees = (0, (0..32).map(|bit| 1u64 << bit).collect::<Vec<_>>()).into();
    let outputs = PreMintSecrets::random(keyset_id, 1023.into(), &SplitTarget::None, &fees)?;
    mint_a
        .process_swap_request(SwapRequest::new(proofs, outputs.blinded_messages()))
        .await?;
    sleep(Duration::from_secs(1)).await;

    for (name, subscription) in subscriptions.iter_mut() {
        let mut seen: HashMap<(String, State), usize> = HashMap::new();
        while let Some(message) = subscription.try_recv() {
            if let cashu::NotificationPayload::ProofState(state) = message.into_inner() {
                *seen.entry((state.y.to_string(), state.state)).or_default() += 1;
            }
        }
        let duplicated: Vec<_> = seen.iter().filter(|(_, count)| **count > 1).collect();
        ensure!(
            duplicated.is_empty(),
            "replica {name} delivered duplicate transitions: {duplicated:?}"
        );
        for y in &ys {
            ensure!(
                seen.contains_key(&(y.clone(), State::Spent)),
                "replica {name} missed the Spent transition of {y}"
            );
        }
    }
    mint_a.stop().await?;
    mint_b.stop().await?;
    Ok(())
}
