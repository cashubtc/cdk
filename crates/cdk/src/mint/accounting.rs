//! Background aggregation of durable keyset accounting.

use std::future::Future;
use std::time::Duration;

use cdk_common::database::DynMintDatabase;
use tokio_util::sync::CancellationToken;

use crate::error::Error;

/// Cadence and maximum batch size for keyset accounting aggregation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeysetAccountingConfig {
    /// Delay between aggregation passes. Must be positive.
    pub interval: Duration,
    /// Maximum events applied per transaction. Must be positive and fit in i64.
    pub batch_size: usize,
}

impl Default for KeysetAccountingConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(1),
            batch_size: 1000,
        }
    }
}

impl KeysetAccountingConfig {
    /// Validate the aggregation interval and batch size.
    pub fn validate(&self) -> Result<(), Error> {
        if self.interval.is_zero()
            || self.batch_size == 0
            || i64::try_from(self.batch_size).is_err()
        {
            return Err(Error::Custom("Keyset accounting requires a positive interval and a positive batch size fitting in i64".to_owned()));
        }
        Ok(())
    }
}

pub(super) async fn run(
    db: DynMintDatabase,
    config: KeysetAccountingConfig,
    shutdown: CancellationToken,
) {
    loop {
        if shutdown.is_cancelled() {
            break;
        }
        match db.flush_keyset_accounting(config.batch_size).await {
            Ok(count) if count == config.batch_size => continue,
            Ok(_) => {}
            Err(err) => tracing::warn!("Keyset accounting aggregation failed: {}", err),
        }
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = tokio::time::sleep(config.interval) => {},
        }
    }
}

pub(super) async fn drain_on_shutdown(
    db: &DynMintDatabase,
    batch_size: usize,
    grace: Duration,
) -> Result<(), Error> {
    drain_batches_with_deadline(batch_size, grace, || db.flush_keyset_accounting(batch_size)).await
}

