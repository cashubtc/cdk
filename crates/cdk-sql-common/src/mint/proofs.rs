//! Proofs database implementation

use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;

use async_trait::async_trait;
use cdk_common::database::mint::Acquired;
use cdk_common::database::{self, Error, MintProofsDatabase};
use cdk_common::mint::{Operation, ProofsWithState};
use cdk_common::quote_id::QuoteId;
use cdk_common::secret::Secret;
use cdk_common::util::unix_time;
use cdk_common::{Amount, Id, Proof, ProofId, Proofs, State, Witness};

use super::{SQLMintDatabase, SQLTransaction};
use crate::common::column_as_point;
use crate::database::{DatabaseExecutor, SqlBackend};
use crate::stmt::{query, Column};
use crate::{column_as_nullable_string, column_as_number, column_as_string, unpack_into};

/// Maximum inputs whose digests are recorded by one statement
const INPUT_DIGEST_BATCH_SIZE: usize = 100;

pub(super) async fn get_current_states<C>(
    conn: &C,
    ys: &[ProofId],
    for_update: bool,
) -> Result<HashMap<ProofId, State>, Error>
where
    C: DatabaseExecutor + Send + Sync,
{
    let for_update_clause = if for_update { "FOR UPDATE" } else { "" };

    query(&format!(
        r#"SELECT y, state FROM proof WHERE y IN (:ys) ORDER BY y {}"#,
        for_update_clause
    ))?
    .bind_vec("ys", ys.iter().map(|y| y.to_bytes().to_vec()).collect())?
    .fetch_all(conn)
    .await?
    .into_iter()
    .map(|row| {
        Ok((
            column_as_string!(&row[0], ProofId::from_hex, ProofId::from_slice),
            column_as_string!(&row[1], State::from_str),
        ))
    })
    .collect::<Result<HashMap<_, _>, _>>()
}

/// Parse a stored witness by its proof's keyset version
fn parse_stored_witness(witness: Option<String>, keyset_id: &Id) -> Option<Witness> {
    witness.and_then(|w| Witness::from_stored_json(&w, keyset_id).ok())
}

pub(super) fn sql_row_to_proof(row: Vec<Column>) -> Result<Proof, Error> {
    unpack_into!(
        let (
            amount,
            keyset_id,
            secret,
            c,
            witness
        ) = row
    );

    let amount: u64 = column_as_number!(amount);
    let keyset_id = column_as_string!(keyset_id, Id::from_str);
    Ok(Proof {
        amount: Amount::from(amount),
        keyset_id,
        secret: column_as_string!(secret, Secret::from_str),
        c: column_as_point(&c, &keyset_id)?,
        witness: parse_stored_witness(column_as_nullable_string!(witness), &keyset_id),
        dleq: None,
        p2pk_e: None,
        spend_info: None,
    })
}

pub(super) fn sql_row_to_proof_with_state(row: Vec<Column>) -> Result<(Proof, State), Error> {
    unpack_into!(
        let (
            keyset_id, amount, secret, c, witness, state
        ) = row
    );

    let amount: u64 = column_as_number!(amount);
    let state = column_as_nullable_string!(state)
        .and_then(|s| State::from_str(&s).ok())
        .unwrap_or(State::Pending);

    let keyset_id = column_as_string!(keyset_id, Id::from_str, Id::from_bytes);
    Ok((
        Proof {
            amount: Amount::from(amount),
            keyset_id,
            secret: column_as_string!(secret, Secret::from_str),
            c: column_as_point(&c, &keyset_id)?,
            witness: parse_stored_witness(column_as_nullable_string!(witness), &keyset_id),
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        },
        state,
    ))
}

/// Reads the `y` primary key of a proof row.
fn sql_column_to_y(column: Column) -> Result<ProofId, Error> {
    Ok(column_as_string!(
        column,
        ProofId::from_hex,
        ProofId::from_slice
    ))
}

/// Reads a row that holds only the `y` primary key of a proof.
fn sql_row_to_y(row: Vec<Column>) -> Result<ProofId, Error> {
    unpack_into!(
        let (
            y
        ) = row
    );

    sql_column_to_y(y)
}

pub(super) fn sql_row_to_hashmap_amount(row: Vec<Column>) -> Result<(Id, Amount), Error> {
    unpack_into!(
        let (
            keyset_id, amount
        ) = row
    );

    let amount: u64 = column_as_number!(amount);
    Ok((
        column_as_string!(keyset_id, Id::from_str, Id::from_bytes),
        Amount::from(amount),
    ))
}

