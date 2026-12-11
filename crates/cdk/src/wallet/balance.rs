use cdk_common::database::KeysetFilter;
use tracing::instrument;

use crate::nuts::State;
use crate::{Amount, Error, Wallet};

impl Wallet {
    async fn balance_for_states(&self, states: Vec<State>) -> Result<Amount, Error> {
        let expired: Vec<_> = self.expired_keyset_ids().await?.into_iter().collect();
        let filter = (!expired.is_empty()).then_some(KeysetFilter::Exclude(expired));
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
    /// Proofs on expired keysets are left out: the mint rejects them as inputs,
    /// so they cannot be spent. See
    /// [`total_expired_balance`](Self::total_expired_balance).
    #[instrument(skip(self))]
    pub async fn total_balance(&self) -> Result<Amount, Error> {
        self.balance_for_states(vec![State::Unspent]).await
    }

    /// Total balance held on expired keysets
    ///
    /// The mint no longer accepts these proofs, so they are left out of
    /// [`total_balance`](Self::total_balance). This reports them separately so a
    /// caller can show funds that are stranded. It spans the unspent, pending
    /// and reserved states, so those three balances plus this one count every
    /// proof the wallet stores in one of them exactly once.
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
                Some(KeysetFilter::Include(expired)),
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