async fn drain_batches_with_deadline<F, Fut>(
    batch_size: usize,
    grace: Duration,
    mut flush_batch: F,
) -> Result<(), Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<usize, cdk_common::database::Error>>,
{
    let deadline = tokio::time::Instant::now() + grace;
    loop {
        match tokio::time::timeout(grace, flush_batch()).await {
            Ok(Ok(count)) if count == batch_size => {
                if tokio::time::Instant::now() >= deadline {
                    tracing::warn!(
                        "Keyset accounting drain reached shutdown deadline; remaining events will be retried on restart"
                    );
                    return Ok(());
                }
                tokio::task::yield_now().await;
            }
            Ok(Ok(_)) => return Ok(()),
            Ok(Err(err)) => {
                tracing::warn!("Failed to drain keyset accounting on shutdown: {}", err);
                return Ok(());
            }
            Err(_) => {
                tracing::error!(
                    "Keyset accounting flush did not finish within {:?} on shutdown",
                    grace
                );
                return Err(Error::Internal);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_config() {
        assert!(KeysetAccountingConfig::default().validate().is_ok());
        assert!(KeysetAccountingConfig {
            interval: Duration::ZERO,
            ..Default::default()
        }
        .validate()
        .is_err());
        assert!(KeysetAccountingConfig {
            batch_size: 0,
            ..Default::default()
        }
        .validate()
        .is_err());
    }

    #[tokio::test]
    async fn mint_lifecycle_drains_batches_and_restarts_accounting() {
        use std::sync::Arc;

        use cdk_common::database::MintDatabase;
        use cdk_sql_common::database::SqlBackend;
        use cdk_sql_common::stmt::{query, Column};
        use cdk_sqlite::{MintSqliteDatabase, SqliteBackend, SqliteConfig};

        use crate::mint::MintBuilder;

        let path = std::env::temp_dir().join(format!(
            "cdk-accounting-worker-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        let config = SqliteConfig::file(&path).unwrap();
        let db = Arc::new(MintSqliteDatabase::new(config.clone()).await.unwrap());
        let backend = SqliteBackend::new(config).unwrap();
        let conn = backend.acquire().await.unwrap();
        let mint = MintBuilder::new(db.clone())
            .with_keyset_accounting(KeysetAccountingConfig {
                interval: Duration::from_secs(60),
                batch_size: 2,
            })
            .build_with_seed(db.clone(), &[42; 64])
            .await
            .unwrap();
        query("INSERT INTO keyset_accounting (event_id, keyset_id, total_issued)
            VALUES ('1', 'keyset', 1), ('2', 'keyset', 2), ('3', 'keyset', 4), ('4', 'keyset', 8), ('5', 'keyset', 16)")
            .unwrap().execute(&conn).await.unwrap();
        mint.start().await.unwrap();
        for expected in [31, 70] {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if query("SELECT total_issued FROM keyset_amounts WHERE keyset_id = 'keyset'")
                        .unwrap()
                        .pluck(&conn)
                        .await
                        .unwrap()
                        == Some(Column::Integer(expected))
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("startup must drain every full batch immediately");
            assert_eq!(
                query("SELECT COUNT(*) FROM keyset_accounting")
                    .unwrap()
                    .pluck(&conn)
                    .await
                    .unwrap(),
                Some(Column::Integer(0))
            );
            // The worker has finished its initial pass. Commit more than one
            // batch before stopping, while its next timer is still far away.
            query("INSERT INTO keyset_accounting (event_id, keyset_id, total_issued) VALUES ('7', 'keyset', 1), ('8', 'keyset', 2), ('9', 'keyset', 4)")
                .unwrap().execute(&conn).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), mint.stop())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                query("SELECT COUNT(*) FROM keyset_accounting")
                    .unwrap()
                    .pluck(&conn)
                    .await
                    .unwrap(),
                Some(Column::Integer(0))
            );
            assert_eq!(
                query("SELECT total_issued FROM keyset_amounts WHERE keyset_id = 'keyset'")
                    .unwrap()
                    .pluck(&conn)
                    .await
                    .unwrap(),
                Some(Column::Integer(expected + 7))
            );
            if expected == 31 {
                query("INSERT INTO keyset_accounting (event_id, keyset_id, total_issued) VALUES ('6', 'keyset', 32)").unwrap().execute(&conn).await.unwrap();
                mint.start().await.unwrap();
            }
        }
        db.close().await.unwrap();
        drop(conn);
        backend.close().await.unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_drain_stops_at_batch_boundary_after_deadline() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct DropCounter {
            completed: bool,
            cancelled: Arc<AtomicUsize>,
        }

        impl Drop for DropCounter {
            fn drop(&mut self) {
                if !self.completed {
                    self.cancelled.fetch_add(1, Ordering::SeqCst);
                }
            }
        }

        let completed = Arc::new(AtomicUsize::new(0));
        let cancelled = Arc::new(AtomicUsize::new(0));
        let result = drain_batches_with_deadline(2, Duration::from_secs(5), || {
            let completed = Arc::clone(&completed);
            let cancelled = Arc::clone(&cancelled);
            async move {
                let mut guard = DropCounter {
                    completed: false,
                    cancelled,
                };
                // Each batch takes 3s: batch 2 crosses the 5s deadline but
                // must finish cleanly instead of being cancelled mid-flight.
                tokio::time::sleep(Duration::from_secs(3)).await;
                guard.completed = true;
                completed.fetch_add(1, Ordering::SeqCst);
                Ok(2)
            }
        })
        .await;

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(completed.load(Ordering::SeqCst), 2);
        assert_eq!(cancelled.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_drain_errors_when_single_batch_hangs_past_grace() {
        let result = drain_batches_with_deadline(2, Duration::from_secs(5), || async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok(2)
        })
        .await;

        assert!(matches!(result, Err(Error::Internal)), "{result:?}");
    }

    #[tokio::test]
    async fn stop_skips_accounting_drain_when_operations_remain_active() {
        use std::sync::Arc;

        use cdk_common::database::MintDatabase;
        use cdk_sql_common::database::SqlBackend;
        use cdk_sql_common::stmt::{query, Column};
        use cdk_sqlite::{MintSqliteDatabase, SqliteBackend, SqliteConfig};

        use crate::mint::MintBuilder;

        let path = std::env::temp_dir().join(format!(
            "cdk-accounting-stuck-op-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        let config = SqliteConfig::file(&path).unwrap();
        let db = Arc::new(MintSqliteDatabase::new(config.clone()).await.unwrap());
        let backend = SqliteBackend::new(config).unwrap();
        let conn = backend.acquire().await.unwrap();
        let mint = MintBuilder::new(db.clone())
            .with_keyset_accounting(KeysetAccountingConfig {
                interval: Duration::from_secs(60),
                batch_size: 2,
            })
            .build_with_seed(db.clone(), &[42; 64])
            .await
            .unwrap();
        mint.start().await.unwrap();
        // Wait for the initial empty startup pass before inserting an event.
        tokio::task::yield_now().await;
        query("INSERT INTO keyset_accounting (event_id, keyset_id, total_issued) VALUES ('1', 'keyset', 5)")
            .unwrap()
            .execute(&conn)
            .await
            .unwrap();

        let stuck = mint.operations.track();
        tokio::time::pause();
        assert!(mint.stop_with_timeout(Duration::ZERO).await.is_err());
        assert_eq!(
            query("SELECT COUNT(*) FROM keyset_accounting")
                .unwrap()
                .pluck(&conn)
                .await
                .unwrap(),
            Some(Column::Integer(1)),
            "drain must be skipped while operations remain active"
        );

        drop(stuck);
        mint.stop().await.unwrap();
        tokio::time::resume();
        assert_eq!(
            query("SELECT COUNT(*) FROM keyset_accounting")
                .unwrap()
                .pluck(&conn)
                .await
                .unwrap(),
            Some(Column::Integer(0)),
            "retry after operations become idle must drain remaining events"
        );

        db.close().await.unwrap();
        drop(conn);
        backend.close().await.unwrap();
        std::fs::remove_file(path).unwrap();
    }
}
