//! SQLite Wallet Database

use std::collections::{HashMap, HashSet};
use std::fmt::{Debug, Write as _};
use std::str::FromStr;

use async_trait::async_trait;
use bitcoin::bip32::DerivationPath;
use cdk_common::database::{BalanceKeysetFilter, ConversionError, Error, WalletDatabase};
use cdk_common::mint_url::MintUrl;
use cdk_common::nuts::{MeltQuoteState, MintQuoteState};
use cdk_common::secret::Secret;
use cdk_common::util::unix_time;
use cdk_common::wallet::{
    self, MintQuote, ProofInfo, Transaction, TransactionDirection, TransactionId, TransactionStatus,
};
use cdk_common::ProofsMethods;
use cdk_common::{
    database, Amount, BlindingFactor, CurrencyUnit, Id, KeySet, KeySetInfo, Keys, MintInfo,
    PaymentMethod, Proof, ProofDleq, ProofId, PublicKey, SecretKey, SpendingConditions, State,
    Witness,
};
use tracing::instrument;
use uuid::Uuid;

use crate::common::{column_as_point, migrate};
use crate::database::{DatabaseExecutor, SqlBackend, SqlTransaction};
use crate::stmt::{query, Column, Statement};
use crate::value::Value;
use crate::{
    column_as_binary, column_as_nullable_binary, column_as_nullable_number,
    column_as_nullable_string, column_as_number, column_as_string, unpack_into,
};

#[rustfmt::skip]
mod migrations {
    include!(concat!(env!("OUT_DIR"), "/migrations_wallet.rs"));
}

/// Wallet SQLite Database
#[derive(Debug, Clone)]
pub struct SQLWalletDatabase<RM>
where
    RM: SqlBackend + 'static,
{
    pool: RM,
}

impl<RM> SQLWalletDatabase<RM>
where
    RM: SqlBackend + 'static,
{
    /// Creates a new instance
    pub async fn new<X>(db: X) -> Result<Self, Error>
    where
        X: Into<RM::Config>,
    {
        let pool = RM::new(db.into())?;
        Self::migrate(pool.begin_migration().await?).await?;

        Ok(Self { pool })
    }

    /// Migrate [`WalletSqliteDatabase`]
    async fn migrate(tx: RM::Transaction) -> Result<(), Error> {
        migrate(&tx, RM::Connection::name(), migrations::MIGRATIONS).await?;
        // Update any existing keys with missing keyset_u32 values
        Self::add_keyset_u32(&tx).await?;
        tx.commit().await?;

        Ok(())
    }

    async fn insert_saga(
        conn: &impl DatabaseExecutor,
        saga: wallet::WalletSaga,
    ) -> Result<(), Error> {
        let state_json = serde_json::to_string(&saga.state).map_err(|e| {
            Error::Database(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Failed to serialize saga state: {}", e),
            )))
        })?;

        let data_json = serde_json::to_string(&saga.data).map_err(|e| {
            Error::Database(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Failed to serialize saga data: {}", e),
            )))
        })?;

        query(
            r#"
            INSERT INTO wallet_sagas
            (id, kind, state, amount, mint_url, unit, quote_id, created_at, updated_at, data, version)
            VALUES
            (:id, :kind, :state, :amount, :mint_url, :unit, :quote_id, :created_at, :updated_at, :data, :version)
            "#,
        )?
        .bind("id", saga.id.to_string())
        .bind("kind", saga.kind.to_string())
        .bind("state", state_json)
        .bind("amount", i64::try_from(u64::from(saga.amount))?)
        .bind("mint_url", saga.mint_url.to_string())
        .bind("unit", saga.unit.to_string())
        .bind("quote_id", saga.quote_id)
        .bind("created_at", i64::try_from(saga.created_at)?)
        .bind("updated_at", i64::try_from(saga.updated_at)?)
        .bind("data", data_json)
        .bind("version", i64::from(saga.version))
        .execute(conn)
        .await?;

        Ok(())
    }

    async fn write_proofs(
        tx: &impl DatabaseExecutor,
        added: Vec<ProofInfo>,
        preserve_existing: bool,
    ) -> Result<(), Error> {
        // 18 parameters per row keep each batch below SQLite's legacy
        // 999-parameter limit (55 * 18 = 990) while reducing round trips.
        const INSERT_BATCH_SIZE: usize = 55;

        // PostgreSQL rejects a multi-row upsert that hits the same `y` twice; keep
        // the last entry per `y` and preserve the latest non-`None` `derivation_index`
        // to match `COALESCE(excluded.derivation_index, proof.derivation_index)`.
        let deduped_added: Vec<ProofInfo> = if added.len() <= 1 {
            added
        } else {
            let mut last_idx_by_y: HashMap<ProofId, usize> = HashMap::with_capacity(added.len());
            for (idx, p) in added.iter().enumerate() {
                last_idx_by_y.insert(p.y, idx);
            }
            if last_idx_by_y.len() == added.len() {
                added
            } else {
                let mut latest_derivation_index: HashMap<ProofId, u32> = HashMap::new();
                let mut deduped = Vec::with_capacity(last_idx_by_y.len());
                for (idx, mut p) in added.into_iter().enumerate() {
                    if last_idx_by_y.get(&p.y) == Some(&idx) {
                        if p.derivation_index.is_none() {
                            p.derivation_index = latest_derivation_index.remove(&p.y);
                        }
                        deduped.push(p);
                    } else if let Some(derivation_index) = p.derivation_index {
                        latest_derivation_index.insert(p.y, derivation_index);
                    }
                }
                deduped
            }
        };

        for chunk in deduped_added.chunks(INSERT_BATCH_SIZE) {
            let mut sql = String::with_capacity(640 + chunk.len() * 72);
            sql.push_str(
                "INSERT INTO proof \
                 (y, mint_url, state, spending_condition, unit, amount, keyset_id, secret, c, witness, dleq_e, dleq_s, dleq_r, used_by_operation, created_by_operation, derivation_index, p2pk_e, spend_info) \
                 VALUES ",
            );
            let mut values: Vec<Value> = Vec::with_capacity(chunk.len() * 18);
            let mut p = 1usize;

            for (idx, proof) in chunk.iter().enumerate() {
                if idx > 0 {
                    sql.push_str(", ");
                }
                let _ = write!(
                    sql,
                    "(${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, ${})",
                    p,
                    p + 1,
                    p + 2,
                    p + 3,
                    p + 4,
                    p + 5,
                    p + 6,
                    p + 7,
                    p + 8,
                    p + 9,
                    p + 10,
                    p + 11,
                    p + 12,
                    p + 13,
                    p + 14,
                    p + 15,
                    p + 16,
                    p + 17
                );
                p += 18;

                values.push(Value::from(proof.y.to_bytes().to_vec()));
                values.push(Value::from(proof.mint_url.to_string()));
                values.push(Value::from(proof.state.to_string()));
                values.push(Value::from(
                    proof
                        .spending_condition
                        .as_ref()
                        .and_then(|s| serde_json::to_string(s).ok()),
                ));
                values.push(Value::from(proof.unit.to_string()));
                values.push(Value::from(i64::try_from(u64::from(proof.proof.amount))?));
                values.push(Value::from(proof.proof.keyset_id.to_string()));
                values.push(Value::from(proof.proof.secret.to_string()));
                values.push(Value::from(proof.proof.c.to_bytes().to_vec()));
                values.push(Value::from(
                    proof
                        .proof
                        .witness
                        .as_ref()
                        .and_then(|w| serde_json::to_string(w).ok()),
                ));
                values.push(Value::from(
                    proof
                        .proof
                        .dleq
                        .as_ref()
                        .map(|dleq| dleq.e.to_secret_bytes().to_vec()),
                ));
                values.push(Value::from(
                    proof
                        .proof
                        .dleq
                        .as_ref()
                        .map(|dleq| dleq.s.to_secret_bytes().to_vec()),
                ));
                values.push(Value::from(
                    proof
                        .proof
                        .dleq
                        .as_ref()
                        .map(|dleq| dleq.r.to_secret_bytes().to_vec()),
                ));
                values.push(Value::from(
                    proof.used_by_operation.map(|id| id.to_string()),
                ));
                values.push(Value::from(
                    proof.created_by_operation.map(|id| id.to_string()),
                ));
                values.push(Value::from(proof.derivation_index.map(i64::from)));
                values.push(Value::from(
                    proof.proof.p2pk_e.as_ref().map(|pk| pk.to_bytes().to_vec()),
                ));
                values.push(Value::from(
                    proof
                        .proof
                        .spend_info
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()?,
                ));
            }

            if preserve_existing {
                sql.push_str(" ON CONFLICT(y) DO NOTHING");
            } else {
                sql.push_str(
                    " ON CONFLICT(y) DO UPDATE SET \
                        mint_url = excluded.mint_url, \
                        state = excluded.state, \
                        spending_condition = excluded.spending_condition, \
                        unit = excluded.unit, \
                        amount = excluded.amount, \
                        keyset_id = excluded.keyset_id, \
                        secret = excluded.secret, \
                        c = excluded.c, \
                        witness = excluded.witness, \
                        dleq_e = excluded.dleq_e, \
                        dleq_s = excluded.dleq_s, \
                        dleq_r = excluded.dleq_r, \
                        used_by_operation = excluded.used_by_operation, \
                        created_by_operation = excluded.created_by_operation, \
                        derivation_index = COALESCE(excluded.derivation_index, proof.derivation_index), \
                        p2pk_e = excluded.p2pk_e, \
                        spend_info = excluded.spend_info",
                );
            }

            Statement::from_positional(sql, values).execute(tx).await?;
        }

        Ok(())
    }

    async fn add_keyset_u32<T>(conn: &T) -> Result<(), Error>
    where
        T: DatabaseExecutor,
    {
        // First get the keysets where keyset_u32 on key is null
        let keys_without_u32: Vec<Vec<Column>> = query(
            r#"
            SELECT
                id
            FROM key
            WHERE keyset_u32 IS NULL
            "#,
        )?
        .fetch_all(conn)
        .await?;

        for row in keys_without_u32 {
            unpack_into!(let (id) = row);
            let id = column_as_string!(id);

            if let Ok(id) = Id::from_str(&id) {
                query(
                    r#"
            UPDATE
                key
            SET keyset_u32 = :u32_keyset
            WHERE id = :keyset_id
            "#,
                )?
                .bind("u32_keyset", u32::from(id))
                .bind("keyset_id", id.to_string())
                .execute(conn)
                .await?;
            }
        }

        // Also update keysets where keyset_u32 is null
        let keysets_without_u32: Vec<Vec<Column>> = query(
            r#"
            SELECT
                id
            FROM keyset
            WHERE keyset_u32 IS NULL
            "#,
        )?
        .fetch_all(conn)
        .await?;

        for row in keysets_without_u32 {
            unpack_into!(let (id) = row);
            let id = column_as_string!(id);

            if let Ok(id) = Id::from_str(&id) {
                query(
                    r#"
            UPDATE
                keyset
            SET keyset_u32 = :u32_keyset
            WHERE id = :keyset_id
            "#,
                )?
                .bind("u32_keyset", u32::from(id))
                .bind("keyset_id", id.to_string())
                .execute(conn)
                .await?;
            }
        }

        Ok(())
    }

    fn balance_query(
        mint_url: Option<MintUrl>,
        unit: Option<CurrencyUnit>,
        states: Vec<String>,
        keyset_clause: Option<&str>,
    ) -> Result<Statement, database::Error> {
        let mut query_str =
            "SELECT CAST(COALESCE(SUM(amount), 0) AS BIGINT) as total FROM proof".to_string();
        let mut where_clauses = Vec::new();

        if mint_url.is_some() {
            where_clauses.push("mint_url = :mint_url");
        }
        if unit.is_some() {
            where_clauses.push("unit = :unit");
        }
        if !states.is_empty() {
            where_clauses.push("state IN (:states)");
        }
        if let Some(clause) = keyset_clause {
            where_clauses.push(clause);
        }

        if !where_clauses.is_empty() {
            query_str.push_str(" WHERE ");
            query_str.push_str(&where_clauses.join(" AND "));
        }

        let mut q = query(&query_str)?;
        if let Some(mint_url) = mint_url {
            q = q.bind("mint_url", mint_url.to_string());
        }
        if let Some(unit) = unit {
            q = q.bind("unit", unit.to_string());
        }
        if !states.is_empty() {
            q = q.bind_vec("states", states)?;
        }
        Ok(q)
    }
}

