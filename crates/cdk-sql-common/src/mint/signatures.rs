//! Signatures database implementation

use std::collections::HashMap;
use std::str::FromStr;

use async_trait::async_trait;
use cdk_common::database::{self, Error, MintSignatureTransaction, MintSignaturesDatabase};
use cdk_common::quote_id::QuoteId;
use cdk_common::util::unix_time;
use cdk_common::{Amount, BlindSignature, DhkePoint, Id};

use super::proofs::sql_row_to_hashmap_amount;
use super::{SQLMintDatabase, SQLTransaction};
use crate::common::column_as_point;
use crate::database::SqlBackend;
use crate::stmt::{query, Column};
use crate::{column_as_number, column_as_string, unpack_into};

fn parse_pq_column<const N: usize>(
    column: Column,
) -> Result<Option<cdk_common::nut00::pq::Bytes<N>>, Error> {
    crate::column_as_nullable_binary!(column)
        .map(|b| {
            b.try_into()
                .map(cdk_common::nut00::pq::Bytes)
                .map_err(|_| Error::InvalidDbResponse)
        })
        .transpose()
}

pub(crate) fn sql_row_to_blind_signature(row: Vec<Column>) -> Result<BlindSignature, Error> {
    unpack_into!(
        let (
            keyset_id, amount, c, b_pq, c_pq
        ) = row
    );

    let amount: u64 = column_as_number!(amount);
    let keyset_id = column_as_string!(keyset_id, Id::from_str, Id::from_bytes);

    Ok(BlindSignature {
        c_pq: parse_pq_column(c_pq)?,
        issued_commitment: parse_pq_column(b_pq)?,
        amount: Amount::from(amount),
        c: column_as_point(&c, &keyset_id)?,
        keyset_id,
        dleq: None,
    })
}

pub(crate) fn sql_row_to_blind_signature_and_secret(
    row: Vec<Column>,
) -> Result<(BlindSignature, DhkePoint), Error> {
    unpack_into!(
        let (
            blinded_message, keyset_id, amount, c, b_pq, c_pq
        ) = row
    );

    let amount: u64 = column_as_number!(amount);
    let keyset_id = column_as_string!(keyset_id, Id::from_str, Id::from_bytes);
    let blinded_message = column_as_point(&blinded_message, &keyset_id)?;

    Ok((
        BlindSignature {
            c_pq: parse_pq_column(c_pq)?,
            issued_commitment: parse_pq_column(b_pq)?,
            amount: Amount::from(amount),
            c: column_as_point(&c, &keyset_id)?,
            keyset_id,
            dleq: None,
        },
        blinded_message,
    ))
}

