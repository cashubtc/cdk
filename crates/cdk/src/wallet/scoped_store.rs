//! Wallet-scoped database view enforcing `(mint_url, unit)` isolation.
//!
//! Multiple [`crate::wallet::Wallet`] instances in a
//! [`crate::wallet::WalletRepository`] share one [`WalletDatabase`]. Routing
//! wallet quote and saga reads through [`ScopedWalletStore`] guarantees at a
//! single boundary that records belonging to another mint or currency unit
//! cannot leak into this wallet.

use std::sync::Arc;

use cdk_common::database::{self, WalletDatabase};
use cdk_common::wallet::{MeltQuote, MintQuote, WalletSaga};
use uuid::Uuid;

use crate::error::Error;
use crate::mint_url::MintUrl;
use crate::nuts::CurrencyUnit;

/// Read view over a shared [`WalletDatabase`] scoped to one `(mint_url, unit)`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScopedWalletStore<'a> {
    db: &'a Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
    mint_url: &'a MintUrl,
    unit: &'a CurrencyUnit,
}

impl<'a> ScopedWalletStore<'a> {
    /// Creates a store view scoped to `(mint_url, unit)`.
    pub(crate) fn new(
        db: &'a Arc<dyn WalletDatabase<database::Error> + Send + Sync>,
        mint_url: &'a MintUrl,
        unit: &'a CurrencyUnit,
    ) -> Self {
        Self { db, mint_url, unit }
    }

    fn matches_mint_quote(&self, quote: &MintQuote) -> bool {
        &quote.mint_url == self.mint_url && &quote.unit == self.unit
    }

    fn matches_melt_quote(&self, quote: &MeltQuote) -> bool {
        &quote.unit == self.unit
            && quote
                .mint_url
                .as_ref()
                .is_none_or(|mint_url| mint_url == self.mint_url)
    }

    fn matches_saga(&self, saga: &WalletSaga) -> bool {
        &saga.mint_url == self.mint_url && &saga.unit == self.unit
    }

    /// Loads a mint quote only if it belongs to this wallet's `(mint_url, unit)`.
    pub(crate) async fn get_mint_quote(&self, quote_id: &str) -> Result<Option<MintQuote>, Error> {
        Ok(self
            .db
            .get_mint_quote(quote_id)
            .await?
            .filter(|quote| self.matches_mint_quote(quote)))
    }

    /// Lists all mint quotes belonging to this wallet's `(mint_url, unit)`.
    pub(crate) async fn get_mint_quotes(&self) -> Result<Vec<MintQuote>, Error> {
        let mut quotes = self.db.get_mint_quotes().await?;
        quotes.retain(|quote| self.matches_mint_quote(quote));
        Ok(quotes)
    }

    /// Lists unissued mint quotes belonging to this wallet's `(mint_url, unit)`.
    pub(crate) async fn get_unissued_mint_quotes(&self) -> Result<Vec<MintQuote>, Error> {
        let mut quotes = self.db.get_unissued_mint_quotes().await?;
        quotes.retain(|quote| self.matches_mint_quote(quote));
        Ok(quotes)
    }

    /// Loads a melt quote only if it belongs to this wallet's `(mint_url, unit)`.
    pub(crate) async fn get_melt_quote(&self, quote_id: &str) -> Result<Option<MeltQuote>, Error> {
        Ok(self
            .db
            .get_melt_quote(quote_id)
            .await?
            .filter(|quote| self.matches_melt_quote(quote)))
    }

    /// Lists all melt quotes belonging to this wallet's `(mint_url, unit)`.
    pub(crate) async fn get_melt_quotes(&self) -> Result<Vec<MeltQuote>, Error> {
        let mut quotes = self.db.get_melt_quotes().await?;
        quotes.retain(|quote| self.matches_melt_quote(quote));
        Ok(quotes)
    }

    /// Loads a saga only if it belongs to this wallet's `(mint_url, unit)`.
    pub(crate) async fn get_saga(&self, id: &Uuid) -> Result<Option<WalletSaga>, Error> {
        Ok(self
            .db
            .get_saga(id)
            .await?
            .filter(|saga| self.matches_saga(saga)))
    }