#[async_trait]
impl<RM> WalletDatabase<database::Error> for SQLWalletDatabase<RM>
where
    RM: SqlBackend + 'static,
{
    async fn close(&self) -> Result<(), Error> {
        self.pool.close().await
    }

    #[instrument(skip(self))]
    async fn get_melt_quotes(&self) -> Result<Vec<wallet::MeltQuote>, database::Error> {
        let conn = self.pool.acquire().await?;

        Ok(query(
            r#"
              SELECT
                  id,
                  unit,
                  amount,
                  request,
                  fee_reserve,
                  state,
                  expiry,
                  payment_proof,
                  payment_method,
                  estimated_blocks,
                  fee_index,
                  used_by_operation,
                  version,
                  mint_url
              FROM
                  melt_quote
              "#,
        )?
        .fetch_all(&conn)
        .await?
        .into_iter()
        .map(sql_row_to_melt_quote)
        .collect::<Result<_, _>>()?)
    }

    #[instrument(skip(self))]
    async fn get_mint(&self, mint_url: MintUrl) -> Result<Option<MintInfo>, database::Error> {
        let conn = self.pool.acquire().await?;
        Ok(query(
            r#"
            SELECT
                name,
                pubkey,
                version,
                description,
                description_long,
                contact,
                nuts,
                icon_url,
                motd,
                urls,
                mint_time,
                tos_url
            FROM
                mint
            WHERE mint_url = :mint_url
            "#,
        )?
        .bind("mint_url", mint_url.to_string())
        .fetch_one(&conn)
        .await?
        .map(sql_row_to_mint_info)
        .transpose()?)
    }

    #[instrument(skip(self))]
    async fn get_mints(&self) -> Result<HashMap<MintUrl, Option<MintInfo>>, database::Error> {
        let conn = self.pool.acquire().await?;
        Ok(query(
            r#"
                SELECT
                    name,
                    pubkey,
                    version,
                    description,
                    description_long,
                    contact,
                    nuts,
                    icon_url,
                    motd,
                    urls,
                    mint_time,
                    tos_url,
                    mint_url
                FROM
                    mint
                "#,
        )?
        .fetch_all(&conn)
        .await?
        .into_iter()
        .map(|mut row| {
            let url = column_as_string!(
                row.pop().ok_or(ConversionError::MissingColumn(0, 1))?,
                MintUrl::from_str
            );

            Ok((url, sql_row_to_mint_info(row).ok()))
        })
        .collect::<Result<HashMap<_, _>, Error>>()?)
    }

    #[instrument(skip(self))]
    async fn get_mint_keysets(
        &self,
        mint_url: MintUrl,
    ) -> Result<Option<Vec<KeySetInfo>>, database::Error> {
        let conn = self.pool.acquire().await?;

        let keysets = query(
            r#"
            SELECT
                id,
                unit,
                active,
                input_fee_ppk,
                final_expiry
            FROM
                keyset
            WHERE mint_url = :mint_url
            "#,
        )?
        .bind("mint_url", mint_url.to_string())
        .fetch_all(&conn)
        .await?
        .into_iter()
        .map(sql_row_to_keyset)
        .collect::<Result<Vec<_>, Error>>()?;

        match keysets.is_empty() {
            false => Ok(Some(keysets)),
            true => Ok(None),
        }
    }

    #[instrument(skip(self), fields(keyset_id = %keyset_id))]
    async fn get_keyset_by_id(
        &self,
        keyset_id: &Id,
    ) -> Result<Option<KeySetInfo>, database::Error> {
        let conn = self.pool.acquire().await?;
        query(
            r#"
            SELECT
                id,
                unit,
                active,
                input_fee_ppk,
                final_expiry
            FROM
                keyset
            WHERE id = :id
            "#,
        )?
        .bind("id", keyset_id.to_string())
        .fetch_one(&conn)
        .await?
        .map(sql_row_to_keyset)
        .transpose()
    }

    #[instrument(skip(self))]
    async fn get_mint_quote(&self, quote_id: &str) -> Result<Option<MintQuote>, database::Error> {
        let conn = self.pool.acquire().await?;
        query(
            r#"
            SELECT
                id,
                mint_url,
                amount,
                unit,
                request,
                state,
                expiry,
                secret_key,
                payment_method,
                amount_issued,
                amount_paid,
                updated_at,
                estimated_blocks,
                used_by_operation,
                version
            FROM
                mint_quote
            WHERE
                id = :id
            "#,
        )?
        .bind("id", quote_id.to_string())
        .fetch_one(&conn)
        .await?
        .map(sql_row_to_mint_quote)
        .transpose()
    }

    #[instrument(skip(self))]
    async fn get_mint_quotes(&self) -> Result<Vec<MintQuote>, database::Error> {
        let conn = self.pool.acquire().await?;
        Ok(query(
            r#"
            SELECT
                id,
                mint_url,
                amount,
                unit,
                request,
                state,
                expiry,
                secret_key,
                payment_method,
                amount_issued,
                amount_paid,
                updated_at,
                estimated_blocks,
                used_by_operation,
                version
            FROM
                mint_quote
            "#,
        )?
        .fetch_all(&conn)
        .await?
        .into_iter()
        .map(sql_row_to_mint_quote)
        .collect::<Result<_, _>>()?)
    }

    #[instrument(skip(self))]
    async fn get_unissued_mint_quotes(&self) -> Result<Vec<MintQuote>, database::Error> {
        let conn = self.pool.acquire().await?;
        Ok(query(
            r#"
            SELECT
                id,
                mint_url,
                amount,
                unit,
                request,
                state,
                expiry,
                secret_key,
                payment_method,
                amount_issued,
                amount_paid,
                updated_at,
                estimated_blocks,
                used_by_operation,
                version
            FROM
                mint_quote
            WHERE
                amount_issued = 0
                OR
                amount_paid > amount_issued
                OR
                payment_method <> 'bolt11'
            "#,
        )?
        .fetch_all(&conn)
        .await?
        .into_iter()
        .map(sql_row_to_mint_quote)
        .collect::<Result<_, _>>()?)
    }

    #[instrument(skip(self))]
    async fn get_melt_quote(
        &self,
        quote_id: &str,
    ) -> Result<Option<wallet::MeltQuote>, database::Error> {
        let conn = self.pool.acquire().await?;
        query(
            r#"
            SELECT
                id,
                unit,
                amount,
                request,
                fee_reserve,
                state,
                expiry,
                payment_proof,
                payment_method,
                estimated_blocks,
                fee_index,
                used_by_operation,
                version,
                mint_url
            FROM
                melt_quote
            WHERE
                id=:id
            "#,
        )?
        .bind("id", quote_id.to_owned())
        .fetch_one(&conn)
        .await?
        .map(sql_row_to_melt_quote)
        .transpose()
    }

    #[instrument(skip(self), fields(keyset_id = %keyset_id))]
    async fn get_keys(&self, keyset_id: &Id) -> Result<Option<Keys>, database::Error> {
        let conn = self.pool.acquire().await?;
        query(
            r#"
            SELECT
                keys
            FROM key
            WHERE id = :id
            "#,
        )?
        .bind("id", keyset_id.to_string())
        .pluck(&conn)
        .await?
        .map(|keys| {
            let keys = column_as_string!(keys);
            serde_json::from_str(&keys).map_err(Error::from)
        })
        .transpose()
    }

    #[instrument(skip(self, state, spending_conditions))]
    async fn get_proofs(
        &self,
        mint_url: Option<MintUrl>,
        unit: Option<CurrencyUnit>,
        state: Option<Vec<State>>,
        spending_conditions: Option<Vec<SpendingConditions>>,
    ) -> Result<Vec<ProofInfo>, database::Error> {
        // Empty `Some(vec![])` state filter matches no proof (see ProofInfo::matches_conditions).
        if state.as_ref().is_some_and(Vec::is_empty) {
            return Ok(Vec::new());
        }

        let conn = self.pool.acquire().await?;

        let mut query_str = "SELECT \
                amount, \
                unit, \
                keyset_id, \
                secret, \
                c, \
                witness, \
                dleq_e, \
                dleq_s, \
                dleq_r, \
                y, \
                mint_url, \
                state, \
                spending_condition, \
                used_by_operation, \
                created_by_operation, \
                derivation_index, \
                p2pk_e, \
                spend_info \
             FROM proof"
            .to_owned();

        let mut where_clauses: Vec<&'static str> = Vec::with_capacity(4);
        if mint_url.is_some() {
            where_clauses.push("mint_url = :mint_url");
        }
        if unit.is_some() {
            where_clauses.push("unit = :unit");
        }
        if state.is_some() {
            where_clauses.push("state IN (:states)");
        }
        // Only push down non-empty spending_conditions (`IS NOT NULL`).
        // Leave `Some(vec![])` to `matches_conditions` so rows whose stored
        // `spending_condition` fails to deserialize (decoding to `None`) still match.
        if spending_conditions
            .as_ref()
            .is_some_and(|sc| !sc.is_empty())
        {
            where_clauses.push("spending_condition IS NOT NULL");
        }

        if !where_clauses.is_empty() {
            query_str.push_str(" WHERE ");
            query_str.push_str(&where_clauses.join(" AND "));
        }

        let mut q = query(&query_str)?;
        if let Some(ref url) = mint_url {
            q = q.bind("mint_url", url.to_string());
        }
        if let Some(ref u) = unit {
            q = q.bind("unit", u.to_string());
        }
        if let Some(ref states) = state {
            q = q.bind_vec("states", states.iter().map(|s| s.to_string()).collect())?;
        }

        let rows = q.fetch_all(&conn).await?;
        let mut proofs = Vec::with_capacity(rows.len());
        for row in rows {
            let row = sql_row_to_proof_info(row)?;
            if row.matches_conditions(&mint_url, &unit, &state, &spending_conditions) {
                proofs.push(row);
            }
        }
        Ok(proofs)
    }

    #[instrument(skip(self, ys))]
    async fn get_proofs_by_ys(&self, ys: Vec<ProofId>) -> Result<Vec<ProofInfo>, database::Error> {
        let conn = self.pool.acquire().await?;
        query(
            r#"
            SELECT
                amount,
                unit,
                keyset_id,
                secret,
                c,
                witness,
                dleq_e,
                dleq_s,
                dleq_r,
                y,
                mint_url,
                state,
                spending_condition,
                used_by_operation,
                created_by_operation,
                derivation_index,
                p2pk_e,
                spend_info
            FROM proof
            WHERE y IN (:ys)
        "#,
        )?
        .bind_vec("ys", ys.iter().map(|y| y.to_bytes().to_vec()).collect())?
        .fetch_all(&conn)
        .await?
        .into_iter()
        .map(sql_row_to_proof_info)
        .collect()
    }

    async fn get_balance(
        &self,
        mint_url: Option<MintUrl>,
        unit: Option<CurrencyUnit>,
        states: Option<Vec<State>>,
        keyset_filter: Option<BalanceKeysetFilter>,
    ) -> Result<u64, database::Error> {
        // Stay comfortably below SQLite's legacy 999 bind-parameter limit.
        const MAX_KEYSET_BINDS: usize = 500;

        let states = states
            .unwrap_or_default()
            .into_iter()
            .map(|state| state.to_string())
            .collect();

        let q = match keyset_filter {
            Some(BalanceKeysetFilter::Include(ids)) if ids.is_empty() => return Ok(0),
            Some(BalanceKeysetFilter::Exclude(ids)) if ids.is_empty() => {
                Self::balance_query(mint_url, unit, states, None)?
            }
            Some(filter) => {
                let (include, ids) = match filter {
                    BalanceKeysetFilter::Include(ids) => (true, ids),
                    BalanceKeysetFilter::Exclude(ids) => (false, ids),
                };
                let keyset_ids: Vec<String> = ids
                    .into_iter()
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .map(|id| id.to_string())
                    .collect();

                if keyset_ids.len() <= MAX_KEYSET_BINDS {
                    let clause = if include {
                        "keyset_id IN (:keyset_ids)"
                    } else {
                        "keyset_id NOT IN (:keyset_ids)"
                    };
                    Self::balance_query(mint_url, unit, states, Some(clause))?
                        .bind_vec("keyset_ids", keyset_ids)?
                } else {
                    // Each backend can match a delimited list in one statement.
                    // Keyset IDs are hex strings, so commas delimit complete IDs.
                    let (clause, list) = match (RM::Connection::name(), include) {
                        ("postgres", true) => (
                            "keyset_id = ANY(string_to_array(:keyset_ids, ','))",
                            keyset_ids.join(","),
                        ),
                        ("postgres", false) => (
                            "keyset_id <> ALL(string_to_array(:keyset_ids, ','))",
                            keyset_ids.join(","),
                        ),
                        (_, true) => (
                            "instr(:keyset_ids, ',' || keyset_id || ',') > 0",
                            format!(",{},", keyset_ids.join(",")),
                        ),
                        (_, false) => (
                            "instr(:keyset_ids, ',' || keyset_id || ',') = 0",
                            format!(",{},", keyset_ids.join(",")),
                        ),
                    };
                    Self::balance_query(mint_url, unit, states, Some(clause))?
                        .bind("keyset_ids", list)
                }
            }
            None => Self::balance_query(mint_url, unit, states, None)?,
        };

        let conn = self.pool.acquire().await?;
        match q.pluck(&conn).await? {
            Some(total) => Ok(column_as_number!(total)),
            None => Ok(0),
        }
    }

    #[instrument(skip(self))]
    async fn get_transaction(
        &self,
        transaction_id: TransactionId,
    ) -> Result<Option<Transaction>, database::Error> {
        let conn = self.pool.acquire().await?;
        let rows = query(
            r#"
            SELECT
                mint_url,
                direction,
                unit,
                amount,
                fee,
                timestamp,
                memo,
                metadata,
                quote_id,
                payment_request,
                payment_proof,
                payment_method,
                saga_id,
                status,
                transactions.id,
                transaction_ys.y
            FROM
                transactions
            LEFT JOIN transaction_ys ON transaction_ys.transaction_id = transactions.id
            WHERE
                transactions.id = :id
            ORDER BY transaction_ys.position
            "#,
        )?
        .bind("id", transaction_id.as_slice().to_vec())
        .fetch_all(&conn)
        .await?;
        Ok(sql_rows_to_transactions(rows, false)?.into_iter().next())
    }

    #[instrument(skip(self))]
    async fn list_transactions(
        &self,
        mint_url: Option<MintUrl>,
        direction: Option<TransactionDirection>,
        unit: Option<CurrencyUnit>,
    ) -> Result<Vec<Transaction>, database::Error> {
        let conn = self.pool.acquire().await?;

        let mut query_str = "SELECT \
                mint_url, \
                direction, \
                unit, \
                amount, \
                fee, \
                timestamp, \
                memo, \
                metadata, \
                quote_id, \
                payment_request, \
                payment_proof, \
                payment_method, \
                saga_id, \
                status, \
                transactions.id, \
                transaction_ys.y \
             FROM transactions \
             LEFT JOIN transaction_ys ON transaction_ys.transaction_id = transactions.id"
            .to_owned();

        let mut where_clauses: Vec<&'static str> = Vec::with_capacity(3);
        if mint_url.is_some() {
            where_clauses.push("transactions.mint_url = :mint_url");
        }
        if direction.is_some() {
            where_clauses.push("transactions.direction = :direction");
        }
        if unit.is_some() {
            where_clauses.push("transactions.unit = :unit");
        }
        if !where_clauses.is_empty() {
            query_str.push_str(" WHERE ");
            query_str.push_str(&where_clauses.join(" AND "));
        }
        query_str.push_str(" ORDER BY transactions.id, transaction_ys.position");

        let mut q = query(&query_str)?;
        if let Some(ref url) = mint_url {
            q = q.bind("mint_url", url.to_string());
        }
        if let Some(ref dir) = direction {
            q = q.bind("direction", dir.to_string());
        }
        if let Some(ref u) = unit {
            q = q.bind("unit", u.to_string());
        }

        let rows = q.fetch_all(&conn).await?;
        Ok(sql_rows_to_transactions(rows, true)?
            .into_iter()
            .filter(|transaction| transaction.matches_conditions(&mint_url, &direction, &unit))
            .collect())
    }

    async fn update_proofs(
        &self,
        added: Vec<ProofInfo>,
        removed_ys: Vec<ProofId>,
    ) -> Result<(), database::Error> {
        let tx = self.pool.begin_transaction().await?;
        Self::write_proofs(&tx, added, false).await?;

        if !removed_ys.is_empty() {
            query(r#"DELETE FROM proof WHERE y IN (:ys)"#)?
                .bind_vec(
                    "ys",
                    removed_ys.iter().map(|y| y.to_bytes().to_vec()).collect(),
                )?
                .execute(&tx)
                .await?;
        }

        tx.commit().await?;

        Ok(())
    }

    #[instrument(skip(self))]
    async fn update_proofs_state(
        &self,
        ys: Vec<ProofId>,
        state: State,
    ) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;

        query("UPDATE proof SET state = :state WHERE y IN (:ys)")?
            .bind_vec("ys", ys.iter().map(|y| y.to_bytes().to_vec()).collect())?
            .bind("state", state.to_string())
            .execute(&conn)
            .await?;

        Ok(())
    }

    #[instrument(
        skip(self, transaction),
        fields(
            direction = %transaction.direction,
            amount = %transaction.amount,
            unit = %transaction.unit,
            quote_id = ?transaction.quote_id,
            saga_id = ?transaction.saga_id,
        )
    )]
    async fn add_transaction(&self, transaction: Transaction) -> Result<(), database::Error> {
        let mint_url = transaction.mint_url.to_string();
        let direction = transaction.direction.to_string();
        let unit = transaction.unit.to_string();
        let amount = i64::try_from(u64::from(transaction.amount))?;
        let fee = i64::try_from(u64::from(transaction.fee))?;
        let tx = self.pool.begin_transaction().await?;

        let id = transaction.id();

        query(
               r#"
   INSERT INTO transactions
   (id, mint_url, direction, unit, amount, fee, timestamp, memo, metadata, quote_id, payment_request, payment_proof, payment_method, saga_id, status)
   VALUES
   (:id, :mint_url, :direction, :unit, :amount, :fee, :timestamp, :memo, :metadata, :quote_id, :payment_request, :payment_proof, :payment_method, :saga_id, :status)
   ON CONFLICT(id) DO UPDATE SET
       mint_url = excluded.mint_url,
       direction = excluded.direction,
       unit = excluded.unit,
       amount = excluded.amount,
       fee = excluded.fee,
       timestamp = excluded.timestamp,
       memo = excluded.memo,
       metadata = excluded.metadata,
       quote_id = excluded.quote_id,
       payment_request = excluded.payment_request,
       payment_proof = excluded.payment_proof,
       payment_method = excluded.payment_method,
       saga_id = excluded.saga_id,
       status = excluded.status
   ;
           "#,
           )?
           .bind("id", id.as_slice().to_vec())
           .bind("mint_url", mint_url)
           .bind("direction", direction)
           .bind("unit", unit)
           .bind("amount", amount)
           .bind("fee", fee)
           .bind("timestamp", i64::try_from(transaction.timestamp)?)
           .bind("memo", transaction.memo)
           .bind(
               "metadata",
               serde_json::to_string(&transaction.metadata).map_err(Error::from)?,
           )
           .bind("quote_id", transaction.quote_id)
           .bind("payment_request", transaction.payment_request)
           .bind("payment_proof", transaction.payment_proof)
           .bind("payment_method", transaction.payment_method.map(|pm| pm.to_string()))
           .bind("saga_id", transaction.saga_id.map(|id| id.to_string()))
           .bind("status", transaction.status.to_string())
           .execute(&tx)
           .await?;

        query("DELETE FROM transaction_ys WHERE transaction_id = :id")?
            .bind("id", id.as_slice().to_vec())
            .execute(&tx)
            .await?;
        // Three parameters per row keep each batch below SQLite's legacy
        // 999-parameter limit while reducing PostgreSQL round trips.
        const BATCH_SIZE: usize = 300;
        for (batch_index, ys) in transaction.ys.chunks(BATCH_SIZE).enumerate() {
            let values = (0..ys.len())
                .map(|index| format!("(:id_{index}, :position_{index}, :y_{index})"))
                .collect::<Vec<_>>()
                .join(", ");
            let mut statement = query(&format!(
                "INSERT INTO transaction_ys (transaction_id, position, y) VALUES {values}"
            ))?;
            for (index, y) in ys.iter().enumerate() {
                let position = batch_index * BATCH_SIZE + index;
                statement = statement
                    .bind(format!("id_{index}"), id.as_slice().to_vec())
                    .bind(format!("position_{index}"), i64::try_from(position)?)
                    .bind(format!("y_{index}"), y.to_bytes().to_vec());
            }
            statement.execute(&tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    #[instrument(skip(self))]
    async fn update_mint_url(
        &self,
        old_mint_url: MintUrl,
        new_mint_url: MintUrl,
    ) -> Result<(), database::Error> {
        let tx = self.pool.begin_transaction().await?;
        let tables = ["mint_quote", "proof"];

        for table in &tables {
            query(&format!(
                r#"
                UPDATE {table}
                SET mint_url = :new_mint_url
                WHERE mint_url = :old_mint_url
            "#
            ))?
            .bind("new_mint_url", new_mint_url.to_string())
            .bind("old_mint_url", old_mint_url.to_string())
            .execute(&tx)
            .await?;
        }

        tx.commit().await?;

        Ok(())
    }

    #[instrument(skip(self), fields(keyset_id = %keyset_id))]
    async fn increment_keyset_counter(
        &self,
        keyset_id: &Id,
        count: u32,
    ) -> Result<u32, database::Error> {
        let conn = self.pool.acquire().await?;

        if count == 0 {
            let existing = query(
                r#"
                SELECT counter
                FROM keyset_counter
                WHERE keyset_id = :keyset_id
                "#,
            )?
            .bind("keyset_id", keyset_id.to_string())
            .pluck(&conn)
            .await?
            .map(|n| Ok::<_, Error>(column_as_number!(n)))
            .transpose()?;

            return Ok(existing.unwrap_or(0));
        }

        let new_counter = query(
            r#"
            INSERT INTO keyset_counter (keyset_id, counter)
            VALUES (:keyset_id, :count)
            ON CONFLICT(keyset_id) DO UPDATE SET
                counter = keyset_counter.counter + :count
            RETURNING counter
            "#,
        )?
        .bind("keyset_id", keyset_id.to_string())
        .bind("count", count)
        .pluck(&conn)
        .await?
        .map(|n| Ok::<_, Error>(column_as_number!(n)))
        .transpose()?
        .ok_or_else(|| Error::Internal("Counter update returned no value".to_owned()))?;

        Ok(new_counter)
    }

    #[instrument(skip(self))]
    async fn increment_derivation_counter(
        &self,
        namespace: &str,
        count: u32,
    ) -> Result<u32, database::Error> {
        let conn = self.pool.acquire().await?;

        let new_counter = query(
            r#"
            INSERT INTO derivation_counter (namespace, counter)
            VALUES (:namespace, :count)
            ON CONFLICT(namespace) DO UPDATE SET
                counter = derivation_counter.counter + :count
            RETURNING counter
            "#,
        )?
        .bind("namespace", namespace.to_owned())
        .bind("count", count)
        .pluck(&conn)
        .await?
        .map(|n| Ok::<_, Error>(column_as_number!(n)))
        .transpose()?
        .ok_or_else(|| Error::Internal("Derivation counter update returned no value".to_owned()))?;

        Ok(new_counter)
    }

    #[instrument(skip(self))]
    async fn reserve_derivation_index(
        &self,
        namespace: &str,
        minimum_index: u32,
    ) -> Result<u32, database::Error> {
        let next = minimum_index
            .checked_add(1)
            .ok_or(database::Error::AmountOverflow)?;
        let conn = self.pool.acquire().await?;
        let counter: u32 = query(
            r#"
            INSERT INTO derivation_counter (namespace, counter)
            VALUES (:namespace, :next)
            ON CONFLICT(namespace) DO UPDATE SET counter = CASE
                WHEN derivation_counter.counter < :next THEN :next
                ELSE derivation_counter.counter + 1 END
            WHERE derivation_counter.counter < :maximum
            RETURNING counter
            "#,
        )?
        .bind("namespace", namespace.to_owned())
        .bind("next", next)
        .bind("maximum", u32::MAX)
        .pluck(&conn)
        .await?
        .map(|n| Ok::<_, Error>(column_as_number!(n)))
        .transpose()?
        .ok_or(database::Error::AmountOverflow)?;
        counter
            .checked_sub(1)
            .ok_or(database::Error::AmountOverflow)
    }

    #[instrument(skip(self, mint_info))]
    async fn add_mint(
        &self,
        mint_url: MintUrl,
        mint_info: Option<MintInfo>,
    ) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;

        let (
            name,
            pubkey,
            version,
            description,
            description_long,
            contact,
            nuts,
            icon_url,
            urls,
            motd,
            time,
            tos_url,
        ) = match mint_info {
            Some(mint_info) => {
                let MintInfo {
                    name,
                    pubkey,
                    version,
                    description,
                    description_long,
                    contact,
                    nuts,
                    icon_url,
                    urls,
                    motd,
                    time,
                    tos_url,
                    // Not persisted: a runtime hint the mint recomputes, refreshed with /v1/info.
                    max_array_length: _,
                    // Not persisted: `None` until the next /v1/info fetch.
                    demo: _,
                } = mint_info;

                (
                    name,
                    pubkey.map(|p| p.to_bytes().to_vec()),
                    version.map(|v| serde_json::to_string(&v).ok()),
                    description,
                    description_long,
                    contact.map(|c| serde_json::to_string(&c).ok()),
                    serde_json::to_string(&nuts).ok(),
                    icon_url,
                    urls.map(|c| serde_json::to_string(&c).ok()),
                    motd,
                    time,
                    tos_url,
                )
            }
            None => (
                None, None, None, None, None, None, None, None, None, None, None, None,
            ),
        };

        query(
            r#"
   INSERT INTO mint
   (
       mint_url, name, pubkey, version, description, description_long,
       contact, nuts, icon_url, urls, motd, mint_time, tos_url
   )
   VALUES
   (
       :mint_url, :name, :pubkey, :version, :description, :description_long,
       :contact, :nuts, :icon_url, :urls, :motd, :mint_time, :tos_url
   )
   ON CONFLICT(mint_url) DO UPDATE SET
       name = excluded.name,
       pubkey = excluded.pubkey,
       version = excluded.version,
       description = excluded.description,
       description_long = excluded.description_long,
       contact = excluded.contact,
       nuts = excluded.nuts,
       icon_url = excluded.icon_url,
       urls = excluded.urls,
       motd = excluded.motd,
       mint_time = excluded.mint_time,
       tos_url = excluded.tos_url
   ;
           "#,
        )?
        .bind("mint_url", mint_url.to_string())
        .bind("name", name)
        .bind("pubkey", pubkey)
        .bind("version", version)
        .bind("description", description)
        .bind("description_long", description_long)
        .bind("contact", contact)
        .bind("nuts", nuts)
        .bind("icon_url", icon_url)
        .bind("urls", urls)
        .bind("motd", motd)
        .bind("mint_time", time.map(i64::try_from).transpose()?)
        .bind("tos_url", tos_url)
        .execute(&conn)
        .await?;

        Ok(())
    }

    #[instrument(skip(self))]
    async fn remove_mint(&self, mint_url: MintUrl) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;

        query(r#"DELETE FROM mint WHERE mint_url=:mint_url"#)?
            .bind("mint_url", mint_url.to_string())
            .execute(&conn)
            .await?;

        Ok(())
    }

    #[instrument(skip(self, keysets))]
    async fn add_mint_keysets(
        &self,
        mint_url: MintUrl,
        keysets: Vec<KeySetInfo>,
    ) -> Result<(), database::Error> {
        let tx = self.pool.begin_transaction().await?;

        for keyset in keysets {
            query(
                r#"
        INSERT INTO keyset
        (mint_url, id, unit, active, input_fee_ppk, final_expiry, keyset_u32)
        VALUES
        (:mint_url, :id, :unit, :active, :input_fee_ppk, :final_expiry, :keyset_u32)
        ON CONFLICT(id) DO UPDATE SET
            unit = excluded.unit,
            active = excluded.active,
            input_fee_ppk = excluded.input_fee_ppk,
            final_expiry = excluded.final_expiry
        "#,
            )?
            .bind("mint_url", mint_url.to_string())
            .bind("id", keyset.id.to_string())
            .bind("unit", keyset.unit.to_string())
            .bind("active", keyset.active)
            .bind("input_fee_ppk", i64::try_from(keyset.input_fee_ppk)?)
            .bind(
                "final_expiry",
                keyset.final_expiry.map(i64::try_from).transpose()?,
            )
            .bind("keyset_u32", u32::from(keyset.id))
            .execute(&tx)
            .await?;
        }

        tx.commit().await?;

        Ok(())
    }

    #[instrument(skip_all)]
    async fn add_mint_quote(&self, quote: MintQuote) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;

        let expected_version = quote.version;
        let new_version = expected_version.wrapping_add(1);

        let rows_affected = query(
                r#"
    INSERT INTO mint_quote
    (id, mint_url, amount, unit, request, state, expiry, secret_key, payment_method, amount_issued, amount_paid, updated_at, estimated_blocks, version, used_by_operation)
    VALUES
    (:id, :mint_url, :amount, :unit, :request, :state, :expiry, :secret_key, :payment_method, :amount_issued, :amount_paid, :updated_at, :estimated_blocks, :version, :used_by_operation)
    ON CONFLICT(id) DO UPDATE SET
        mint_url = excluded.mint_url,
        amount = excluded.amount,
        unit = excluded.unit,
        request = excluded.request,
        state = excluded.state,
        expiry = excluded.expiry,
        secret_key = excluded.secret_key,
        payment_method = excluded.payment_method,
        amount_issued = excluded.amount_issued,
        amount_paid = excluded.amount_paid,
        updated_at = excluded.updated_at,
        estimated_blocks = excluded.estimated_blocks,
        version = :new_version,
        used_by_operation = excluded.used_by_operation
    WHERE mint_quote.version = :expected_version
    ;
            "#,
            )?
            .bind("id", quote.id.to_string())
            .bind("mint_url", quote.mint_url.to_string())
            .bind("amount", quote.amount.map(|a| i64::try_from(a.to_u64())).transpose()?)
            .bind("unit", quote.unit.to_string())
            .bind("request", quote.request)
            .bind("state", quote.state.to_string())
            .bind("expiry", i64::try_from(quote.expiry)?)
            .bind(
                "secret_key",
                quote.secret_key.map(|key| key.to_secret_hex()),
            )
            .bind("payment_method", quote.payment_method.to_string())
            .bind("amount_issued", i64::try_from(quote.amount_issued.to_u64())?)
            .bind("amount_paid", i64::try_from(quote.amount_paid.to_u64())?)
            .bind("updated_at", i64::try_from(quote.updated_at)?)
            .bind("estimated_blocks", quote.estimated_blocks.map(i64::from))
            .bind("version", i64::from(quote.version))
            .bind("new_version", i64::from(new_version))
            .bind("expected_version", i64::from(expected_version))
            .bind("used_by_operation", quote.used_by_operation)
            .execute(&conn).await?;

        if rows_affected == 0 {
            return Err(database::Error::ConcurrentUpdate);
        }

        Ok(())
    }

    #[instrument(skip(self))]
    async fn remove_mint_quote(&self, quote_id: &str) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;

        query(r#"DELETE FROM mint_quote WHERE id=:id"#)?
            .bind("id", quote_id.to_string())
            .execute(&conn)
            .await?;

        Ok(())
    }

    #[instrument(skip_all)]
    async fn add_melt_quote(&self, quote: wallet::MeltQuote) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;

        let expected_version = quote.version;
        let new_version = expected_version.wrapping_add(1);

        let rows_affected = query(
            r#"
 INSERT INTO melt_quote
 (id, unit, amount, request, fee_reserve, state, expiry, payment_proof, payment_method, estimated_blocks, fee_index, version, mint_url, used_by_operation)
 VALUES
 (:id, :unit, :amount, :request, :fee_reserve, :state, :expiry, :payment_proof, :payment_method, :estimated_blocks, :fee_index, :version, :mint_url, :used_by_operation)
 ON CONFLICT(id) DO UPDATE SET
     unit = excluded.unit,
     amount = excluded.amount,
     request = excluded.request,
     fee_reserve = excluded.fee_reserve,
     state = excluded.state,
     expiry = excluded.expiry,
     payment_proof = COALESCE(excluded.payment_proof, melt_quote.payment_proof),
     payment_method = excluded.payment_method,
     estimated_blocks = excluded.estimated_blocks,
     fee_index = excluded.fee_index,
     version = :new_version,
     mint_url = excluded.mint_url,
     used_by_operation = excluded.used_by_operation
 WHERE melt_quote.version = :expected_version
 ;
         "#,
        )?
        .bind("id", quote.id.to_string())
        .bind("unit", quote.unit.to_string())
        .bind("amount", i64::try_from(u64::from(quote.amount))?)
        .bind("request", quote.request)
        .bind("fee_reserve", i64::try_from(u64::from(quote.fee_reserve))?)
        .bind("state", quote.state.to_string())
        .bind("expiry", i64::try_from(quote.expiry)?)
        .bind("payment_proof", quote.payment_proof)
        .bind("payment_method", quote.payment_method.to_string())
        .bind("estimated_blocks", quote.estimated_blocks.map(i64::from))
        .bind("fee_index", quote.fee_index.map(i64::from))
        .bind("version", i64::from(quote.version))
        .bind("new_version", i64::from(new_version))
        .bind("expected_version", i64::from(expected_version))
        .bind("mint_url", quote.mint_url.map(|m| m.to_string()))
        .bind("used_by_operation", quote.used_by_operation)
        .execute(&conn)
        .await?;

        if rows_affected == 0 {
            return Err(database::Error::ConcurrentUpdate);
        }

        Ok(())
    }

    #[instrument(skip(self))]
    async fn remove_melt_quote(&self, quote_id: &str) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;

        query(r#"DELETE FROM melt_quote WHERE id=:id"#)?
            .bind("id", quote_id.to_owned())
            .execute(&conn)
            .await?;

        Ok(())
    }

    #[instrument(skip_all)]
    async fn add_keys(&self, keyset: KeySet) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;

        keyset.verify_id()?;

        query(
            r#"
                INSERT INTO key
                (id, keys, keyset_u32)
                VALUES
                (:id, :keys, :keyset_u32)
            "#,
        )?
        .bind("id", keyset.id.to_string())
        .bind(
            "keys",
            serde_json::to_string(&keyset.keys).map_err(Error::from)?,
        )
        .bind("keyset_u32", u32::from(keyset.id))
        .execute(&conn)
        .await?;

        Ok(())
    }

    #[instrument(skip(self))]
    async fn remove_keys(&self, id: &Id) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;

        query(r#"DELETE FROM key WHERE id = :id"#)?
            .bind("id", id.to_string())
            .execute(&conn)
            .await?;

        Ok(())
    }

    #[instrument(skip(self))]
    async fn remove_transaction(
        &self,
        transaction_id: TransactionId,
    ) -> Result<(), database::Error> {
        let tx = self.pool.begin_transaction().await?;
        // Lock the parent row before its points, matching `add_transaction`'s
        // lock order so concurrent updates and deletions cannot deadlock.
        query(r#"DELETE FROM transactions WHERE id=:id"#)?
            .bind("id", transaction_id.as_slice().to_vec())
            .execute(&tx)
            .await?;
        // Cascading deletes are not guaranteed when SQLite foreign keys are disabled.
        query("DELETE FROM transaction_ys WHERE transaction_id = :id")?
            .bind("id", transaction_id.as_slice().to_vec())
            .execute(&tx)
            .await?;

        tx.commit().await?;
        Ok(())
    }

    #[instrument(skip(self))]
    async fn add_saga(&self, saga: wallet::WalletSaga) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;

        Self::insert_saga(&conn, saga).await
    }

    async fn add_delegated_saga(&self, saga: wallet::WalletSaga) -> Result<(), Error> {
        let wallet::OperationData::Delegated(data) = &saga.data else {
            return Err(Error::InvalidDbResponse);
        };
        let ys = data.inputs.ys()?;
        let issuer = data.issuer.to_string();
        let tx = self.pool.begin_transaction().await?;
        // All attempts for one issuer use this row, even for a received token
        // with no entry in the local proofs table.
        let found = query("UPDATE mint SET mint_url = mint_url WHERE mint_url = :issuer")?
            .bind("issuer", issuer.as_str())
            .execute(&tx)
            .await?;
        if found == 0 {
            tx.rollback().await?;
            return Err(Error::InvalidDbResponse);
        }
        let row_query = query("SELECT data FROM wallet_sagas WHERE unit = :unit")?
            .bind("unit", saga.unit.to_string());
        for row in row_query.fetch_all(&tx).await? {
            unpack_into!(let (stored) = row);
            let existing: wallet::OperationData = serde_json::from_str(&column_as_string!(stored))?;
            if let wallet::OperationData::Delegated(existing) = existing {
                if existing.issuer == data.issuer
                    && existing.inputs.ys()?.iter().any(|y| ys.contains(y))
                {
                    tx.rollback().await?;
                    return Err(Error::ProofNotUnspent);
                }
            }
        }
        for chunk in ys.chunks(500) {
            let params: Vec<_> = chunk.iter().map(|y| y.to_bytes().to_vec()).collect();
            let count =
                query("SELECT y FROM proof WHERE mint_url = :issuer AND y IN (:ys) FOR UPDATE")?
                    .bind("issuer", issuer.as_str())
                    .bind_vec("ys", params.clone())?
                    .fetch_all(&tx)
                    .await?
                    .len();
            let reserved = query(
                "UPDATE proof SET state = 'RESERVED', used_by_operation = :op
                                  WHERE mint_url = :issuer AND state = 'UNSPENT' AND y IN (:ys)",
            )?
            .bind("issuer", issuer.as_str())
            .bind("op", saga.id.to_string())
            .bind_vec("ys", params)?
            .execute(&tx)
            .await?;
            if reserved != count {
                tx.rollback().await?;
                return Err(Error::ProofNotUnspent);
            }
        }
        Self::insert_saga(&tx, saga).await?;
        tx.commit().await?;
        Ok(())
    }

    #[instrument(skip(self))]
    async fn get_saga(
        &self,
        id: &uuid::Uuid,
    ) -> Result<Option<wallet::WalletSaga>, database::Error> {
        let conn = self.pool.acquire().await?;

        let rows = query(
            r#"
            SELECT id, kind, state, amount, mint_url, unit, quote_id, created_at, updated_at, data, version
            FROM wallet_sagas
            WHERE id = :id
            "#,
        )?
        .bind("id", id.to_string())
        .fetch_all(&conn)
        .await?;

        match rows.into_iter().next() {
            Some(row) => Ok(Some(sql_row_to_wallet_saga(row)?)),
            None => Ok(None),
        }
    }

    #[instrument(skip(self))]
    async fn update_saga(&self, saga: wallet::WalletSaga) -> Result<bool, database::Error> {
        let conn = self.pool.acquire().await?;

        let state_json = serde_json::to_string(&saga.state).map_err(|e| {
            Error::Database(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Failed to serialize saga state: {}", e),
            )))
        })?;

        let data_json = serde_json::to_string(&saga.data).map_err(|e| {
            Error::Database(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Failed to serialize saga data: {}", e),
            )))
        })?;

        // Optimistic locking: only update if the version matches the expected value.
        // The saga.version has already been incremented by the caller, so we check
        // for (saga.version - 1) in the WHERE clause.
        let expected_version = saga.version.saturating_sub(1);

        let rows_affected = query(
            r#"
            UPDATE wallet_sagas
            SET kind = :kind, state = :state, amount = :amount, mint_url = :mint_url,
                unit = :unit, quote_id = :quote_id, updated_at = :updated_at, data = :data,
                version = :new_version
            WHERE id = :id AND version = :expected_version
            "#,
        )?
        .bind("id", saga.id.to_string())
        .bind("kind", saga.kind.to_string())
        .bind("state", state_json)
        .bind("amount", i64::try_from(u64::from(saga.amount))?)
        .bind("mint_url", saga.mint_url.to_string())
        .bind("unit", saga.unit.to_string())
        .bind("quote_id", saga.quote_id)
        .bind("updated_at", i64::try_from(saga.updated_at)?)
        .bind("data", data_json)
        .bind("new_version", i64::from(saga.version))
        .bind("expected_version", i64::from(expected_version))
        .execute(&conn)
        .await?;

        // Return true if the update succeeded (version matched), false if version mismatch
        Ok(rows_affected > 0)
    }

    #[instrument(skip(self))]
    async fn delete_saga(&self, id: &uuid::Uuid) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;

        query(r#"DELETE FROM wallet_sagas WHERE id = :id"#)?
            .bind("id", id.to_string())
            .execute(&conn)
            .await?;

        Ok(())
    }

    async fn complete_delegated_saga(
        &self,
        id: &Uuid,
        issuer: &MintUrl,
        inputs: &[ProofId],
        outputs: Vec<ProofInfo>,
    ) -> Result<bool, Error> {
        let tx = self.pool.begin_transaction().await?;
        let removed = query("DELETE FROM wallet_sagas WHERE id = :id")?
            .bind("id", id.to_string())
            .execute(&tx)
            .await?;
        if removed == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        for chunk in inputs.chunks(500) {
            query(
                "UPDATE proof SET state = 'SPENT'
                   WHERE mint_url = :issuer AND y IN (:ys)",
            )?
            .bind("issuer", issuer.to_string())
            .bind_vec("ys", chunk.iter().map(|y| y.to_bytes().to_vec()).collect())?
            .execute(&tx)
            .await?;
        }
        Self::write_proofs(&tx, outputs, true).await?;
        tx.commit().await?;
        Ok(true)
    }

    #[instrument(skip(self))]
    async fn get_incomplete_sagas(&self) -> Result<Vec<wallet::WalletSaga>, database::Error> {
        let conn = self.pool.acquire().await?;

        let rows = query(
            r#"
            SELECT id, kind, state, amount, mint_url, unit, quote_id, created_at, updated_at, data, version
            FROM wallet_sagas
            ORDER BY created_at ASC
            "#,
        )?
        .fetch_all(&conn)
        .await?;

        rows.into_iter().map(sql_row_to_wallet_saga).collect()
    }

    #[instrument(skip(self))]
    async fn reserve_proofs(
        &self,
        ys: Vec<ProofId>,
        operation_id: &uuid::Uuid,
    ) -> Result<(), database::Error> {
        if ys.is_empty() {
            return Ok(());
        }

        let expected = ys.len();
        let tx = self.pool.begin_transaction().await?;

        let rows_affected = query(
            r#"
            UPDATE proof
            SET state = 'RESERVED', used_by_operation = :operation_id
            WHERE y IN (:ys) AND state = 'UNSPENT'
            "#,
        )?
        .bind_vec("ys", ys.iter().map(|y| y.to_bytes().to_vec()).collect())?
        .bind("operation_id", operation_id.to_string())
        .execute(&tx)
        .await?;

        // Reserving is all-or-nothing: a partial match must not leave some of
        // the proofs reserved.
        if rows_affected != expected {
            tx.rollback().await?;
            return Err(database::Error::ProofNotUnspent);
        }

        tx.commit().await?;

        Ok(())
    }

    #[instrument(skip(self))]
    async fn release_proofs(&self, operation_id: &uuid::Uuid) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;

        query(
            r#"
            UPDATE proof
            SET state = 'UNSPENT', used_by_operation = NULL
            WHERE used_by_operation = :operation_id
              AND state IN ('RESERVED', 'PENDING')
            "#,
        )?
        .bind("operation_id", operation_id.to_string())
        .execute(&conn)
        .await?;

        Ok(())
    }

    #[instrument(skip(self))]
    async fn get_reserved_proofs(
        &self,
        operation_id: &uuid::Uuid,
    ) -> Result<Vec<ProofInfo>, database::Error> {
        let conn = self.pool.acquire().await?;

        let rows = query(
            r#"
            SELECT
                amount,
                unit,
                keyset_id,
                secret,
                c,
                witness,
                dleq_e,
                dleq_s,
                dleq_r,
                y,
                mint_url,
                state,
                spending_condition,
                used_by_operation,
                created_by_operation,
                derivation_index,
                p2pk_e,
                spend_info
            FROM proof
            WHERE used_by_operation = :operation_id
            "#,
        )?
        .bind("operation_id", operation_id.to_string())
        .fetch_all(&conn)
        .await?;

        rows.into_iter().map(sql_row_to_proof_info).collect()
    }

    #[instrument(skip(self))]
    async fn reserve_melt_quote(
        &self,
        quote_id: &str,
        operation_id: &uuid::Uuid,
    ) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;

        let rows_affected = query(
            r#"
            UPDATE melt_quote
            SET used_by_operation = :operation_id
            WHERE id = :quote_id AND used_by_operation IS NULL
            "#,
        )?
        .bind("operation_id", operation_id.to_string())
        .bind("quote_id", quote_id)
        .execute(&conn)
        .await?;

        if rows_affected == 0 {
            // Check if the quote exists
            let exists = query(
                r#"
                SELECT 1 FROM melt_quote WHERE id = :quote_id
                "#,
            )?
            .bind("quote_id", quote_id)
            .fetch_one(&conn)
            .await?;

            if exists.is_none() {
                return Err(database::Error::UnknownQuote);
            }
            return Err(database::Error::QuoteAlreadyInUse);
        }

        Ok(())
    }

    #[instrument(skip(self))]
    async fn release_melt_quote(&self, operation_id: &uuid::Uuid) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;

        query(
            r#"
            UPDATE melt_quote
            SET used_by_operation = NULL
            WHERE used_by_operation = :operation_id
            "#,
        )?
        .bind("operation_id", operation_id.to_string())
        .execute(&conn)
        .await?;

        Ok(())
    }

    #[instrument(skip(self))]
    async fn reserve_mint_quote(
        &self,
        quote_id: &str,
        operation_id: &uuid::Uuid,
    ) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;

        let rows_affected = query(
            r#"
            UPDATE mint_quote
            SET used_by_operation = :operation_id
            WHERE id = :quote_id AND used_by_operation IS NULL
            "#,
        )?
        .bind("operation_id", operation_id.to_string())
        .bind("quote_id", quote_id)
        .execute(&conn)
        .await?;

        if rows_affected == 0 {
            // Check if the quote exists
            let exists = query(
                r#"
                SELECT 1 FROM mint_quote WHERE id = :quote_id
                "#,
            )?
            .bind("quote_id", quote_id)
            .fetch_one(&conn)
            .await?;

            if exists.is_none() {
                return Err(database::Error::UnknownQuote);
            }
            return Err(database::Error::QuoteAlreadyInUse);
        }

        Ok(())
    }

    #[instrument(skip(self))]
    async fn release_mint_quote(&self, operation_id: &uuid::Uuid) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;

        query(
            r#"
            UPDATE mint_quote
            SET used_by_operation = NULL
            WHERE used_by_operation = :operation_id
            "#,
        )?
        .bind("operation_id", operation_id.to_string())
        .execute(&conn)
        .await?;

        Ok(())
    }

    async fn kv_read(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
    ) -> Result<Option<Vec<u8>>, database::Error> {
        crate::keyvalue::kv_read(&self.pool, primary_namespace, secondary_namespace, key).await
    }

    async fn kv_list(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
    ) -> Result<Vec<String>, database::Error> {
        crate::keyvalue::kv_list(&self.pool, primary_namespace, secondary_namespace).await
    }

    async fn kv_write(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
        value: &[u8],
    ) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;
        crate::keyvalue::kv_write_standalone(
            &conn,
            primary_namespace,
            secondary_namespace,
            key,
            value,
        )
        .await?;
        Ok(())
    }

    async fn kv_remove(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
    ) -> Result<(), database::Error> {
        let conn = self.pool.acquire().await?;
        crate::keyvalue::kv_remove_standalone(&conn, primary_namespace, secondary_namespace, key)
            .await?;
        Ok(())
    }

    // P2PK methods

    #[instrument(skip(self))]
    async fn add_p2pk_key(
        &self,
        pubkey: &PublicKey,
        derivation_path: DerivationPath,
        derivation_index: u32,
    ) -> Result<(), Error> {
        let conn = self.pool.acquire().await?;
        let query_str = r#"
        INSERT INTO p2pk_signing_key (pubkey, derivation_index, derivation_path, created_time)
        VALUES (:pubkey, :derivation_index, :derivation_path, :created_time)
        "#
        .to_string();

        query(&query_str)?
            .bind("pubkey", pubkey.to_bytes().to_vec())
            .bind("derivation_index", derivation_index)
            .bind("derivation_path", derivation_path.to_string())
            .bind("created_time", i64::try_from(unix_time())?)
            .execute(&conn)
            .await?;

        Ok(())
    }

    #[instrument(skip(self))]
    async fn get_p2pk_key(
        &self,
        pubkey: &PublicKey,
    ) -> Result<Option<wallet::P2PKSigningKey>, Error> {
        let conn = self.pool.acquire().await?;
        let query_str = r#"SELECT pubkey, derivation_index, derivation_path, created_time FROM p2pk_signing_key WHERE pubkey = :pubkey"#.to_string();

        query(&query_str)?
            .bind("pubkey", pubkey.to_bytes().to_vec())
            .fetch_one(&conn)
            .await?
            .map(sql_row_to_p2pk_signing_key)
            .transpose()
    }

    #[instrument(skip(self))]
    async fn list_p2pk_keys(&self) -> Result<Vec<wallet::P2PKSigningKey>, Error> {
        let conn = self.pool.acquire().await?;
        let query_str = r#"
        SELECT pubkey, derivation_index, derivation_path, created_time FROM p2pk_signing_key ORDER BY derivation_index DESC
        "#.to_string();

        Ok(query(&query_str)?
            .fetch_all(&conn)
            .await?
            .into_iter()
            .filter_map(|row| {
                let row = sql_row_to_p2pk_signing_key(row).ok()?;

                Some(row)
            })
            .collect::<Vec<wallet::P2PKSigningKey>>())
    }

    #[instrument(skip(self))]
    async fn latest_p2pk(&self) -> Result<Option<wallet::P2PKSigningKey>, Error> {
        let conn = self.pool.acquire().await?;
        let query_str = r#"
        SELECT pubkey, derivation_index, derivation_path, created_time FROM p2pk_signing_key ORDER BY derivation_index DESC LIMIT 1
        "#.to_string();

        query(&query_str)?
            .fetch_one(&conn)
            .await?
            .map(sql_row_to_p2pk_signing_key)
            .transpose()
    }
}

