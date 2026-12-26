//! Renewable ownership of a melt execution or recovery pass.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use cdk_common::database::{DynMintDatabase, DynMintTransaction};
use cdk_common::mint::MeltQuote;
use cdk_common::{Error, QuoteId};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub(crate) const MELT_LEASE_SECONDS: u64 = 60;
const EXECUTION_TIMEOUT: Duration = Duration::from_secs(120);

tokio::task_local! {
    static ACTIVE_MELT_LEASE: MeltLeaseCompletion;
}

struct MeltLeaseCompletion {
    quote_id: QuoteId,
    owner: String,
    committed: Arc<Mutex<bool>>,
}

/// Unlock the melt quote for `owner` and commit completion while coordinating
/// with this executor's heartbeat.
pub(crate) async fn commit_melt_completion(
    mut tx: DynMintTransaction,
    quote_id: &QuoteId,
    owner: &str,
) -> Result<(), Error> {
    if owner.is_empty() {
        tx.commit().await?;
        return Ok(());
    }

    if let Err(err) = tx.unlock_melt_quote(quote_id, owner).await {
        let _ = tx.rollback().await;
        return Err(err.into());
    }

    let committed = ACTIVE_MELT_LEASE
        .try_with(|lease| {
            (lease.quote_id == *quote_id && lease.owner == owner).then(|| lease.committed.clone())
        })
        .ok()
        .flatten();

    match committed {
        Some(committed) => {
            // Hold the guard across commit so the heartbeat observes its outcome.
            let mut committed = committed.lock().await;
            tx.commit().await?;
            *committed = true;
        }
        None => tx.commit().await?,
    }
    Ok(())
}

pub(crate) async fn check_melt_lease(
    tx: &mut DynMintTransaction,
    quote: &MeltQuote,
    owner: &str,
) -> Result<(), Error> {
    let valid = if owner.is_empty() {
        !quote.is_locked()
    } else {
        quote.melt_lock == owner && quote.melt_lock_expires_at > tx.melt_lease_time().await?
    };
    if valid {
        Ok(())
    } else {
        Err(Error::MeltQuoteLocked)
    }
}

pub(crate) struct MeltLease {
    db: DynMintDatabase,
    quote_id: QuoteId,
    owner: String,
    heartbeat: Option<JoinHandle<()>>,
    lost: CancellationToken,
    committed: Arc<Mutex<bool>>,
    deadline: Instant,
    released: bool,
    cleanup: crate::mint::tasks::Operations,
    /// Runtime the lease was created on. `Drop` may run on a thread that
    /// has no runtime of its own, and the unlock still has to be spawned.
    runtime: tokio::runtime::Handle,
}

impl MeltLease {
    /// Takes over a lease that the caller has just written.
    ///
    /// `leased_at` must not be later than the moment the database computed
    /// the lease's expiry, so the local deadline never outlives it.
    pub(crate) fn owned(
        db: DynMintDatabase,
        quote: &MeltQuote,
        leased_at: Instant,
        cleanup: crate::mint::tasks::Operations,
    ) -> Self {
        Self::with_timing(
            db,
            quote,
            leased_at,
            Duration::from_secs(MELT_LEASE_SECONDS),
            Duration::from_secs(MELT_LEASE_SECONDS / 4),
            EXECUTION_TIMEOUT,
            cleanup,
        )
    }

    fn with_timing(
        db: DynMintDatabase,
        quote: &MeltQuote,
        leased_at: Instant,
        lease: Duration,
        interval: Duration,
        budget: Duration,
        cleanup: crate::mint::tasks::Operations,
    ) -> Self {
        let quote_id = quote.id.clone();
        let owner = quote.melt_lock.clone();
        let lost = CancellationToken::new();
        let committed = Arc::new(Mutex::new(false));
        let deadline = Instant::now() + budget;
        let runtime = tokio::runtime::Handle::current();
        let heartbeat = runtime.spawn({
            let db = db.clone();
            let quote_id = quote_id.clone();
            let owner = owner.clone();
            let lost = lost.clone();
            let committed = committed.clone();
            async move {
                // Give up the lease locally before the database lets a peer
                // claim it. Deadlines are measured from before each claim or
                // renewal started, so they never outlive the database's.
                let margin = lease / 6;
                let mut valid_until = leased_at + lease - margin;
                let _ = tokio::time::timeout_at(deadline, async {
                    loop {
                        tokio::time::sleep_until((Instant::now() + interval).min(valid_until))
                            .await;
                        let attempt = Instant::now();
                        let renewal = async {
                            #[cfg(test)]
                            if crate::test_helpers::mint::take_fail_for("MELT_LEASE_RENEW") {
                                return Err(Error::Internal);
                            }
                            let mut tx = db.begin_transaction().await?;
                            let renewed = tx
                                .renew_melt_quote_lease(&quote_id, &owner, MELT_LEASE_SECONDS)
                                .await?;
                            tx.commit().await?;
                            Ok::<_, Error>(renewed)
                        };
                        let result = match attempt < valid_until {
                            true => tokio::time::timeout_at(valid_until, renewal).await.ok(),
                            false => None,
                        };
                        match result {
                            Some(Ok(true)) => valid_until = attempt + lease - margin,
                            Some(Ok(false)) | None => {
                                if result.is_none() {
                                    tracing::warn!(
                                        "Melt lease for {} lapsed before it could be renewed",
                                        quote_id
                                    );
                                }
                                if !*committed.lock().await {
                                    lost.cancel();
                                }
                                return;
                            }
                            Some(Err(err)) => {
                                tracing::warn!(
                                    "Could not renew melt lease for {}: {}",
                                    quote_id,
                                    err
                                );
                            }
                        }
                    }
                })
                .await;
            }
        });
        Self {
            db,
            quote_id,
            owner,
            heartbeat: Some(heartbeat),
            lost,
            committed,
            deadline,
            released: false,
            cleanup,
            runtime,
        }
    }

