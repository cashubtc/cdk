//! Transactional NUT-XX proof-state history shared by SQLite and PostgreSQL.

use async_trait::async_trait;
use cdk_common::database::mint::{FirehoseDatabase, FirehosePage, StoredProofEvent};
use cdk_common::database::{DbTransactionFinalizer, Error};
use cdk_common::nutxx::SequenceRange;
use cdk_common::{ProofId, State};

use super::{SQLMintDatabase, SQLTransaction};
use crate::database::{DatabaseExecutor, SqlBackend};
use crate::stmt::query;
use crate::{column_as_nullable_number, column_as_number, column_as_string, unpack_into};

impl<RM: SqlBackend> SQLTransaction<RM> {
    pub(super) async fn append_proof_events(&self) -> Result<(), Error> {
        let count = i64::try_from(self.proof_events.len())?;
        if count == 0 {
            return Ok(());
        }

        // Sequences are allocated last, in the proof transaction. The head
        // row serializes committing writers and rolls back with the events.
        let Some(next) = query(
            "UPDATE proof_firehose SET next_seq = next_seq + :count WHERE id = 0 RETURNING next_seq",
        )?
        .bind("count", count)
        .pluck(&self.inner)
        .await?
        else {
            return Ok(());
        };
        let next: i64 = column_as_number!(next);
        for (seq, (y, state)) in (next - count..next).zip(&self.proof_events) {
            query("INSERT INTO proof_event (seq, y, state) VALUES (:seq, :y, :state)")?
                .bind("seq", seq)
                .bind("y", y.as_bytes())
                .bind("state", state.to_string())
                .execute(&self.inner)
                .await?;
        }
        Ok(())
    }
}

#[async_trait]
impl<RM: SqlBackend> FirehoseDatabase for SQLMintDatabase<RM> {
    async fn enroll_firehose(&self, registration: &str) -> Result<bool, Error> {
        let tx = SQLTransaction::<RM>::new(self.pool.begin_transaction().await?);
        // SQLite starts writer transactions with BEGIN IMMEDIATE. PostgreSQL
        // must exclude proof writers until enrollment and its snapshot commit.
        if RM::Connection::name() == "postgres" {
            query("LOCK TABLE proof IN SHARE ROW EXCLUSIVE MODE")?
                .execute(&tx.inner)
                .await?;
        }
        let inserted = query(
            "INSERT INTO proof_firehose (id, next_seq, registration) VALUES (0, 0, :registration)
             ON CONFLICT (id) DO NOTHING",
        )?
        .bind("registration", registration)
        .execute(&tx.inner)
        .await?;

        if inserted == 1 {
            let incomplete = query(
                "SELECT 1 FROM proof WHERE substr(keyset_id, 1, 2) = '02'
                 AND (length(y) <> 48 OR state NOT IN ('UNSPENT', 'PENDING', 'SPENT'))
                 LIMIT 1",
            )?
            .pluck(&tx.inner)
            .await?;
            if incomplete.is_some() {
                return Err(Error::InvalidDbResponse);
            }

            let rows = query(
                "INSERT INTO proof_event (seq, y, state)
                 SELECT ROW_NUMBER() OVER (ORDER BY y) - 1, y, state
                 FROM proof WHERE length(y) = 48 AND state IN ('PENDING', 'SPENT')",
            )?
            .execute(&tx.inner)
            .await?;
            query("UPDATE proof_firehose SET next_seq = :next WHERE id = 0")?
                .bind("next", i64::try_from(rows)?)
                .execute(&tx.inner)
                .await?;
        }
        Box::new(tx).commit().await?;
        Ok(inserted == 1)
    }

    async fn firehose_registration(&self) -> Result<Option<String>, Error> {
        let conn = self.pool.acquire().await?;
        query("SELECT registration FROM proof_firehose WHERE id = 0")?
            .pluck(&conn)
            .await?
            .map(|value| Ok(column_as_string!(value)))
            .transpose()
    }

    async fn read_firehose(
        &self,
        ranges: &[SequenceRange],
        limit: i64,
    ) -> Result<FirehosePage, Error> {
        // A single statement gives the head and its page the same snapshot
        // even at PostgreSQL's default READ COMMITTED isolation.
        let predicates = (0..ranges.len())
            .map(|i| format!("seq BETWEEN :from{i} AND :to{i}"))
            .collect::<Vec<_>>()
            .join(" OR ");
        let mut stmt = query(&format!(
            "SELECT head.latest, events.seq, events.y, events.state
             FROM (SELECT next_seq - 1 AS latest FROM proof_firehose WHERE id = 0) head
             LEFT JOIN (
                 SELECT seq, y, state FROM proof_event WHERE {predicates} ORDER BY seq LIMIT :limit
             ) events ON TRUE
             ORDER BY events.seq"
        ))?
        .bind("limit", limit);
        for (i, range) in ranges.iter().enumerate() {
            stmt = stmt
                .bind(format!("from{i}"), range.from)
                .bind(format!("to{i}"), range.to.unwrap_or(i64::MAX));
        }

        let mut page = FirehosePage {
            latest: -1,
            events: Vec::new(),
        };
        let conn = self.pool.acquire().await?;
        for row in stmt.fetch_all(&conn).await? {
            unpack_into!(let (latest, seq, y, state) = row);
            page.latest = column_as_number!(latest);
            if let Some(seq) = column_as_nullable_number!(seq) {
                page.events.push(StoredProofEvent {
                    seq,
                    y: column_as_string!(y, ProofId::from_hex, ProofId::from_slice),
                    state: column_as_string!(state, str::parse::<State>),
                });
            }
        }
        Ok(page)
    }
}