fn sql_row_to_mint_info(row: Vec<Column>) -> Result<MintInfo, Error> {
    unpack_into!(
        let (
            name,
            pubkey,
            version,
            description,
            description_long,
            contact,
            nuts,
            icon_url,
            motd,
            urls,
            mint_time,
            tos_url
        ) = row
    );

    Ok(MintInfo {
        name: column_as_nullable_string!(&name),
        pubkey: column_as_nullable_binary!(&pubkey)
            .map(|bytes| cdk_common::nuts::PublicKey::from_slice(&bytes))
            .transpose()?,
        version: column_as_nullable_string!(&version).and_then(|v| serde_json::from_str(&v).ok()),
        description: column_as_nullable_string!(description),
        description_long: column_as_nullable_string!(description_long),
        contact: column_as_nullable_string!(contact, |v| serde_json::from_str(&v).ok()),
        nuts: column_as_nullable_string!(nuts, |v| serde_json::from_str(&v).ok())
            .unwrap_or_default(),
        urls: column_as_nullable_string!(urls, |v| serde_json::from_str(&v).ok()),
        icon_url: column_as_nullable_string!(icon_url),
        motd: column_as_nullable_string!(motd),
        time: column_as_nullable_number!(mint_time).map(|t| t),
        tos_url: column_as_nullable_string!(tos_url),
        max_array_length: None,
        // Not persisted: `None` until the next /v1/info fetch.
        demo: None,
    })
}