    /// Lists all incomplete sagas belonging to this wallet's `(mint_url, unit)`.
    pub(crate) async fn get_incomplete_sagas(&self) -> Result<Vec<WalletSaga>, Error> {
        let mut sagas = self.db.get_incomplete_sagas().await?;
        sagas.retain(|saga| self.matches_saga(saga));
        Ok(sagas)
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use cdk_common::nuts::{MeltQuoteState, PaymentMethod};
    use cdk_common::wallet::{OperationData, SendOperationData, SendSagaState, WalletSagaState};

    use super::*;
    use crate::wallet::test_utils::{create_test_db, test_melt_quote, test_mint_quote};
    use crate::wallet::Wallet;
    use crate::Amount;

    #[tokio::test]
    async fn scoped_store_isolates_quotes_and_sagas_by_mint_and_unit() {
        let db = create_test_db().await;
        let mint_a = MintUrl::from_str("https://mint-a.example.com").unwrap();
        let mint_b = MintUrl::from_str("https://mint-b.example.com").unwrap();

        let wallet_a_sat = Wallet::new(
            &mint_a.to_string(),
            CurrencyUnit::Sat,
            db.clone(),
            [1u8; 64],
            None,
        )
        .unwrap();

        // Mint quotes across (mint_a, Sat), (mint_a, Usd), (mint_b, Sat)
        let mut q_a_sat = test_mint_quote(mint_a.clone());
        q_a_sat.id = "mq-a-sat".to_string();
        q_a_sat.unit = CurrencyUnit::Sat;
        db.add_mint_quote(q_a_sat).await.unwrap();

        let mut q_a_usd = test_mint_quote(mint_a.clone());
        q_a_usd.id = "mq-a-usd".to_string();
        q_a_usd.unit = CurrencyUnit::Usd;
        db.add_mint_quote(q_a_usd).await.unwrap();

        let mut q_b_sat = test_mint_quote(mint_b.clone());
        q_b_sat.id = "mq-b-sat".to_string();
        q_b_sat.unit = CurrencyUnit::Sat;
        db.add_mint_quote(q_b_sat).await.unwrap();

        assert!(wallet_a_sat
            .store()
            .get_mint_quote("mq-a-sat")
            .await
            .unwrap()
            .is_some());
        assert!(wallet_a_sat
            .store()
            .get_mint_quote("mq-a-usd")
            .await
            .unwrap()
            .is_none());
        assert!(wallet_a_sat
            .store()
            .get_mint_quote("mq-b-sat")
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            wallet_a_sat.store().get_mint_quotes().await.unwrap().len(),
            1
        );

        // Melt quotes across (mint_a, Sat), (mint_b, Sat), (mint_a, Usd)
        let mut melt_a_sat = test_melt_quote();
        melt_a_sat.id = "melt-a-sat".to_string();
        melt_a_sat.unit = CurrencyUnit::Sat;
        melt_a_sat.mint_url = Some(mint_a.clone());
        melt_a_sat.state = MeltQuoteState::Pending;
        melt_a_sat.payment_method = PaymentMethod::BOLT11;
        db.add_melt_quote(melt_a_sat).await.unwrap();

        let mut melt_b_sat = test_melt_quote();
        melt_b_sat.id = "melt-b-sat".to_string();
        melt_b_sat.unit = CurrencyUnit::Sat;
        melt_b_sat.mint_url = Some(mint_b.clone());
        melt_b_sat.state = MeltQuoteState::Pending;
        melt_b_sat.payment_method = PaymentMethod::BOLT11;
        db.add_melt_quote(melt_b_sat).await.unwrap();

        let mut melt_a_usd = test_melt_quote();
        melt_a_usd.id = "melt-a-usd".to_string();
        melt_a_usd.unit = CurrencyUnit::Usd;
        melt_a_usd.mint_url = Some(mint_a.clone());
        melt_a_usd.state = MeltQuoteState::Pending;
        melt_a_usd.payment_method = PaymentMethod::BOLT11;
        db.add_melt_quote(melt_a_usd).await.unwrap();

        let pending_melts = wallet_a_sat.get_pending_melt_quotes().await.unwrap();
        assert_eq!(pending_melts.len(), 1);
        assert_eq!(pending_melts[0].id, "melt-a-sat");
        assert!(wallet_a_sat
            .store()
            .get_melt_quote("melt-b-sat")
            .await
            .unwrap()
            .is_none());
        assert!(wallet_a_sat
            .store()
            .get_melt_quote("melt-a-usd")
            .await
            .unwrap()
            .is_none());

        // Pending send sagas across (mint_a, Sat) and (mint_a, Usd)
        let saga_sat_id = Uuid::now_v7();
        let saga_usd_id = Uuid::now_v7();
        let make_send_saga = |id: Uuid, mint_url: MintUrl, unit: CurrencyUnit| {
            WalletSaga::new(
                id,
                WalletSagaState::Send(SendSagaState::TokenCreated),
                Amount::from(100),
                mint_url,
                unit,
                OperationData::Send(SendOperationData {
                    amount: Amount::from(100),
                    memo: None,
                    counter_start: None,
                    counter_end: None,
                    proofs: None,
                    token: None,
                }),
            )
        };
        db.add_saga(make_send_saga(
            saga_sat_id,
            mint_a.clone(),
            CurrencyUnit::Sat,
        ))
        .await
        .unwrap();
        db.add_saga(make_send_saga(
            saga_usd_id,
            mint_a.clone(),
            CurrencyUnit::Usd,
        ))
        .await
        .unwrap();

        let pending_sends = wallet_a_sat.get_pending_sends().await.unwrap();
        assert_eq!(pending_sends, vec![saga_sat_id]);
        assert!(wallet_a_sat
            .store()
            .get_saga(&saga_usd_id)
            .await
            .unwrap()
            .is_none());
    }
}
