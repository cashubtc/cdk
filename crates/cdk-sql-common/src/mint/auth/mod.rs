//! SQL Mint Auth

use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::str::FromStr;

use async_trait::async_trait;
use cdk_common::database::{self, MintAuthDatabase, MintAuthTransaction};
use cdk_common::mint::MintKeySetInfo;
use cdk_common::nuts::{AuthProof, BlindSignature, Id, PublicKey, State};
use cdk_common::{AuthRequired, ProtectedEndpoint};
use migrations::MIGRATIONS;
use tracing::instrument;

use super::SQLTransaction;
use crate::column_as_string;
use crate::common::migrate;
use crate::database::{DatabaseExecutor, SqlBackend, SqlTransaction};
use crate::mint::Error;
use crate::stmt::query;

/// Mint SQL Database
#[derive(Debug, Clone)]
pub struct SQLMintAuthDatabase<RM>
where
    RM: SqlBackend + 'static,
{
    pool: RM,
}

impl<RM> SQLMintAuthDatabase<RM>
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

    /// Migrate
    async fn migrate(tx: RM::Transaction) -> Result<(), Error> {
        migrate(&tx, RM::Connection::name(), MIGRATIONS).await?;
        tx.commit().await?;
        Ok(())
    }
}

#[rustfmt::skip]
mod migrations {
    include!(concat!(env!("OUT_DIR"), "/migrations_mint_auth.rs"));
}