#[instrument(skip_all)]
fn sql_row_to_keyset(row: Vec<Column>) -> Result<KeySetInfo, Error> {
    unpack_into!(
        let (
            id,
            unit,
            active,
            input_fee_ppk,
            final_expiry
        ) = row
    );

    Ok(KeySetInfo {
        id: column_as_string!(id, Id::from_str, Id::from_bytes),
        unit: column_as_string!(unit, CurrencyUnit::from_str),
        active: matches!(active, Column::Integer(1)),
        input_fee_ppk: column_as_nullable_number!(input_fee_ppk).unwrap_or(0),
        final_expiry: column_as_nullable_number!(final_expiry),
    })
}

fn sql_row_to_mint_quote(row: Vec<Column>) -> Result<MintQuote, Error> {
    unpack_into!(
        let (
            id,
            mint_url,
            amount,
            unit,
            request,
            state,
            expiry,
            secret_key,
            row_method,
            row_amount_minted,
            row_amount_paid,
            updated_at,
            estimated_blocks,
            used_by_operation,
            version
        ) = row
    );

    let amount: Option<u64> = column_as_nullable_number!(amount);

    let amount_paid: u64 = column_as_number!(row_amount_paid);
    let amount_minted: u64 = column_as_number!(row_amount_minted);
    let expiry_val: u64 = column_as_number!(expiry);
    let updated_at: u64 = column_as_number!(updated_at);
    let version_val: u32 = column_as_number!(version);
    let payment_method =
        PaymentMethod::from_str(&column_as_string!(row_method)).map_err(Error::from)?;

    Ok(MintQuote {
        id: column_as_string!(id),
        mint_url: column_as_string!(mint_url, MintUrl::from_str),
        amount: amount.map(Amount::from),
        unit: column_as_string!(unit, CurrencyUnit::from_str),
        request: column_as_string!(request),
        state: column_as_string!(state, MintQuoteState::from_str),
        expiry: expiry_val,
        secret_key: column_as_nullable_string!(secret_key, |s| SecretKey::from_str(&s).ok()),
        payment_method,
        amount_issued: Amount::from(amount_minted),
        amount_paid: Amount::from(amount_paid),
        updated_at,
        estimated_blocks: column_as_nullable_number!(estimated_blocks),
        used_by_operation: column_as_nullable_string!(used_by_operation),
        version: version_val,
    })
}

