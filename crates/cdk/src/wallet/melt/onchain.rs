use cdk_common::nut00::KnownMethod;
use cdk_common::wallet::MeltQuote;
use cdk_common::{MeltQuoteCreateResponse, MeltQuoteRequest, PaymentMethod};
use tracing::instrument;

use crate::nuts::MeltQuoteOnchainRequest;
use crate::{Amount, Error, Wallet};

fn wallet_melt_quote_from_onchain_response(
    mint_url: &crate::mint_url::MintUrl,
    unit: &crate::nuts::CurrencyUnit,
    response: cdk_common::MeltQuoteOnchainResponse<String>,
    fee_option: cdk_common::nuts::nut30::MeltQuoteOnchainFeeOption,
) -> MeltQuote {
    MeltQuote {
        id: response.quote,
        mint_url: Some(mint_url.clone()),
        amount: response.amount,
        request: response.request,
        unit: unit.clone(),
        fee_reserve: fee_option.fee_reserve,
        state: response.state,
        expiry: response.expiry,
        payment_proof: response.outpoint.clone(),
        estimated_blocks: Some(fee_option.estimated_blocks),
        fee_index: Some(fee_option.fee_index),
        payment_method: PaymentMethod::Known(KnownMethod::Onchain),
        used_by_operation: None,
        version: 0,
    }
}

impl Wallet {
    /// Fetch available onchain melt quote options.
    #[instrument(skip(self, max_fee_amount))]
    pub async fn quote_onchain_melt_options(
        &self,
        address: &str,
        amount: Amount,
        max_fee_amount: Option<Amount>,
    ) -> Result<Vec<MeltQuote>, Error> {
        let quote_request = MeltQuoteOnchainRequest {
            request: address.to_string(),
            unit: self.unit.clone(),
            amount,
        };

        let quote_res = self
            .client
            .post_melt_quote(MeltQuoteRequest::Onchain(quote_request))
            .await?;

        let quote_res = match quote_res {
            MeltQuoteCreateResponse::Onchain(quote) => quote,
            _ => return Err(Error::InvalidPaymentMethod),
        };

        if quote_res.fee_options.is_empty() {
            return Err(Error::OnchainFeeOptionsEmpty);
        }

        let mut filtered_quotes = Vec::new();

        for fee_option in quote_res.fee_options.clone() {
            if let Some(max_fee) = max_fee_amount {
                if fee_option.fee_reserve > max_fee {
                    continue;
                }
            }

            filtered_quotes.push(wallet_melt_quote_from_onchain_response(
                &self.mint_url,
                &self.unit,
                quote_res.clone(),
                fee_option,
            ));
        }

        if filtered_quotes.is_empty() {
            return Err(Error::MaxFeeExceeded);
        }

        Ok(filtered_quotes)
    }

    /// Persist a selected onchain melt quote.
    #[instrument(skip(self))]
    pub async fn select_onchain_melt_quote(&self, quote: MeltQuote) -> Result<MeltQuote, Error> {
        self.localstore.add_melt_quote(quote.clone()).await?;

        Ok(quote)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cdk_common::nuts::nut30::MeltQuoteOnchainFeeOption;
    use cdk_common::nuts::{CurrencyUnit, MeltQuoteOnchainResponse, MeltQuoteState};
    use cdk_common::{MeltQuoteCreateResponse, PaymentMethod};

    use crate::wallet::test_utils::{
        create_test_db, create_test_wallet_with_mock, MockMintConnector,
    };
    use crate::{Amount, Error};

    fn onchain_create_response(
        fee_options: Vec<MeltQuoteOnchainFeeOption>,
    ) -> MeltQuoteCreateResponse<String> {
        MeltQuoteCreateResponse::Onchain(MeltQuoteOnchainResponse {
            quote: "onchain-melt-quote".to_string(),
            amount: Amount::from(50_000),
            state: MeltQuoteState::Unpaid,
            expiry: u64::MAX,
            request: "bc1qexample".to_string(),
            unit: CurrencyUnit::Sat,
            method: PaymentMethod::from("onchain"),
            fee_options,
            selected_fee_index: None,
            outpoint: None,
            change: None,
        })
    }

    #[tokio::test]
    async fn quote_onchain_melt_options_empty_returns_onchain_fee_options_empty() {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.push_post_melt_quote_response(Ok(onchain_create_response(vec![])));
        let wallet = create_test_wallet_with_mock(db, mock_client).await;

        let err = wallet
            .quote_onchain_melt_options("bc1qexample", Amount::from(50_000), None)
            .await
            .expect_err("empty fee options must error");

        assert!(matches!(err, Error::OnchainFeeOptionsEmpty), "{err:?}");
    }

    #[tokio::test]
    async fn quote_onchain_melt_options_filtered_out_returns_max_fee_exceeded() {
        let db = create_test_db().await;
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.push_post_melt_quote_response(Ok(onchain_create_response(vec![
            MeltQuoteOnchainFeeOption {
                fee_index: 0,
                estimated_blocks: 1,
                fee_reserve: Amount::from(500),
            },
        ])));
        let wallet = create_test_wallet_with_mock(db, mock_client).await;

        let err = wallet
            .quote_onchain_melt_options(
                "bc1qexample",
                Amount::from(50_000),
                Some(Amount::from(100)),
            )
            .await
            .expect_err("all fee options above max_fee must error");

        assert!(matches!(err, Error::MaxFeeExceeded), "{err:?}");
    }
}
