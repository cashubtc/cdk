//! Delegate state, separated from the native mint's proof ledger.

use std::collections::HashMap;

use cdk_common::database::mint::{DelegationDatabase, MirrorApply, MirrorCursor};
use cdk_common::database::{DbTransactionFinalizer, Error};
use cdk_common::mint_url::MintUrl;
use cdk_common::nutxx::{DelegateFor, ProofStateEvent};
use cdk_common::{Id, KeySet, State};

use super::{SQLMintDatabase, SQLTransaction};
use crate::database::SqlBackend;
use crate::stmt::query;
use crate::{column_as_number, column_as_string, unpack_into};

#[async_trait::async_trait]
impl<RM: SqlBackend> DelegationDatabase for SQLMintDatabase<RM> {
    async fn enroll_source(
        &self,
        issuer: &MintUrl,
        registration: &str,
        previous_registration: Option<&str>,
        keysets: &[KeySet],
    ) -> Result<bool, Error> {
        let issuer = issuer.to_string();
        let tx = SQLTransaction::<RM>::new(self.pool.begin_transaction().await?);
        let written = query(
            "INSERT INTO delegation_source (issuer, registration) VALUES (:issuer, :registration)
             ON CONFLICT (issuer) DO UPDATE SET registration = excluded.registration,
                bootstrapped = CASE WHEN delegation_source.registration = excluded.registration
                    THEN delegation_source.bootstrapped ELSE 0 END
             WHERE delegation_source.registration = excluded.registration
                OR delegation_source.registration = :previous",
        )?
        .bind("issuer", issuer.as_str())
        .bind("registration", registration)
        .bind("previous", previous_registration)
        .execute(&tx.inner)
        .await?;
        if written == 0 {
            return Ok(false);
        }

        for keyset in keysets {
            let encoded = serde_json::to_string(keyset)?;
            let stored = query(
                "INSERT INTO delegation_keyset (id, issuer, keyset)
                 VALUES (:id, :issuer, :keyset)
                 ON CONFLICT (id) DO UPDATE SET id = excluded.id
                 WHERE delegation_keyset.issuer = excluded.issuer RETURNING keyset",
            )?
            .bind("id", keyset.id.to_string())
            .bind("issuer", issuer.as_str())
            .bind("keyset", encoded.as_str())
            .pluck(&tx.inner)
            .await?;
            if stored.is_none_or(
                |stored| !matches!(stored, crate::stmt::Column::Text(value) if value == encoded),
            ) {
                return Ok(false);
            }
        }
        Box::new(tx).commit().await?;
        Ok(true)
    }

    async fn delegation_source(&self, issuer: &MintUrl) -> Result<Option<String>, Error> {
        let conn = self.pool.acquire().await?;
        query("SELECT registration FROM delegation_source WHERE issuer = :issuer")?
            .bind("issuer", issuer.to_string())
            .pluck(&conn)
            .await?
            .map(|value| Ok(column_as_string!(value)))
            .transpose()
    }

    async fn delegation_sources(&self) -> Result<Vec<(MintUrl, String)>, Error> {
        let conn = self.pool.acquire().await?;
        query("SELECT issuer, registration FROM delegation_source ORDER BY issuer")?
            .fetch_all(&conn)
            .await?
            .into_iter()
            .map(|row| {
                unpack_into!(let (issuer, registration) = row);
                Ok((
                    column_as_string!(issuer, str::parse::<MintUrl>),
                    column_as_string!(registration),
                ))
            })
            .collect()
    }

    async fn delegate_coverage(&self) -> Result<Vec<DelegateFor>, Error> {
        let conn = self.pool.acquire().await?;
        let mut coverage = Vec::<DelegateFor>::new();
        for row in query(
            "SELECT source.issuer, keys.id FROM delegation_source source
             JOIN delegation_keyset keys ON source.issuer = keys.issuer
             WHERE source.bootstrapped = 1 AND source.suspended = 0
             ORDER BY source.issuer, keys.id",
        )?
        .fetch_all(&conn)
        .await?
        {
            unpack_into!(let (issuer, id) = row);
            let issuer: MintUrl = column_as_string!(issuer, str::parse::<MintUrl>);
            let id: Id = column_as_string!(id, str::parse::<Id>);
            match coverage.last_mut() {
                Some(entry) if entry.mint_url == issuer => entry.keysets.push(id),
                _ => coverage.push(DelegateFor {
                    mint_url: issuer,
                    keysets: vec![id],
                }),
            }
        }
        Ok(coverage)
    }