fn sql_row_to_melt_quote(row: Vec<Column>) -> Result<wallet::MeltQuote, Error> {
    unpack_into!(
        let (
            id,
            unit,
            amount,
            request,
            fee_reserve,
            state,
            expiry,
            payment_proof,
            row_method,
            estimated_blocks,
            fee_index,
            used_by_operation,
            version,
            mint_url
        ) = row
    );

    let payment_method =
        PaymentMethod::from_str(&column_as_string!(row_method)).map_err(Error::from)?;

    let amount_val: u64 = column_as_number!(amount);
    let fee_reserve_val: u64 = column_as_number!(fee_reserve);
    let expiry_val: u64 = column_as_number!(expiry);
    let version_val: u32 = column_as_number!(version);

    Ok(wallet::MeltQuote {
        id: column_as_string!(id),
        mint_url: column_as_nullable_string!(mint_url, |s| MintUrl::from_str(&s).ok()),
        unit: column_as_string!(unit, CurrencyUnit::from_str),
        amount: Amount::from(amount_val),
        request: column_as_string!(request),
        fee_reserve: Amount::from(fee_reserve_val),
        state: column_as_string!(state, MeltQuoteState::from_str),
        expiry: expiry_val,
        payment_proof: column_as_nullable_string!(payment_proof),
        estimated_blocks: column_as_nullable_number!(estimated_blocks),
        fee_index: column_as_nullable_number!(fee_index),
        payment_method,
        used_by_operation: column_as_nullable_string!(used_by_operation),
        version: version_val,
    })
}