    #[cfg(test)]
    fn is_heartbeat_finished(&self) -> bool {
        self.heartbeat
            .as_ref()
            .is_none_or(tokio::task::JoinHandle::is_finished)
    }

    pub(crate) async fn claim(
        db: &DynMintDatabase,
        quote: &mut MeltQuote,
        cleanup: &crate::mint::tasks::Operations,
    ) -> Result<Option<Self>, Error> {
        #[cfg(test)]
        if crate::test_helpers::mint::take_fail_for("MELT_LEASE_CLAIM") {
            return Err(Error::Internal);
        }
        let leased_at = Instant::now();
        let mut tx = db.begin_transaction().await?;
        let Some(current) = tx
            .claim_melt_quote_lease(
                &quote.id,
                &uuid::Uuid::now_v7().to_string(),
                MELT_LEASE_SECONDS,
            )
            .await?
        else {
            *quote = tx
                .get_melt_quote(&quote.id)
                .await?
                .ok_or(Error::UnknownQuote)?
                .inner();
            tx.rollback().await?;
            return Ok(None);
        };
        // Arm cleanup before submitting the commit. Cancellation can race
        // the database acknowledging a lease it has already persisted.
        let lease = Self::owned(db.clone(), &current, leased_at, cleanup.clone());
        tx.commit().await?;
        #[cfg(test)]
        if crate::test_helpers::mint::take_fail_for("MELT_LEASE_CLAIM_ACK") {
            // Withhold the acknowledgement of a commit that has landed.
            std::future::pending::<()>().await;
        }
        *quote = current;
        Ok(Some(lease))
    }

    pub(crate) async fn run<T>(
        &self,
        work: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        #[cfg(test)]
        {
            if crate::test_helpers::mint::take_fail_for("MELT_LEASE_LOST") {
                return Err(Error::MeltQuoteLocked);
            }
            if crate::test_helpers::mint::take_fail_for("MELT_LEASE_TIMEOUT") {
                return Err(Error::PendingMeltTimeout {
                    last_backend_error: None,
                });
            }
        }
        ACTIVE_MELT_LEASE
            .scope(
                MeltLeaseCompletion {
                    quote_id: self.quote_id.clone(),
                    owner: self.owner.clone(),
                    committed: self.committed.clone(),
                },
                async {
                    tokio::select! {
                        biased;
                        _ = self.lost.cancelled() => Err(Error::MeltQuoteLocked),
                        _ = tokio::time::sleep_until(self.deadline) => Err(Error::PendingMeltTimeout { last_backend_error: None }),
                        result = work => result,
                    }
                },
            )
            .await
    }

    pub(crate) async fn release(&mut self) {
        if !self.released {
            // The handle stays in the lease while it is joined, so that a
            // caller cancelled here still hands the heartbeat to `Drop`.
            if let Some(heartbeat) = self.heartbeat.as_mut() {
                heartbeat.abort();
                let _ = heartbeat.await;
            }
            self.heartbeat = None;

            if self.lost.is_cancelled() {
                // Either another replica already took ownership, or the lease
                // lapsed locally because the database could not be reached.
                // Attempting an unlock now would block on a stalled database.
                self.released = true;
                return;
            }

            #[cfg(test)]
            let injected_fail = crate::test_helpers::mint::take_fail_for("MELT_LEASE_RELEASE");
            #[cfg(not(test))]
            let injected_fail = false;

            if !injected_fail && *self.committed.lock().await {
                // `commit_melt_completion` unlocks the quote in the completion transaction.
                self.released = true;
                return;
            }

            let result = if injected_fail {
                Err(Error::Internal)
            } else {
                release_owner(&self.db, &self.quote_id, &self.owner).await
            };
            match result {
                Ok(()) => self.released = true,
                Err(err) => {
                    tracing::warn!(
                        "Could not release melt lease for {}: {}",
                        self.quote_id,
                        err
                    );
                }
            }
        }
    }
}

async fn release_owner(db: &DynMintDatabase, quote_id: &QuoteId, owner: &str) -> Result<(), Error> {
    let mut tx = db.begin_transaction().await?;
    tx.unlock_melt_quote(quote_id, owner).await?;
    tx.commit().await?;
    Ok(())
}

impl Drop for MeltLease {
    fn drop(&mut self) {
        let heartbeat = self.heartbeat.take();
        if let Some(ref handle) = heartbeat {
            handle.abort();
        }
        if !self.released && !self.lost.is_cancelled() {
            let db = self.db.clone();
            let quote_id = self.quote_id.clone();
            let owner = self.owner.clone();
            let permit = self.cleanup.track();
            // Spawned on the lease's own runtime: the dropping thread may
            // not be inside one.
            self.runtime.spawn(async move {
                let _permit = permit;
                if let Some(heartbeat) = heartbeat {
                    let _ = heartbeat.await;
                }
                if let Err(err) = release_owner(&db, &quote_id, &owner).await {
                    tracing::warn!("Could not release melt lease for {}: {}", quote_id, err);
                }
            });
        }
    }
}

#[cfg(test)]
#[path = "tests/lease_tests.rs"]
mod tests;