#[async_trait]
impl<RM> MintSignatureTransaction for SQLTransaction<RM>
where
    RM: SqlBackend + 'static,
{
    type Err = Error;

    async fn add_blind_signatures(
        &mut self,
        blinded_messages: &[DhkePoint],
        blind_signatures: &[BlindSignature],
        quote_id: Option<QuoteId>,
    ) -> Result<(), Self::Err> {
        let current_time = unix_time();

        if blinded_messages.len() != blind_signatures.len() {
            return Err(database::Error::Internal(
                "Mismatched array lengths for blinded messages and blind signatures".to_string(),
            ));
        }

        // Select all existing rows for the given blinded messages at once
        let mut existing_rows = query(
            r#"
            SELECT blinded_message, keyset_id, c
            FROM blind_signature
            WHERE blinded_message IN (:blinded_messages)
            ORDER BY blinded_message
            FOR UPDATE
            "#,
        )?
        .bind_vec(
            "blinded_messages",
            blinded_messages
                .iter()
                .map(|message| message.to_bytes().to_vec())
                .collect(),
        )?
        .fetch_all(&self.inner)
        .await?
        .into_iter()
        .map(|row| {
            unpack_into!(
                let (blinded_message, keyset_id, c) = row
            );
            let keyset_id = column_as_string!(keyset_id, Id::from_str, Id::from_bytes);
            Ok((column_as_point(&blinded_message, &keyset_id)?, c))
        })
        .collect::<Result<HashMap<_, _>, Error>>()?;

        let mut ordered_signatures = blinded_messages
            .iter()
            .zip(blind_signatures)
            .enumerate()
            .collect::<Vec<_>>();
        ordered_signatures.sort_unstable_by_key(|(_, (left, _))| *left);

        // Mutate rows in blinded-message order while retaining the request order index.
        for (i, (message, signature)) in ordered_signatures {
            match existing_rows.remove(message) {
                None => {
                    // Unknown blind message: Insert new row with all columns
                    query(
                        r#"
                        INSERT INTO blind_signature
                        (blinded_message, amount, keyset_id, c, b_pq, c_pq, quote_id, created_time, signed_time, order_index)
                        VALUES
                        (:blinded_message, :amount, :keyset_id, :c, :b_pq, :c_pq, :quote_id, :created_time, :signed_time, :order_index)
                        "#,
                    )?
                    .bind("blinded_message", message.to_bytes().to_vec())
                    .bind("amount", i64::try_from(u64::from(signature.amount))?)
                    .bind("keyset_id", signature.keyset_id.to_string())
                    .bind("c", signature.c.to_bytes().to_vec())
                    .bind("b_pq",signature.issued_commitment.as_ref().map(|x|x.0.to_vec()))
                    .bind("c_pq",signature.c_pq.as_ref().map(|x|x.0.to_vec()))
                    .bind("quote_id", quote_id.as_ref().map(|q| q.to_string()))
                    .bind("created_time", i64::try_from(current_time)?)
                    .bind("signed_time", i64::try_from(current_time)?)
                    .bind("order_index", i64::try_from(i)?)
                    .execute(&self.inner)
                    .await?;

                    query(
                        r#"
                        INSERT INTO keyset_amounts (keyset_id, total_issued, total_redeemed)
                        VALUES (:keyset_id, :amount, 0)
                        ON CONFLICT (keyset_id)
                        DO UPDATE SET total_issued = keyset_amounts.total_issued + EXCLUDED.total_issued
                        "#,
                    )?
                    .bind("amount", i64::try_from(u64::from(signature.amount))?)
                    .bind("keyset_id", signature.keyset_id.to_string())
                    .execute(&self.inner)
                    .await?;
                }
                Some(c) => {
                    // Blind message exists: check if c is NULL
                    match c {
                        Column::Null => {
                            // Blind message with no c: Update with missing columns c
                            let affected = query(
                                r#"
                                UPDATE blind_signature
                                SET c = :c, b_pq = :b_pq, c_pq = :c_pq, signed_time = :signed_time, amount = :amount
                                WHERE blinded_message = :blinded_message AND c IS NULL
                                "#,
                            )?
                            .bind("c", signature.c.to_bytes().to_vec())
                    .bind("b_pq",signature.issued_commitment.as_ref().map(|x|x.0.to_vec()))
                    .bind("c_pq",signature.c_pq.as_ref().map(|x|x.0.to_vec()))
                            .bind("blinded_message", message.to_bytes().to_vec())
                            .bind("signed_time", i64::try_from(current_time)?)
                            .bind("amount", i64::try_from(u64::from(signature.amount))?)
                            .execute(&self.inner)
                            .await?;

                            if affected != 1 {
                                return Err(Error::ConcurrentUpdate);
                            }

                            query(
                                r#"
                                INSERT INTO keyset_amounts (keyset_id, total_issued, total_redeemed)
                                VALUES (:keyset_id, :amount, 0)
                                ON CONFLICT (keyset_id)
                                DO UPDATE SET total_issued = keyset_amounts.total_issued + EXCLUDED.total_issued
                                "#,
                            )?
                            .bind("amount", i64::try_from(u64::from(signature.amount))?)
                            .bind("keyset_id", signature.keyset_id.to_string())
                            .execute(&self.inner)
                            .await?;
                        }
                        _ => {
                            // Blind message already has c: Error
                            tracing::error!(
                                "Attempting to add signature to message already signed {}",
                                message
                            );

                            return Err(database::Error::Duplicate);
                        }
                    }
                }
            }
        }

        debug_assert!(
            existing_rows.is_empty(),
            "Unexpected existing rows remain: {:?}",
            existing_rows.keys().collect::<Vec<_>>()
        );

        if !existing_rows.is_empty() {
            tracing::error!("Did not check all existing rows");
            return Err(Error::Internal(
                "Did not check all existing rows".to_string(),
            ));
        }

        Ok(())
    }

    async fn get_blind_signatures(
        &mut self,
        blinded_messages: &[DhkePoint],
    ) -> Result<Vec<Option<BlindSignature>>, Self::Err> {
        if blinded_messages.is_empty() {
            return Ok(Vec::new());
        }

        let mut blinded_signatures = query(
            r#"SELECT
                keyset_id,
                amount,
                c, b_pq, c_pq,
                blinded_message
            FROM
                blind_signature
            WHERE blinded_message IN (:b) AND c IS NOT NULL
            "#,
        )?
        .bind_vec(
            "b",
            blinded_messages
                .iter()
                .map(|b| b.to_bytes().to_vec())
                .collect(),
        )?
        .fetch_all(&self.inner)
        .await?
        .into_iter()
        .map(|mut row| {
            let blinded_message = row.pop().ok_or(Error::InvalidDbResponse)?;
            let signature = sql_row_to_blind_signature(row)?;
            Ok((
                column_as_point(&blinded_message, &signature.keyset_id)?,
                signature,
            ))
        })
        .collect::<Result<HashMap<_, _>, Error>>()?;
        Ok(blinded_messages
            .iter()
            .map(|y| blinded_signatures.remove(y))
            .collect())
    }
}