fn sql_row_to_proof_info(row: Vec<Column>) -> Result<ProofInfo, Error> {
    unpack_into!(
        let (
            amount,
            unit,
            keyset_id,
            secret,
            c,
            witness,
            dleq_e,
            dleq_s,
            dleq_r,
            y,
            mint_url,
            state,
            spending_condition,
            used_by_operation,
            created_by_operation,
            derivation_index,
            p2pk_e,
            spend_info
        ) = row
    );

    let dleq = match (
        column_as_nullable_binary!(dleq_e),
        column_as_nullable_binary!(dleq_s),
        column_as_nullable_binary!(dleq_r),
    ) {
        (Some(e), Some(s), Some(r)) => {
            let e_key = SecretKey::from_slice(&e)?;
            let s_key = SecretKey::from_slice(&s)?;
            let r_key = BlindingFactor::from_slice(&r)?;

            Some(ProofDleq::new(e_key, s_key, r_key))
        }
        _ => None,
    };

    let amount: u64 = column_as_number!(amount);
    let keyset_id = column_as_string!(keyset_id, Id::from_str);
    let proof = Proof {
        amount: Amount::from(amount),
        keyset_id,
        secret: column_as_string!(secret, Secret::from_str),
        witness: column_as_nullable_string!(witness)
            .and_then(|w| Witness::from_stored_json(&w, &keyset_id).ok()),
        c: column_as_point(&c, &keyset_id)?,
        dleq,
        p2pk_e: column_as_nullable_binary!(p2pk_e)
            .map(|bytes| PublicKey::from_slice(&bytes))
            .transpose()?,
        spend_info: column_as_nullable_string!(spend_info)
            .map(|info| serde_json::from_str(&info))
            .transpose()?,
    };

    let used_by_operation =
        column_as_nullable_string!(used_by_operation).and_then(|id| Uuid::from_str(&id).ok());
    let created_by_operation =
        column_as_nullable_string!(created_by_operation).and_then(|id| Uuid::from_str(&id).ok());
    let derivation_index = column_as_nullable_number!(derivation_index);

    Ok(ProofInfo {
        proof,
        y: column_as_string!(y, ProofId::from_str, ProofId::from_slice),
        mint_url: column_as_string!(mint_url, MintUrl::from_str),
        state: column_as_string!(state, State::from_str),
        spending_condition: column_as_nullable_string!(
            spending_condition,
            |r| { serde_json::from_str(&r).ok() },
            |r| { serde_json::from_slice(&r).ok() }
        ),
        unit: column_as_string!(unit, CurrencyUnit::from_str),
        used_by_operation,
        created_by_operation,
        derivation_index,
    })
}