#[async_trait]
impl<RM> database::MintProofsTransaction for SQLTransaction<RM>
where
    RM: SqlBackend + 'static,
{
    type Err = Error;

    /// Adds proofs to the database with initial state `Unspent`.
    ///
    /// This method first checks if any of the proofs already exist in the database.
    /// If a proof exists and is spent, returns [`Error::AttemptUpdateSpentProof`].
    /// If a proof exists in any other state, returns [`Error::Duplicate`].
    ///
    /// On success, returns the proofs wrapped in [`Acquired<ProofsWithState>`] with
    /// state set to `Unspent`, indicating the rows are locked for the duration of
    /// the transaction.
    async fn add_proofs(
        &mut self,
        proofs: Proofs,
        ys: &[ProofId],
        quote_id: Option<QuoteId>,
        operation: &Operation,
    ) -> Result<Acquired<ProofsWithState>, Self::Err> {
        if proofs.len() != ys.len() {
            return Err(database::Error::Internal(
                "Proofs and Ys have different lengths".to_string(),
            ));
        }

        let current_time = unix_time();

        let mut ordered_proofs = ys
            .iter()
            .zip(proofs.iter())
            .map(|(y, proof)| (y.to_bytes().to_vec(), proof))
            .collect::<Vec<_>>();
        ordered_proofs.sort_unstable_by(|(left_y, _), (right_y, _)| left_y.cmp(right_y));

        // Check any previous proof, this query should return None in order to proceed storing
        // Any result here would error
        match query(r#"SELECT state FROM proof WHERE y IN (:ys) ORDER BY y LIMIT 1 FOR UPDATE"#)?
            .bind_vec(
                "ys",
                ordered_proofs.iter().map(|(y, _)| y.clone()).collect(),
            )?
            .pluck(&self.inner)
            .await?
            .map(|state| Ok::<_, Error>(column_as_string!(&state, State::from_str)))
            .transpose()?
        {
            Some(State::Spent) => Err(database::Error::AttemptUpdateSpentProof),
            Some(_) => Err(database::Error::Duplicate),
            None => Ok(()), // no previous record
        }?;

        for (y, proof) in ordered_proofs {
            query(
                r#"
                  INSERT INTO proof
                  (y, amount, keyset_id, secret, c, witness, state, quote_id, created_time, operation_kind, operation_id)
                  VALUES
                  (:y, :amount, :keyset_id, :secret, :c, :witness, :state, :quote_id, :created_time, :operation_kind, :operation_id)
                  "#,
            )?
            .bind("y", y)
            .bind("amount", i64::try_from(proof.amount.to_u64())?)
            .bind("keyset_id", proof.keyset_id.to_string())
            .bind("secret", proof.secret.to_string())
            .bind("c", proof.c.to_bytes().to_vec())
            .bind(
                "witness",
                proof.witness.clone().and_then(|w| serde_json::to_string(&w).inspect_err(|e| tracing::error!("Failed to serialize witness: {:?}", e)).ok()),
            )
            .bind("state", "UNSPENT".to_string())
            .bind("quote_id", quote_id.clone().map(|q| q.to_string()))
            .bind("created_time", i64::try_from(current_time)?)
            .bind("operation_kind", operation.kind().to_string())
            .bind("operation_id", operation.id().to_string())
            .execute(&self.inner)
            .await?;
        }

        Ok(ProofsWithState::new(proofs, ys.to_vec(), State::Unspent)?.into())
    }

    /// Updates all proofs to the given state in the database.
    ///
    /// Also updates the `state` field on the [`ProofsWithState`] wrapper to reflect
    /// the new state after the database update succeeds.
    ///
    /// When the new state is `Spent`, this method also updates the `keyset_amounts`
    /// table to track the total redeemed amount per keyset for analytics purposes.
    ///
    /// # Prerequisites
    ///
    /// The proofs must have been previously acquired via `add_proofs`
    /// or `get_proofs` to ensure they are locked within the current transaction.
    async fn update_proofs_state(
        &mut self,
        proofs: &mut Acquired<ProofsWithState>,
        new_state: State,
    ) -> Result<(), Self::Err> {
        let ys = proofs.ys();

        let affected = query(
            r#"UPDATE proof SET state = :new_state WHERE y IN (:ys) AND state = :old_state"#,
        )?
        .bind("new_state", new_state.to_string())
        .bind("old_state", proofs.state.to_string())
        .bind_vec("ys", ys.iter().map(|y| y.to_bytes().to_vec()).collect())?
        .execute(&self.inner)
        .await?;

        if affected != ys.len() {
            return Err(Error::ConcurrentUpdate);
        }

        if new_state == State::Spent {
            query(
                    r#"
                    INSERT INTO keyset_amounts (keyset_id, total_issued, total_redeemed)
                    SELECT keyset_id, 0, COALESCE(SUM(amount), 0)
                    FROM proof
                    WHERE y IN (:ys)
                    GROUP BY keyset_id
                    ORDER BY keyset_id
                    ON CONFLICT (keyset_id)
                    DO UPDATE SET total_redeemed = keyset_amounts.total_redeemed + EXCLUDED.total_redeemed
                    "#,
                )?
                .bind_vec("ys", ys.iter().map(|y| y.to_bytes().to_vec()).collect())?
                .execute(&self.inner)
                .await?;
        }

        if (new_state != proofs.state && matches!(new_state, State::Spent | State::Pending))
            || (proofs.state == State::Pending && new_state == State::Unspent)
        {
            self.proof_events
                .extend(ys.iter().filter(|y| y.is_v3()).map(|y| (*y, new_state)));
        }
        proofs.state = new_state;

        Ok(())
    }

    async fn add_input_digests(
        &mut self,
        digests: &[(ProofId, [u8; 32])],
    ) -> Result<(), Self::Err> {
        // One statement per chunk instead of one per input. Later entries for
        // the same Y win, as with sequential updates.
        let digests: BTreeMap<Vec<u8>, String> = digests
            .iter()
            .map(|(y, digest)| (y.to_bytes().to_vec(), cdk_common::util::hex::encode(digest)))
            .collect();
        let digests = digests.into_iter().collect::<Vec<_>>();

        for chunk in digests.chunks(INPUT_DIGEST_BATCH_SIZE) {
            let cases = (0..chunk.len())
                .map(|i| format!("WHEN :y{i} THEN :digest{i}"))
                .collect::<Vec<_>>()
                .join(" ");
            let mut statement = query(&format!(
                r#"UPDATE proof SET input_digest = CASE y {cases} END WHERE y IN (:ys)"#
            ))?;
            for (i, (y, digest)) in chunk.iter().enumerate() {
                statement = statement
                    .bind(format!("y{i}"), y.clone())
                    .bind(format!("digest{i}"), digest.clone());
            }
            let updated = statement
                .bind_vec("ys", chunk.iter().map(|(y, _)| y.clone()).collect())?
                .execute(&self.inner)
                .await?;
            if updated != chunk.len() {
                return Err(Error::Internal(format!(
                    "Input digests recorded for {updated} of {} stored proofs",
                    chunk.len()
                )));
            }
        }
        Ok(())
    }

    async fn remove_proofs(
        &mut self,
        ys: &[ProofId],
        _quote_id: Option<QuoteId>,
    ) -> Result<(), Self::Err> {
        // Acquire all rows that can be deleted in primary-key order. This keeps
        // concurrent proof cleanup and finalization from locking batches in
        // different orders.
        query(
            r#"
            SELECT y
            FROM proof
            WHERE y IN (:ys) AND state NOT IN (:exclude_state)
            ORDER BY y
            FOR UPDATE
            "#,
        )?
        .bind_vec("ys", ys.iter().map(|y| y.to_bytes().to_vec()).collect())?
        .bind_vec("exclude_state", vec![State::Spent.to_string()])?
        .fetch_all(&self.inner)
        .await?;

        let deleted = query(
            r#"
            DELETE FROM proof WHERE y IN (:ys) AND state NOT IN (:exclude_state)
            RETURNING y, state
            "#,
        )?
        .bind_vec("ys", ys.iter().map(|y| y.to_bytes().to_vec()).collect())?
        .bind_vec("exclude_state", vec![State::Spent.to_string()])?
        .fetch_all(&self.inner)
        .await?;

        // Cleanup can commit a partial deletion if some rows were already
        // missing or spent. Record releases for the rows actually removed.
        let total_deleted = deleted.len();
        for row in deleted {
            unpack_into!(let (y, state) = row);
            if column_as_string!(state) == "PENDING" {
                let y = column_as_string!(y, ProofId::from_hex, ProofId::from_slice);
                if y.is_v3() {
                    self.proof_events.push((y, State::Unspent));
                }
            }
        }

        if total_deleted != ys.len() {
            // Query current states to provide detailed logging
            let current_states = get_current_states(&self.inner, ys, true).await?;

            let missing_count = ys.len() - current_states.len();
            let spent_count = current_states
                .values()
                .filter(|s| **s == State::Spent)
                .count();

            if missing_count > 0 {
                tracing::warn!(
                    "remove_proofs: {} of {} proofs do not exist in database (already removed?)",
                    missing_count,
                    ys.len()
                );
            }

            if spent_count > 0 {
                tracing::warn!(
                    "remove_proofs: {} of {} proofs are in Spent state and cannot be removed",
                    spent_count,
                    ys.len()
                );
            }

            tracing::debug!(
                "remove_proofs details: requested={}, deleted={}, missing={}, spent={}",
                ys.len(),
                total_deleted,
                missing_count,
                spent_count
            );

            return Err(Self::Err::AttemptRemoveSpentProof);
        }

        Ok(())
    }

    async fn get_proof_ys_by_quote_id(
        &mut self,
        quote_id: &QuoteId,
    ) -> Result<Vec<ProofId>, Self::Err> {
        Ok(query(
            r#"
            SELECT
                y
            FROM
                proof
            WHERE
                quote_id = :quote_id
            ORDER BY y
            FOR UPDATE
            "#,
        )?
        .bind("quote_id", quote_id.to_string())
        .fetch_all(&self.inner)
        .await?
        .into_iter()
        .map(sql_row_to_y)
        .collect::<Result<Vec<_>, _>>()?)
    }

    async fn get_proof_ys_by_operation_id(
        &mut self,
        operation_id: &uuid::Uuid,
    ) -> Result<Vec<ProofId>, Self::Err> {
        Ok(query(
            r#"
            SELECT
                y
            FROM
                proof
            WHERE
                operation_id = :operation_id
            "#,
        )?
        .bind("operation_id", operation_id.to_string())
        .fetch_all(&self.inner)
        .await?
        .into_iter()
        .map(sql_row_to_y)
        .collect::<Result<Vec<_>, _>>()?)
    }

    async fn get_proofs(&mut self, ys: &[ProofId]) -> Result<Acquired<ProofsWithState>, Self::Err> {
        let rows = query(
            r#"
             SELECT
                 keyset_id,
                 amount,
                 secret,
                 c,
                 witness,
                 state,
                 y
             FROM
                 proof
             WHERE
                 y IN (:ys)
             ORDER BY y
             FOR UPDATE
             "#,
        )?
        .bind_vec("ys", ys.iter().map(|y| y.to_bytes().to_vec()).collect())?
        .fetch_all(&self.inner)
        .await?;

        if rows.is_empty() || rows.len() != ys.len() {
            return Err(database::Error::ProofNotFound);
        }

        let results: Vec<(ProofId, Proof, State)> = rows
            .into_iter()
            .map(|mut row| {
                let y = sql_column_to_y(row.pop().ok_or(Error::InvalidDbResponse)?)?;
                let (proof, state) = sql_row_to_proof_with_state(row)?;
                Ok((y, proof, state))
            })
            .collect::<Result<Vec<_>, Error>>()?;

        let mut proofs = Vec::with_capacity(results.len());
        let mut proof_ys = Vec::with_capacity(results.len());
        let mut first_state: Option<State> = None;

        for (y, proof, state) in results {
            if let Some(first) = first_state {
                if first != state {
                    return Err(database::Error::Internal(
                        "Proofs have inconsistent states".to_string(),
                    ));
                }
            } else {
                first_state = Some(state);
            }

            proofs.push(proof);
            proof_ys.push(y);
        }

        let state = first_state.unwrap_or(State::Unspent);
        Ok(ProofsWithState::new(proofs, proof_ys, state)?.into())
    }
}

#[async_trait]
impl<RM> MintProofsDatabase for SQLMintDatabase<RM>
where
    RM: SqlBackend + 'static,
{
    type Err = Error;

    async fn get_proofs_by_ys(&self, ys: &[ProofId]) -> Result<Vec<Option<Proof>>, Self::Err> {
        let conn = self.pool.acquire().await?;
        let mut proofs = query(
            r#"
            SELECT
                amount,
                keyset_id,
                secret,
                c,
                witness,
                y
            FROM
                proof
            WHERE
                y IN (:ys)
            "#,
        )?
        .bind_vec("ys", ys.iter().map(|y| y.to_bytes().to_vec()).collect())?
        .fetch_all(&conn)
        .await?
        .into_iter()
        .map(|mut row| {
            Ok((
                sql_column_to_y(row.pop().ok_or(Error::InvalidDbResponse)?)?,
                sql_row_to_proof(row)?,
            ))
        })
        .collect::<Result<HashMap<_, _>, Error>>()?;

        Ok(ys.iter().map(|y| proofs.remove(y)).collect())
    }

    async fn get_proof_ys_by_quote_id(
        &self,
        quote_id: &QuoteId,
    ) -> Result<Vec<ProofId>, Self::Err> {
        let conn = self.pool.acquire().await?;
        Ok(query(
            r#"
            SELECT
                y
            FROM
                proof
            WHERE
                quote_id = :quote_id
            "#,
        )?
        .bind("quote_id", quote_id.to_string())
        .fetch_all(&conn)
        .await?
        .into_iter()
        .map(sql_row_to_y)
        .collect::<Result<Vec<_>, _>>()?)
    }

    async fn get_proofs_states(&self, ys: &[ProofId]) -> Result<Vec<Option<State>>, Self::Err> {
        let conn = self.pool.acquire().await?;
        let current_states = get_current_states(&conn, ys, false).await?;

        Ok(ys.iter().map(|y| current_states.get(y).copied()).collect())
    }

    async fn get_proof_states_with_witnesses(
        &self,
        ys: &[ProofId],
    ) -> Result<Vec<Option<cdk_common::nuts::ProofState>>, Self::Err> {
        if ys.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.pool.acquire().await?;
        let states: HashMap<ProofId, cdk_common::nuts::ProofState> = query(
            r#"
            SELECT y, keyset_id, state, witness, input_digest
            FROM proof
            WHERE y IN (:ys)
            "#,
        )?
        .bind_vec("ys", ys.iter().map(|y| y.to_bytes().to_vec()).collect())?
        .fetch_all(&conn)
        .await?
        .into_iter()
        .map(|row| {
            unpack_into!(
                let (y, keyset_id, state, witness, input_digest) = row
            );
            let y = sql_column_to_y(y)?;
            let keyset_id = column_as_string!(keyset_id, Id::from_str, Id::from_bytes);
            let state = column_as_nullable_string!(state)
                .and_then(|s| State::from_str(&s).ok())
                .unwrap_or(State::Pending);
            let exposes_witness = match state {
                State::Spent => true,
                State::Pending => y.is_v3(),
                _ => false,
            };
            let (witness, input_digest) = match exposes_witness {
                true => {
                    let witness =
                        parse_stored_witness(column_as_nullable_string!(witness), &keyset_id);
                    let input_digest = column_as_nullable_string!(input_digest)
                        .map(|hex| {
                            cdk_common::util::hex::decode(&hex)
                                .ok()
                                .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
                                .ok_or_else(|| {
                                    Error::Internal("Invalid stored input digest".to_string())
                                })
                        })
                        .transpose()?;
                    (witness, input_digest)
                }
                false => (None, None),
            };
            Ok((
                y,
                cdk_common::nuts::ProofState {
                    y,
                    state,
                    witness,
                    input_digest,
                },
            ))
        })
        .collect::<Result<HashMap<_, _>, Error>>()?;

        Ok(ys.iter().map(|y| states.get(y).cloned()).collect())
    }

    async fn get_proofs_by_keyset_id(
        &self,
        keyset_id: &Id,
    ) -> Result<(Proofs, Vec<Option<State>>), Self::Err> {
        let conn = self.pool.acquire().await?;

        let (proofs, states): (Vec<Proof>, Vec<State>) = query(
            r#"
            SELECT
               keyset_id,
               amount,
               secret,
               c,
               witness,
               state
            FROM
                proof
            WHERE
                keyset_id=:keyset_id
            "#,
        )?
        .bind("keyset_id", keyset_id.to_string())
        .fetch_all(&conn)
        .await?
        .into_iter()
        .map(sql_row_to_proof_with_state)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .unzip();

        Ok((proofs, states.into_iter().map(Some).collect()))
    }

    /// Get total proofs redeemed by keyset id
    async fn get_total_redeemed(&self) -> Result<HashMap<Id, Amount>, Self::Err> {
        let conn = self.pool.acquire().await?;
        query(
            r#"
            SELECT
                keyset_id,
                total_redeemed as amount
            FROM
                keyset_amounts
        "#,
        )?
        .fetch_all(&conn)
        .await?
        .into_iter()
        .map(sql_row_to_hashmap_amount)
        .collect()
    }

    async fn get_proof_ys_by_operation_id(
        &self,
        operation_id: &uuid::Uuid,
    ) -> Result<Vec<ProofId>, Self::Err> {
        let conn = self.pool.acquire().await?;
        query(
            r#"
            SELECT
                y
            FROM
                proof
            WHERE
                operation_id = :operation_id
            "#,
        )?
        .bind("operation_id", operation_id.to_string())
        .fetch_all(&conn)
        .await?
        .into_iter()
        .map(sql_row_to_y)
        .collect::<Result<Vec<_>, _>>()
    }
}
