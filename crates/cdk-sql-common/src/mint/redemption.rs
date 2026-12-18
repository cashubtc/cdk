use std::collections::BTreeMap;

use async_trait::async_trait;
use cdk_common::database::mint::{Redemption, RedemptionInput, RedemptionTransaction};
use cdk_common::database::Error;
use cdk_common::mint_url::MintUrl;
use cdk_common::{Error as MintError, Id, State};
use uuid::Uuid;

use super::SQLTransaction;
use crate::database::{DatabaseExecutor, SqlBackend};
use crate::stmt::query;
use crate::{column_as_number, column_as_string, unpack_into};

/// Both ledgers are read in one statement. SPENT takes precedence over PENDING.
pub(super) async fn states(
    executor: &impl DatabaseExecutor,
    issuer: &MintUrl,
    hashes: &[String],
) -> Result<Vec<State>, Error> {
    if hashes.is_empty() {
        return Ok(Vec::new());
    }
    let mut found = BTreeMap::new();
    for row in query(
        "SELECT proof_hash, state FROM (
            SELECT issuer, proof_hash, state FROM delegation_mirror
            UNION ALL
            SELECT issuer, proof_hash, state FROM delegation_redemption
         ) AS combined WHERE issuer = :issuer AND proof_hash IN (:hashes)",
    )?
    .bind("issuer", issuer.to_string())
    .bind_vec("hashes", hashes.to_vec())?
    .fetch_all(executor)
    .await?
    {
        unpack_into!(let (hash, state) = row);
        let state: State = column_as_string!(state, str::parse::<State>);
        let value = found
            .entry(column_as_string!(hash))
            .or_insert(State::Unspent);
        if state == State::Spent || (*value == State::Unspent && state == State::Pending) {
            *value = state;
        }
    }
    Ok(hashes
        .iter()
        .map(|hash| found.get(hash).copied().unwrap_or(State::Unspent))
        .collect())
}

