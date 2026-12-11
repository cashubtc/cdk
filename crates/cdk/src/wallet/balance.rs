use cdk_common::database::BalanceKeysetFilter;
use tracing::instrument;

use crate::nuts::State;
use crate::{Amount, Error, Wallet};

impl Wallet {
    async fn balance_for_states(&self, states: Vec<State>) -> Result<Amount, Error> {
        let expired: Vec<_> = self.expired_keyset_ids().await?.into_iter().collect();
        let filter = (!expired.is_empty()).then_some(BalanceKeysetFilter::Exclude(expired));
        let balance = self
            .localstore
            .get_balance(
                Some(self.mint_url.clone()),
                Some(self.unit.clone()),
                Some(states),
                filter,
            )
            .await?;
        Ok(Amount::from(balance))
    }

    /// Total unspent balance of wallet
    ///
    /// CDK excludes proofs on expired keysets because the mint is no longer
    /// obliged to redeem them. See
    /// [`total_expired_balance`](Self::total_expired_balance).
    #[instrument(skip(self))]
    pub async fn total_balance(&self) -> Result<Amount, Error> {
        self.balance_for_states(vec![State::Unspent]).await
    }

    /// Total balance held on expired keysets
    ///
    /// The mint is no longer obliged to redeem these proofs. CDK reports their
    /// value separately from the unspent, pending and reserved balances.
    /// This sum covers proofs in those three states.
    #[instrument(skip(self))]
    pub async fn total_expired_balance(&self) -> Result<Amount, Error> {
        let expired: Vec<_> = self.expired_keyset_ids().await?.into_iter().collect();
        if expired.is_empty() {
            return Ok(Amount::ZERO);
        }

        let balance = self
            .localstore
            .get_balance(
                Some(self.mint_url.clone()),
                Some(self.unit.clone()),
                Some(vec![State::Unspent, State::Pending, State::Reserved]),
                Some(BalanceKeysetFilter::Include(expired)),
            )
            .await?;
        Ok(Amount::from(balance))
    }

    /// Total pending balance
    #[instrument(skip(self))]
    pub async fn total_pending_balance(&self) -> Result<Amount, Error> {
        self.balance_for_states(vec![State::Pending]).await
    }

    /// Total reserved balance
    #[instrument(skip(self))]
    pub async fn total_reserved_balance(&self) -> Result<Amount, Error> {
        self.balance_for_states(vec![State::Reserved]).await
    }
}
