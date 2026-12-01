//! Durable keyset accounting and atomic batch aggregation.

use std::collections::BTreeMap;

use cdk_common::database::Error;

use super::{SQLMintDatabase, SQLTransaction};
use crate::database::{ConnectionWithTransaction, DatabaseExecutor};
use crate::pool::DatabasePool;
use crate::stmt::query;
use crate::{column_as_number, column_as_string, unpack_into};

const DELETE_BATCH_SIZE: usize = 1000;

impl<RM> SQLTransaction<RM>
where
    RM: DatabasePool + 'static,
{
    pub(super) async fn journal_accounting(
        &self,
        keyset_id: String,
        issued: i64,
        redeemed: i64,
        fees: i64,
    ) -> Result<(), Error> {
        if issued == 0 && redeemed == 0 && fees == 0 {
            return Ok(());
        }
        query(
            "INSERT INTO keyset_accounting
             (event_id, keyset_id, total_issued, total_redeemed, fee_collected)
             VALUES (:event_id, :keyset_id, :issued, :redeemed, :fees)",
        )?
        .bind("event_id", uuid::Uuid::new_v4().to_string())
        .bind("keyset_id", keyset_id)
        .bind("issued", issued)
        .bind("redeemed", redeemed)
        .bind("fees", fees)
        .execute(&self.inner)
        .await?;
        Ok(())
    }
}