    async fn delegated_keyset(&self, id: Id) -> Result<Option<(MintUrl, KeySet)>, Error> {
        let conn = self.pool.acquire().await?;
        let row = query(
            "SELECT keys.issuer, keys.keyset FROM delegation_keyset keys
             JOIN delegation_source source ON source.issuer = keys.issuer
             WHERE keys.id = :id AND source.bootstrapped = 1 AND source.suspended = 0",
        )?
        .bind("id", id.to_string())
        .fetch_one(&conn)
        .await?;
        row.map(|row| {
            unpack_into!(let (issuer, keyset) = row);
            Ok((
                column_as_string!(issuer, str::parse::<MintUrl>),
                serde_json::from_str(&column_as_string!(keyset))?,
            ))
        })
        .transpose()
    }

    async fn delegated_keyset_issuer(&self, id: Id) -> Result<Option<MintUrl>, Error> {
        let conn = self.pool.acquire().await?;
        query("SELECT issuer FROM delegation_keyset WHERE id = :id")?
            .bind("id", id.to_string())
            .pluck(&conn)
            .await?
            .map(|column| Ok(column_as_string!(column, str::parse::<MintUrl>)))
            .transpose()
    }

    async fn delegated_states(
        &self,
        issuer: &MintUrl,
        hashes: &[String],
    ) -> Result<Vec<State>, Error> {
        let conn = self.pool.acquire().await?;
        super::redemption::states(&conn, issuer, hashes).await
    }

    async fn mirror_cursor(&self, issuer: &MintUrl) -> Result<MirrorCursor, Error> {
        let conn = self.pool.acquire().await?;
        let row = query(
            "SELECT cursor, suspended, bootstrapped FROM delegation_source WHERE issuer = :issuer",
        )?
        .bind("issuer", issuer.to_string())
        .fetch_one(&conn)
        .await?
        .ok_or(Error::InvalidDbResponse)?;
        decode_cursor(row)
    }

    async fn apply_mirror_events(
        &self,
        issuer: &MintUrl,
        registration: &str,
        events: &[ProofStateEvent],
        bootstrap: bool,
    ) -> Result<MirrorApply, Error> {
        let issuer = issuer.to_string();
        let tx = SQLTransaction::<RM>::new(self.pool.begin_transaction().await?);
        let row = query(
            "UPDATE delegation_source SET cursor = cursor
             WHERE issuer = :issuer AND registration = :registration
             RETURNING cursor, suspended, bootstrapped",
        )?
        .bind("issuer", issuer.as_str())
        .bind("registration", registration)
        .fetch_one(&tx.inner)
        .await?;
        let Some(row) = row else {
            return Ok(MirrorApply::RegistrationChanged);
        };
        let mut cursor = decode_cursor(row)?;
        if cursor.suspended {
            return Ok(MirrorApply::Suspended);
        }

        let mut next = cursor.seq;
        let mut states = HashMap::new();
        for event in events {
            let conflict = if event.seq <= cursor.seq {
                !event_matches(&tx, &issuer, event).await?
            } else if next.checked_add(1) != Some(event.seq) {
                return Ok(MirrorApply::Gap);
            } else {
                next = event.seq;
                let previous = match states.insert(event.proof_hash.as_str(), event.state) {
                    Some(state) => Some(state),
                    None => mirror_state(&tx.inner, &issuer, &event.proof_hash).await?,
                };
                previous == Some(State::Spent) && event.state != State::Spent
            };
            if conflict {
                suspend(&tx.inner, issuer.as_str(), registration).await?;
                Box::new(tx).commit().await?;
                return Ok(MirrorApply::Suspended);
            }
        }

        for event in events.iter().filter(|event| event.seq > cursor.seq) {
            query(
                "INSERT INTO delegation_event (issuer, seq, proof_hash, state)
                 VALUES (:issuer, :seq, :hash, :state)",
            )?
            .bind("issuer", issuer.as_str())
            .bind("seq", event.seq)
            .bind("hash", event.proof_hash.as_str())
            .bind("state", event.state.to_string())
            .execute(&tx.inner)
            .await?;
        }
        for (hash, state) in states {
            query(
                "INSERT INTO delegation_mirror (issuer, proof_hash, state)
                 VALUES (:issuer, :hash, :state)
                 ON CONFLICT (issuer, proof_hash) DO UPDATE SET state = excluded.state",
            )?
            .bind("issuer", issuer.as_str())
            .bind("hash", hash)
            .bind("state", state.to_string())
            .execute(&tx.inner)
            .await?;
        }
        cursor.seq = next;
        cursor.bootstrapped |= bootstrap;
        query(
            "UPDATE delegation_source SET cursor = :seq, bootstrapped = :bootstrapped
             WHERE issuer = :issuer",
        )?
        .bind("seq", cursor.seq)
        .bind("bootstrapped", i64::from(cursor.bootstrapped))
        .bind("issuer", issuer.as_str())
        .execute(&tx.inner)
        .await?;
        Box::new(tx).commit().await?;
        Ok(MirrorApply::Applied(cursor))
    }