#[async_trait]
impl<RM> MintSignaturesDatabase for SQLMintDatabase<RM>
where
    RM: SqlBackend + 'static,
{
    type Err = Error;

    async fn get_blind_signatures(
        &self,
        blinded_messages: &[DhkePoint],
    ) -> Result<Vec<Option<BlindSignature>>, Self::Err> {
        if blinded_messages.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.pool.acquire().await?;
        let mut blinded_signatures = query(
            r#"SELECT
                keyset_id,
                amount,
                c, b_pq, c_pq,
                blinded_message
            FROM
                blind_signature
            WHERE blinded_message IN (:b) AND c IS NOT NULL
            "#,
        )?
        .bind_vec(
            "b",
            blinded_messages
                .iter()
                .map(|b_| b_.to_bytes().to_vec())
                .collect(),
        )?
        .fetch_all(&conn)
        .await?
        .into_iter()
        .map(|mut row| {
            let blinded_message = row.pop().ok_or(Error::InvalidDbResponse)?;
            let signature = sql_row_to_blind_signature(row)?;
            Ok((
                column_as_point(&blinded_message, &signature.keyset_id)?,
                signature,
            ))
        })
        .collect::<Result<HashMap<_, _>, Error>>()?;
        Ok(blinded_messages
            .iter()
            .map(|y| blinded_signatures.remove(y))
            .collect())
    }

    async fn get_blind_signatures_for_keyset(
        &self,
        keyset_id: &Id,
    ) -> Result<Vec<BlindSignature>, Self::Err> {
        let conn = self.pool.acquire().await?;
        Ok(query(
            r#"
            SELECT
                keyset_id,
                amount,
                c, b_pq, c_pq
            FROM
                blind_signature
            WHERE
                keyset_id=:keyset_id AND c IS NOT NULL
            "#,
        )?
        .bind("keyset_id", keyset_id.to_string())
        .fetch_all(&conn)
        .await?
        .into_iter()
        .map(sql_row_to_blind_signature)
        .collect::<Result<Vec<BlindSignature>, _>>()?)
    }

    /// Get [`BlindSignature`]s for quote
    async fn get_blind_signatures_for_quote(
        &self,
        quote_id: &QuoteId,
    ) -> Result<Vec<BlindSignature>, Self::Err> {
        let conn = self.pool.acquire().await?;
        Ok(query(
            r#"
            SELECT
                keyset_id,
                amount,
                c, b_pq, c_pq
            FROM
                blind_signature
            WHERE
                quote_id=:quote_id AND c IS NOT NULL
            ORDER BY order_index ASC
            "#,
        )?
        .bind("quote_id", quote_id.to_string())
        .fetch_all(&conn)
        .await?
        .into_iter()
        .map(sql_row_to_blind_signature)
        .collect::<Result<Vec<BlindSignature>, _>>()?)
    }

    /// Get stored [`BlindSignature`]s and their corresponding blinded secrets (B′)
    /// for a quote, ordered by output index.
    async fn get_blind_signatures_and_secret_for_quote(
        &self,
        quote_id: &QuoteId,
    ) -> Result<Vec<(BlindSignature, DhkePoint)>, Self::Err> {
        let conn = self.pool.acquire().await?;
        Ok(query(
            r#"
            SELECT
                blinded_message,
                keyset_id,
                amount,
                c, b_pq, c_pq
            FROM
                blind_signature
            WHERE
                quote_id=:quote_id AND c IS NOT NULL
            ORDER BY order_index ASC
            "#,
        )?
        .bind("quote_id", quote_id.to_string())
        .fetch_all(&conn)
        .await?
        .into_iter()
        .map(sql_row_to_blind_signature_and_secret)
        .collect::<Result<Vec<(BlindSignature, DhkePoint)>, _>>()?)
    }

    /// Get total proofs redeemed by keyset id
    async fn get_total_issued(&self) -> Result<HashMap<Id, Amount>, Self::Err> {
        let conn = self.pool.acquire().await?;
        query(
            r#"
            SELECT
                keyset_id,
                total_issued as amount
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

    async fn get_blinded_secrets_by_operation_id(
        &self,
        operation_id: &uuid::Uuid,
    ) -> Result<Vec<DhkePoint>, Self::Err> {
        let conn = self.pool.acquire().await?;
        query(
            r#"
            SELECT
                blinded_message,
                keyset_id
            FROM
                blind_signature
            WHERE
                operation_id = :operation_id
            "#,
        )?
        .bind("operation_id", operation_id.to_string())
        .fetch_all(&conn)
        .await?
        .into_iter()
        .map(|row| -> Result<DhkePoint, Error> {
            unpack_into!(
                let (blinded_message, keyset_id) = row
            );
            let keyset_id = column_as_string!(keyset_id, Id::from_str, Id::from_bytes);
            Ok(column_as_point(&blinded_message, &keyset_id)?)
        })
        .collect::<Result<Vec<_>, _>>()
    }
}