fn sql_row_to_wallet_saga(row: Vec<Column>) -> Result<wallet::WalletSaga, Error> {
    unpack_into!(
        let (
            id,
            kind,
            state,
            amount,
            mint_url,
            unit,
            quote_id,
            created_at,
            updated_at,
            data,
            version
        ) = row
    );

    let id_str: String = column_as_string!(id);
    let id = uuid::Uuid::parse_str(&id_str).map_err(|e| {
        Error::Database(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Invalid UUID: {}", e),
        )))
    })?;
    let kind_str: String = column_as_string!(kind);
    let state_json: String = column_as_string!(state);
    let amount: u64 = column_as_number!(amount);
    let mint_url: MintUrl = column_as_string!(mint_url, MintUrl::from_str);
    let unit: CurrencyUnit = column_as_string!(unit, CurrencyUnit::from_str);
    let quote_id: Option<String> = column_as_nullable_string!(quote_id);
    let created_at: u64 = column_as_number!(created_at);
    let updated_at: u64 = column_as_number!(updated_at);
    let data_json: String = column_as_string!(data);
    let version: u32 = column_as_number!(version);

    let kind = wallet::OperationKind::from_str(&kind_str).map_err(|_| {
        Error::Database(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Invalid operation kind: {}", kind_str),
        )))
    })?;
    let state: wallet::WalletSagaState = serde_json::from_str(&state_json).map_err(|e| {
        Error::Database(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Failed to deserialize saga state: {}", e),
        )))
    })?;
    let data: wallet::OperationData = serde_json::from_str(&data_json).map_err(|e| {
        Error::Database(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Failed to deserialize saga data: {}", e),
        )))
    })?;

    Ok(wallet::WalletSaga {
        id,
        kind,
        state,
        amount: Amount::from(amount),
        mint_url,
        unit,
        quote_id,
        created_at,
        updated_at,
        data,
        version,
    })
}