impl<RM> SQLMintDatabase<RM>
where
    RM: DatabasePool + 'static,
{
    pub(super) async fn flush_accounting(&self, batch_size: usize) -> Result<usize, Error> {
        if batch_size == 0 {
            return Err(Error::Internal(
                "Accounting batch size must be positive".to_owned(),
            ));
        }
        let batch_size = i64::try_from(batch_size)?;
        let conn = self
            .pool
            .get()
            .await
            .map_err(|e| Error::Database(Box::new(e)))?;
        let tx = ConnectionWithTransaction::new(conn).await?;
        match Self::flush_accounting_tx(&tx, batch_size).await {
            Ok(count) => {
                tx.commit().await?;
                Ok(count)
            }
            Err(err) => {
                if let Err(rollback_err) = tx.rollback().await {
                    tracing::warn!(
                        "Failed to roll back keyset accounting transaction: {}",
                        rollback_err
                    );
                }
                Err(err)
            }
        }
    }

    async fn flush_accounting_tx<DB>(tx: &DB, batch_size: i64) -> Result<usize, Error>
    where
        DB: DatabaseExecutor,
    {
        let locks = if RM::Connection::name() == "postgres" {
            "FOR UPDATE SKIP LOCKED"
        } else {
            ""
        };
        let rows = query(&format!(
            "SELECT k.event_id, k.keyset_id, k.total_issued, k.total_redeemed, k.fee_collected
             FROM keyset_accounting k
             WHERE NOT EXISTS (
                 SELECT 1
                 FROM keyset_amounts a
                 WHERE a.keyset_id = k.keyset_id
                   AND (
                       a.total_issued > :max - k.total_issued
                       OR a.total_redeemed > :max - k.total_redeemed
                       OR a.fee_collected > :max - k.fee_collected
                   )
             )
             ORDER BY k.event_id
             LIMIT :batch_size {locks}"
        ))?
        .bind("max", i64::MAX)
        .bind("batch_size", batch_size)
        .fetch_all(tx)
        .await?;

        if rows.is_empty() {
            let has_overflow = query(&format!(
                "SELECT 1
                 FROM keyset_accounting k
                 WHERE EXISTS (
                     SELECT 1
                     FROM keyset_amounts a
                     WHERE a.keyset_id = k.keyset_id
                       AND (
                           a.total_issued > :max - k.total_issued
                           OR a.total_redeemed > :max - k.total_redeemed
                           OR a.fee_collected > :max - k.fee_collected
                       )
                 )
                 LIMIT 1 {locks}"
            ))?
            .bind("max", i64::MAX)
            .fetch_one(tx)
            .await?
            .is_some();
            if has_overflow {
                return Err(Error::Internal("Keyset accounting overflow".to_owned()));
            }
            return Ok(0);
        }

        let mut events_by_keyset = BTreeMap::<String, Vec<(String, [i64; 3])>>::new();
        for row in rows {
            unpack_into!(let (event_id, keyset_id, issued, redeemed, fees) = row);
            let deltas: [i64; 3] = [
                column_as_number!(issued),
                column_as_number!(redeemed),
                column_as_number!(fees),
            ];
            events_by_keyset
                .entry(column_as_string!(keyset_id))
                .or_default()
                .push((column_as_string!(event_id), deltas));
        }

        let mut applied_ids = Vec::new();
        let mut overflowed_events = 0usize;

        // All workers visit shared totals in the same order.
        for (keyset_id, events) in events_by_keyset {
            let combined = events.iter().try_fold([0_i64; 3], |mut acc, (_, deltas)| {
                for (value, delta) in acc.iter_mut().zip(*deltas) {
                    *value = value.checked_add(delta)?;
                }
                Some(acc)
            });

            if let Some(totals) = combined {
                if Self::apply_keyset_delta(tx, &keyset_id, totals).await? {
                    applied_ids.extend(events.into_iter().map(|(event_id, _)| event_id));
                    continue;
                }
                if events.len() == 1 {
                    overflowed_events += 1;
                    tracing::error!(
                        "Keyset {} accounting overflow: retaining 1 unapplied event",
                        keyset_id
                    );
                    continue;
                }
            }

            // Apply events for this keyset individually so any prefix that fits
            // still drains and only overflowing events remain for later retry.
            let mut skipped = 0usize;
            for (event_id, deltas) in events {
                if Self::apply_keyset_delta(tx, &keyset_id, deltas).await? {
                    applied_ids.push(event_id);
                } else {
                    skipped += 1;
                }
            }
            if skipped > 0 {
                overflowed_events += skipped;
                tracing::error!(
                    "Keyset {} accounting overflow: retaining {} unapplied event(s)",
                    keyset_id,
                    skipped
                );
            }
        }

        if applied_ids.is_empty() && overflowed_events > 0 {
            return Err(Error::Internal("Keyset accounting overflow".to_owned()));
        }

        let count = applied_ids.len();
        // Bound statement parameters independently of the configured event batch.
        for chunk in applied_ids.chunks(DELETE_BATCH_SIZE) {
            let deleted = query("DELETE FROM keyset_accounting WHERE event_id IN (:ids)")?
                .bind_vec("ids", chunk.to_vec())?
                .execute(tx)
                .await?;
            if deleted != chunk.len() {
                return Err(Error::ConcurrentUpdate);
            }
        }
        Ok(count)
    }

    async fn apply_keyset_delta<DB>(
        tx: &DB,
        keyset_id: &str,
        deltas: [i64; 3],
    ) -> Result<bool, Error>
    where
        DB: DatabaseExecutor,
    {
        let [issued, redeemed, fees] = deltas;
        let affected = query(
            "INSERT INTO keyset_amounts (keyset_id, total_issued, total_redeemed, fee_collected)
             VALUES (:keyset_id, :issued, :redeemed, :fees)
             ON CONFLICT (keyset_id) DO UPDATE SET
                 total_issued = keyset_amounts.total_issued + EXCLUDED.total_issued,
                 total_redeemed = keyset_amounts.total_redeemed + EXCLUDED.total_redeemed,
                 fee_collected = keyset_amounts.fee_collected + EXCLUDED.fee_collected
             WHERE keyset_amounts.total_issued <= :max - EXCLUDED.total_issued
               AND keyset_amounts.total_redeemed <= :max - EXCLUDED.total_redeemed
               AND keyset_amounts.fee_collected <= :max - EXCLUDED.fee_collected",
        )?
        .bind("keyset_id", keyset_id.to_owned())
        .bind("issued", issued)
        .bind("redeemed", redeemed)
        .bind("fees", fees)
        .bind("max", i64::MAX)
        .execute(tx)
        .await?;
        Ok(affected == 1)
    }
}