#[async_trait]
impl<RM: SqlBackend + 'static> RedemptionTransaction for SQLTransaction<RM> {
    async fn reserve_redemption(
        &mut self,
        operation_id: &Uuid,
        issuer: &MintUrl,
        asset: &str,
        capacity_msat: u64,
        inputs: &[RedemptionInput],
    ) -> Result<(), MintError> {
        let url = issuer.to_string();
        // Serialize admission with changes to the issuer's mirror and enrollment.
        let ready = query(
            "UPDATE delegation_source SET cursor = cursor
             WHERE issuer = :issuer AND bootstrapped = 1 AND suspended = 0",
        )?
        .bind("issuer", url.as_str())
        .execute(&self.inner)
        .await?;
        if ready != 1 {
            return Err(MintError::DelegationInactive);
        }
        let hashes = inputs
            .iter()
            .map(|input| input.proof_hash.clone())
            .collect::<Vec<_>>();
        let observed = states(&self.inner, issuer, &hashes).await?;
        if observed.contains(&State::Spent) {
            return Err(MintError::TokenAlreadySpent);
        }
        if observed.contains(&State::Pending) {
            return Err(MintError::TokenPending);
        }

        query(
            "INSERT INTO delegation_budget (asset, issuer, allocated_msat) VALUES (:asset, :issuer, 0)
             ON CONFLICT DO NOTHING",
        )?.bind("asset", asset).bind("issuer", url.as_str()).execute(&self.inner).await?;
        let debit = inputs.iter().try_fold(0u64, |sum, input| {
            sum.checked_add(input.amount_msat)
                .ok_or(MintError::AmountOverflow)
        })?;
        let remaining = capacity_msat
            .checked_sub(debit)
            .ok_or(MintError::DelegationReserveExhausted)?;
        let updated = query(
            "UPDATE delegation_budget SET allocated_msat = allocated_msat + :debit
             WHERE asset = :asset AND issuer = :issuer AND allocated_msat <= :remaining",
        )?
        .bind("asset", asset)
        .bind("issuer", url.as_str())
        .bind("debit", i64::try_from(debit).map_err(Error::from)?)
        .bind("remaining", i64::try_from(remaining).map_err(Error::from)?)
        .execute(&self.inner)
        .await?;
        if updated != 1 {
            return Err(MintError::DelegationReserveExhausted);
        }

        for input in inputs {
            query(
                "INSERT INTO delegation_redemption
                 (issuer, proof_hash, asset, operation_id, keyset_id, amount_msat, input_fee_ppk, state)
                 VALUES (:issuer, :hash, :asset, :operation, :id, :amount, :ppk, 'PENDING')",
            )?.bind("issuer", url.as_str())
              .bind("hash", input.proof_hash.as_str())
              .bind("asset", asset)
              .bind("operation", operation_id.to_string())
              .bind("id", input.keyset_id.to_string())
              .bind("amount", i64::try_from(input.amount_msat).map_err(Error::from)?)
              .bind("ppk", i64::try_from(input.input_fee_ppk).map_err(Error::from)?)
              .execute(&self.inner).await?;
        }
        Ok(())
    }

    async fn redemption(&mut self, operation_id: &Uuid) -> Result<Vec<Redemption>, Error> {
        let mut groups = BTreeMap::<String, Redemption>::new();
        for row in query(
            "SELECT issuer, asset, state, proof_hash, keyset_id, amount_msat, input_fee_ppk
             FROM delegation_redemption WHERE operation_id = :operation ORDER BY issuer, proof_hash",
        )?.bind("operation", operation_id.to_string()).fetch_all(&self.inner).await? {
            unpack_into!(let (issuer, asset, state, hash, id, amount, ppk) = row);
            let issuer: String = column_as_string!(issuer);
            let state: State = column_as_string!(state, str::parse::<State>);
            let input = RedemptionInput {
                keyset_id: column_as_string!(id, str::parse::<Id>),
                proof_hash: column_as_string!(hash),
                amount_msat: column_as_number!(amount),
                input_fee_ppk: column_as_number!(ppk),
            };
            let entry = match groups.entry(issuer.clone()) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => entry.insert(Redemption {
                    issuer: issuer.parse().map_err(|_| Error::InvalidDbResponse)?,
                    asset: column_as_string!(asset),
                    state,
                    inputs: Vec::new(),
                }),
            };
            if entry.state != state {
                return Err(Error::InvalidDbResponse);
            }
            entry.inputs.push(input);
        }
        Ok(groups.into_values().collect())
    }

    async fn complete_redemption(&mut self, operation_id: &Uuid) -> Result<(), Error> {
        query("UPDATE delegation_redemption SET state = 'SPENT' WHERE operation_id = :op AND state = 'PENDING'")?
            .bind("op", operation_id.to_string()).execute(&self.inner).await?;
        Ok(())
    }

    async fn release_redemption(&mut self, operation_id: &Uuid) -> Result<(), Error> {
        for entry in self.redemption(operation_id).await? {
            if entry.state != State::Pending {
                continue;
            }
            // Use the same lock order as admission and debit only deleted rows.
            query(
                "UPDATE delegation_budget SET allocated_msat = allocated_msat WHERE asset = :asset",
            )?
            .bind("asset", entry.asset.as_str())
            .execute(&self.inner)
            .await?;
            let released = query(
                "DELETE FROM delegation_redemption WHERE operation_id = :op AND asset = :asset
                 AND state = 'PENDING' RETURNING amount_msat",
            )?
            .bind("op", operation_id.to_string())
            .bind("asset", entry.asset.as_str())
            .fetch_all(&self.inner)
            .await?;
            let mut refund = 0_i64;
            for row in released {
                unpack_into!(let (amount) = row);
                let amount: i64 = column_as_number!(amount);
                refund = refund.checked_add(amount).ok_or(Error::AmountOverflow)?;
            }
            query("UPDATE delegation_budget SET allocated_msat = allocated_msat - :refund WHERE asset = :asset")?
                .bind("asset", entry.asset.as_str()).bind("refund", refund).execute(&self.inner).await?;
        }
        Ok(())
    }
}
