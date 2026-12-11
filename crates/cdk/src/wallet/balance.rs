use tracing::instrument;

use crate::nuts::nut00::ProofsMethods;
use crate::nuts::State;
use crate::{Amount, Error, Wallet};

impl Wallet {
    /// Total unspent balance of wallet
    ///
    /// Proofs on expired keysets are excluded because the mint rejects them as
    /// inputs.
    #[instrument(skip(self))]
    pub async fn total_balance(&self) -> Result<Amount, Error> {
        let expired = self.expired_keyset_ids().await?;
        if expired.is_empty() {
            // Use the efficient balance query when no keyset has expired
            let balance = self
                .localstore
                .get_balance(
                    Some(self.mint_url.clone()),
                    Some(self.unit.clone()),
                    Some(vec![State::Unspent]),
                )
                .await?;
            return Ok(Amount::from(balance));
        }

        Ok(self.get_unspent_proofs().await?.total_amount()?)
    }

    /// Total pending balance
    #[instrument(skip(self))]
    pub async fn total_pending_balance(&self) -> Result<Amount, Error> {
        Ok(self.get_pending_proofs().await?.total_amount()?)
    }

    /// Total reserved balance
    #[instrument(skip(self))]
    pub async fn total_reserved_balance(&self) -> Result<Amount, Error> {
        Ok(self.get_reserved_proofs().await?.total_amount()?)
    }
}