    async fn suspend_mirror(&self, issuer: &MintUrl, registration: &str) -> Result<(), Error> {
        let conn = self.pool.acquire().await?;
        suspend(&conn, &issuer.to_string(), registration).await
    }

    async fn mirrored_state(
        &self,
        issuer: &MintUrl,
        proof_hash: &str,
    ) -> Result<Option<State>, Error> {
        let conn = self.pool.acquire().await?;
        mirror_state(&conn, &issuer.to_string(), proof_hash).await
    }
}

fn decode_cursor(row: Vec<crate::stmt::Column>) -> Result<MirrorCursor, Error> {
    unpack_into!(let (seq, suspended, bootstrapped) = row);
    let suspended: i64 = column_as_number!(suspended);
    let bootstrapped: i64 = column_as_number!(bootstrapped);
    Ok(MirrorCursor {
        seq: column_as_number!(seq),
        suspended: suspended != 0,
        bootstrapped: bootstrapped != 0,
    })
}

async fn event_matches<RM: SqlBackend>(
    tx: &SQLTransaction<RM>,
    issuer: &str,
    event: &ProofStateEvent,
) -> Result<bool, Error> {
    let row = query(
        "SELECT proof_hash, state FROM delegation_event WHERE issuer = :issuer AND seq = :seq",
    )?
    .bind("issuer", issuer)
    .bind("seq", event.seq)
    .fetch_one(&tx.inner)
    .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    unpack_into!(let (hash, state) = row);
    let hash: String = column_as_string!(hash);
    let state: State = column_as_string!(state, str::parse::<State>);
    Ok(hash == event.proof_hash && state == event.state)
}

async fn suspend(
    executor: &impl crate::database::DatabaseExecutor,
    issuer: &str,
    registration: &str,
) -> Result<(), Error> {
    query("UPDATE delegation_source SET suspended = 1 WHERE issuer = :issuer AND registration = :registration")?
        .bind("issuer", issuer)
        .bind("registration", registration)
        .execute(executor)
        .await?;
    Ok(())
}

async fn mirror_state(
    executor: &impl crate::database::DatabaseExecutor,
    issuer: &str,
    hash: &str,
) -> Result<Option<State>, Error> {
    query("SELECT state FROM delegation_mirror WHERE issuer = :issuer AND proof_hash = :hash")?
        .bind("issuer", issuer)
        .bind("hash", hash)
        .pluck(executor)
        .await?
        .map(|value| Ok(column_as_string!(value, str::parse::<State>)))
        .transpose()
}