/// Returns the raw `endpoint` keys stored in `protected_endpoints` whose
/// deserialized and normalized [`ProtectedEndpoint`] matches any target.
async fn matching_stored_endpoints<E>(
    executor: &E,
    targets: &HashSet<ProtectedEndpoint>,
) -> Result<Vec<String>, database::Error>
where
    E: DatabaseExecutor,
{
    if targets.is_empty() {
        return Ok(Vec::new());
    }

    let rows = query(r#"SELECT endpoint FROM protected_endpoints"#)?
        .fetch_all(executor)
        .await?;

    let mut matched = Vec::new();
    for row in rows {
        let raw: String = column_as_string!(row.first().ok_or(Error::InvalidDbResponse)?);
        if let Ok(parsed) = serde_json::from_str::<ProtectedEndpoint>(&raw) {
            if targets.contains(&parsed.normalized()) {
                matched.push(raw);
            }
        }
    }

    Ok(matched)
}

#[async_trait]
impl<RM> MintAuthTransaction<database::Error> for SQLTransaction<RM>
where
    RM: SqlBackend + 'static,
{
    #[instrument(skip(self))]
    async fn set_active_keyset(&mut self, id: Id) -> Result<(), database::Error> {
        tracing::info!("Setting auth keyset {id} active");
        query(
            r#"
            UPDATE keyset
            SET active = CASE
                WHEN id = :id THEN TRUE
                ELSE FALSE
            END;
            "#,
        )?
        .bind("id", id.to_string())
        .execute(&self.inner)
        .await?;

        Ok(())
    }

    async fn add_keyset_info(&mut self, keyset: MintKeySetInfo) -> Result<(), database::Error> {
        query(
            r#"
        INSERT INTO
            keyset (
                id, unit, active, valid_from, valid_to, derivation_path,
                amounts, input_fee_ppk, derivation_path_index
            )
        VALUES (
            :id, :unit, :active, :valid_from, :valid_to, :derivation_path,
            :amounts, :input_fee_ppk, :derivation_path_index
        )
        ON CONFLICT(id) DO UPDATE SET
            unit = excluded.unit,
            active = excluded.active,
            valid_from = excluded.valid_from,
            valid_to = excluded.valid_to,
            derivation_path = excluded.derivation_path,
            amounts = excluded.amounts,
            input_fee_ppk = excluded.input_fee_ppk,
            derivation_path_index = excluded.derivation_path_index
        "#,
        )?
        .bind("id", keyset.id.to_string())
        .bind("unit", keyset.unit.to_string())
        .bind("active", keyset.active)
        .bind("valid_from", i64::try_from(keyset.valid_from)?)
        .bind(
            "valid_to",
            keyset.final_expiry.map(i64::try_from).transpose()?,
        )
        .bind("derivation_path", keyset.derivation_path.to_string())
        .bind("amounts", serde_json::to_string(&keyset.amounts).ok())
        .bind("input_fee_ppk", i64::try_from(keyset.input_fee_ppk)?)
        .bind("derivation_path_index", keyset.derivation_path_index)
        .execute(&self.inner)
        .await?;

        Ok(())
    }

    async fn add_proof(&mut self, proof: AuthProof) -> Result<(), database::Error> {
        let y = proof.y()?;
        let rows_affected = query(
            r#"
                INSERT INTO proof
                (y, keyset_id, secret, c, state)
                VALUES
                (:y, :keyset_id, :secret, :c, :state)
                ON CONFLICT(y) DO NOTHING
                "#,
        )?
        .bind("y", y.to_bytes().to_vec())
        .bind("keyset_id", proof.keyset_id.to_string())
        .bind("secret", proof.secret.to_string())
        .bind("c", proof.c.to_bytes().to_vec())
        .bind("state", State::Spent.to_string())
        .execute(&self.inner)
        .await?;

        if rows_affected != 1 {
            return Err(database::Error::Duplicate);
        }

        Ok(())
    }

    async fn update_proof_state(
        &mut self,
        y: &PublicKey,
        proofs_state: State,
    ) -> Result<Option<State>, Self::Err> {
        let current_state = query(r#"SELECT state FROM proof WHERE y = :y FOR UPDATE"#)?
            .bind("y", y.to_bytes().to_vec())
            .pluck(&self.inner)
            .await?
            .map(|state| Ok::<_, Error>(column_as_string!(state, State::from_str)))
            .transpose()?;

        query(r#"UPDATE proof SET state = :new_state WHERE  y = :y"#)?
            .bind("y", y.to_bytes().to_vec())
            .bind("new_state", proofs_state.to_string())
            .execute(&self.inner)
            .await?;

        Ok(current_state)
    }

    async fn add_blind_signatures(
        &mut self,
        blinded_messages: &[PublicKey],
        blind_signatures: &[BlindSignature],
    ) -> Result<(), database::Error> {
        for (message, signature) in blinded_messages.iter().zip(blind_signatures) {
            query(
                r#"
                       INSERT
                       INTO blind_signature
                       (blinded_message, amount, keyset_id, c)
                       VALUES
                       (:blinded_message, :amount, :keyset_id, :c)
                   "#,
            )?
            .bind("blinded_message", message.to_bytes().to_vec())
            .bind("amount", i64::try_from(u64::from(signature.amount))?)
            .bind("keyset_id", signature.keyset_id.to_string())
            .bind("c", signature.c.to_bytes().to_vec())
            .execute(&self.inner)
            .await?;
        }

        Ok(())
    }

    async fn add_protected_endpoints(
        &mut self,
        protected_endpoints: HashMap<ProtectedEndpoint, AuthRequired>,
    ) -> Result<(), database::Error> {
        if protected_endpoints.is_empty() {
            return Ok(());
        }

        let normalized_endpoints: HashMap<ProtectedEndpoint, AuthRequired> = protected_endpoints
            .into_iter()
            .map(|(endpoint, auth)| (endpoint.normalized(), auth))
            .collect();
        let targets: HashSet<ProtectedEndpoint> = normalized_endpoints.keys().cloned().collect();
        let canonical_keys: HashSet<String> = targets
            .iter()
            .map(serde_json::to_string)
            .collect::<Result<_, _>>()?;

        // Delete any pre-existing legacy mixed-case rows that normalize to an
        // endpoint being updated so ON CONFLICT updates a single canonical row.
        let legacy_rows: Vec<String> = matching_stored_endpoints(&self.inner, &targets)
            .await?
            .into_iter()
            .filter(|raw| !canonical_keys.contains(raw))
            .collect();

        if !legacy_rows.is_empty() {
            query(r#"DELETE FROM protected_endpoints WHERE endpoint IN (:endpoints)"#)?
                .bind_vec("endpoints", legacy_rows)?
                .execute(&self.inner)
                .await?;
        }

        for (endpoint, auth) in normalized_endpoints.iter() {
            if let Err(err) = query(
                r#"
                 INSERT INTO protected_endpoints
                 (endpoint, auth)
                 VALUES (:endpoint, :auth)
                 ON CONFLICT (endpoint) DO UPDATE SET
                 auth = EXCLUDED.auth;
                 "#,
            )?
            .bind("endpoint", serde_json::to_string(endpoint)?)
            .bind("auth", serde_json::to_string(auth)?)
            .execute(&self.inner)
            .await
            {
                tracing::debug!(
                    "Attempting to add protected endpoint. Skipping.... {:?}",
                    err
                );
            }
        }

        Ok(())
    }
    async fn remove_protected_endpoints(
        &mut self,
        protected_endpoints: Vec<ProtectedEndpoint>,
    ) -> Result<(), database::Error> {
        if protected_endpoints.is_empty() {
            return Ok(());
        }

        let targets: HashSet<ProtectedEndpoint> = protected_endpoints
            .into_iter()
            .map(|endpoint| endpoint.normalized())
            .collect();

        let matched_rows = matching_stored_endpoints(&self.inner, &targets).await?;
        if matched_rows.is_empty() {
            return Ok(());
        }

        query(r#"DELETE FROM protected_endpoints WHERE endpoint IN (:endpoints)"#)?
            .bind_vec("endpoints", matched_rows)?
            .execute(&self.inner)
            .await?;
        Ok(())
    }
}

#[async_trait]
impl<RM> MintAuthDatabase for SQLMintAuthDatabase<RM>
where
    RM: SqlBackend + 'static,
{
    type Err = database::Error;

    async fn close(&self) -> Result<(), Error> {
        self.pool.close().await
    }

    async fn begin_transaction<'a>(
        &'a self,
    ) -> Result<Box<dyn MintAuthTransaction<database::Error> + Send + Sync + 'a>, database::Error>
    {
        Ok(Box::new(SQLTransaction::<RM> {
            inner: self.pool.begin_transaction().await?,
        }))
    }

    async fn get_active_keyset_id(&self) -> Result<Option<Id>, Self::Err> {
        let conn = self.pool.acquire().await?;
        Ok(query(
            r#"
            SELECT
                id
            FROM
                keyset
            WHERE
                active = :active;
            "#,
        )?
        .bind("active", true)
        .pluck(&conn)
        .await?
        .map(|id| Ok::<_, Error>(column_as_string!(id, Id::from_str, Id::from_bytes)))
        .transpose()?)
    }

    async fn get_proofs_states(&self, ys: &[PublicKey]) -> Result<Vec<Option<State>>, Self::Err> {
        let conn = self.pool.acquire().await?;
        let mut current_states = query(r#"SELECT y, state FROM proof WHERE y IN (:ys)"#)?
            .bind_vec("ys", ys.iter().map(|y| y.to_bytes().to_vec()).collect())?
            .fetch_all(&conn)
            .await?
            .into_iter()
            .map(|row| {
                Ok((
                    column_as_string!(&row[0], PublicKey::from_hex, PublicKey::from_slice),
                    column_as_string!(&row[1], State::from_str),
                ))
            })
            .collect::<Result<HashMap<_, _>, Error>>()?;

        Ok(ys.iter().map(|y| current_states.remove(y)).collect())
    }

    async fn get_auth_for_endpoint(
        &self,
        protected_endpoint: ProtectedEndpoint,
    ) -> Result<Option<AuthRequired>, Self::Err> {
        let conn = self.pool.acquire().await?;
        let protected_endpoint = protected_endpoint.normalized();
        if let Some(auth) =
            query(r#"SELECT auth FROM protected_endpoints WHERE endpoint = :endpoint"#)?
                .bind("endpoint", serde_json::to_string(&protected_endpoint)?)
                .pluck(&conn)
                .await?
                .map(|auth| {
                    Ok::<_, Error>(column_as_string!(
                        auth,
                        serde_json::from_str,
                        serde_json::from_slice
                    ))
                })
                .transpose()?
        {
            return Ok(Some(auth));
        }

        // Fall back to scanning for legacy mixed-case rows stored by earlier versions.
        for row in query(r#"SELECT endpoint, auth FROM protected_endpoints"#)?
            .fetch_all(&conn)
            .await?
        {
            let raw_endpoint: String =
                column_as_string!(row.first().ok_or(Error::InvalidDbResponse)?);
            if let Ok(stored_endpoint) = serde_json::from_str::<ProtectedEndpoint>(&raw_endpoint) {
                if stored_endpoint.normalized() == protected_endpoint {
                    let auth: AuthRequired = column_as_string!(
                        row.get(1).ok_or(Error::InvalidDbResponse)?,
                        serde_json::from_str,
                        serde_json::from_slice
                    );
                    return Ok(Some(auth));
                }
            }
        }

        Ok(None)
    }

    async fn get_auth_for_endpoints(
        &self,
    ) -> Result<HashMap<ProtectedEndpoint, Option<AuthRequired>>, Self::Err> {
        let conn = self.pool.acquire().await?;
        Ok(query(r#"SELECT endpoint, auth FROM protected_endpoints"#)?
            .fetch_all(&conn)
            .await?
            .into_iter()
            .map(|row| {
                let endpoint =
                    column_as_string!(&row[0], serde_json::from_str, serde_json::from_slice);
                let auth = column_as_string!(&row[1], serde_json::from_str, serde_json::from_slice);
                Ok((endpoint, Some(auth)))
            })
            .collect::<Result<HashMap<_, _>, Error>>()?)
    }
}