// Both transaction queries use one join, avoiding a separate query per transaction.
fn sql_rows_to_transactions(
    rows: Vec<Vec<Column>>,
    skip_invalid: bool,
) -> Result<Vec<Transaction>, Error> {
    let mut transactions: Vec<Result<Transaction, Error>> = Vec::new();
    let mut indices = HashMap::new();
    for mut row in rows {
        let y = row
            .pop()
            .ok_or_else(|| Error::Internal("Missing transaction point column".to_owned()))?;
        let id = row
            .pop()
            .ok_or_else(|| Error::Internal("Missing transaction ID column".to_owned()))?;
        let id = column_as_binary!(id);
        let index = match indices.get(&id) {
            Some(index) => *index,
            None => {
                let index = transactions.len();
                transactions.push(sql_row_to_transaction(row, Vec::new()));
                indices.insert(id, index);
                index
            }
        };
        if let Ok(transaction) = &mut transactions[index] {
            let point = (|| -> Result<Option<ProofId>, Error> {
                Ok(column_as_nullable_binary!(y)
                    .map(|bytes| ProofId::from_slice(&bytes))
                    .transpose()?)
            })();
            match point {
                Ok(Some(y)) => transaction.ys.push(y),
                Ok(None) => {}
                // Discard the whole transaction, including previously decoded points.
                Err(error) => transactions[index] = Err(error),
            }
        }
    }
    transactions
        .into_iter()
        .filter_map(|transaction| match transaction {
            Err(error) if skip_invalid => {
                tracing::warn!(%error, "Skipping malformed wallet transaction");
                None
            }
            result => Some(result),
        })
        .collect()
}

fn sql_row_to_transaction(row: Vec<Column>, ys: Vec<ProofId>) -> Result<Transaction, Error> {
    unpack_into!(
        let (
            mint_url,
            direction,
            unit,
            amount,
            fee,
            timestamp,
            memo,
            metadata,
            quote_id,
            payment_request,
            payment_proof,
            payment_method,
            saga_id,
            status
        ) = row
    );

    let amount: u64 = column_as_number!(amount);
    let fee: u64 = column_as_number!(fee);

    let saga_id: Option<Uuid> = column_as_nullable_string!(saga_id)
        .map(|id| Uuid::from_str(&id).ok())
        .flatten();

    Ok(Transaction {
        mint_url: column_as_string!(mint_url, MintUrl::from_str),
        direction: column_as_string!(direction, TransactionDirection::from_str),
        unit: column_as_string!(unit, CurrencyUnit::from_str),
        amount: Amount::from(amount),
        fee: Amount::from(fee),
        ys,
        timestamp: column_as_number!(timestamp),
        memo: column_as_nullable_string!(memo),
        metadata: column_as_nullable_string!(metadata, |v| serde_json::from_str(&v).ok(), |v| {
            serde_json::from_slice(&v).ok()
        })
        .unwrap_or_default(),
        quote_id: column_as_nullable_string!(quote_id),
        payment_request: column_as_nullable_string!(payment_request),
        payment_proof: column_as_nullable_string!(payment_proof),
        payment_method: column_as_nullable_string!(payment_method)
            .map(|v| PaymentMethod::from_str(&v))
            .transpose()
            .map_err(Error::from)?,
        saga_id,
        status: column_as_string!(status, TransactionStatus::from_str),
    })
}

fn sql_row_to_p2pk_signing_key(row: Vec<Column>) -> Result<wallet::P2PKSigningKey, Error> {
    unpack_into!(
        let (
            pubkey,
            derivation_index,
            derivation_path,
            created_time
        ) = row
    );

    Ok(wallet::P2PKSigningKey {
        pubkey: column_as_string!(pubkey, PublicKey::from_str, PublicKey::from_slice),
        derivation_index: column_as_number!(derivation_index),
        derivation_path: column_as_string!(derivation_path, DerivationPath::from_str),
        created_time: column_as_number!(created_time),
    })
}
