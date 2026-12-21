use cdk_common::wallet::MeltQuote;
use cdk_common::{MeltQuoteCreateResponse, MeltQuoteRequest, PaymentMethod};
use tracing::instrument;

use crate::nuts::{MeltOptions, MeltQuoteCustomRequest};
use crate::{Error, Wallet};

impl Wallet {
    /// Melt Quote for Custom Payment Method
    ///
    /// # Arguments
    /// * `method` - Custom payment method name
    /// * `request` - Payment request string (method-specific format)
    /// * `_options` - Melt options (currently unused for custom methods)
    /// * `extra` - Optional extra payment-method-specific data as JSON
    #[instrument(skip(self, request, extra))]
    pub(crate) async fn melt_quote_custom(
        &self,
        method: &str,
        request: String,
        _options: Option<MeltOptions>,
        extra: Option<serde_json::Value>,
    ) -> Result<MeltQuote, Error> {
        let (metadata, refresh_err) = self
            .load_metadata_or_refresh(Default::default(), |metadata| {
                !metadata.status.fetched_from_mint()
                    && metadata.keysets_for_unit(&self.unit).next().is_none()
            })
            .await?;
        if metadata.keysets_for_unit(&self.unit).next().is_none() {
            return Err(refresh_err.unwrap_or(Error::UnknownKeySet));
        }

        let quote_request = MeltQuoteCustomRequest {
            method: method.to_string(),
            request: request.clone(),
            unit: self.unit.clone(),
            amount: None,
            extra: extra.unwrap_or(serde_json::Value::Null),
        };
        let quote_res = self
            .client
            .post_melt_quote(MeltQuoteRequest::Custom(quote_request))
            .await?;

        let quote_res = match quote_res {
            MeltQuoteCreateResponse::Custom((_, response)) => response,
            _ => return Err(Error::InvalidPaymentMethod),
        };

        // Construct MeltQuote from custom response
        // Use response's request if present, otherwise fallback to input request
        let quote_request_str = quote_res.request.unwrap_or(request);

        let quote = MeltQuote {
            id: quote_res.quote,
            mint_url: Some(self.mint_url.clone()),
            amount: quote_res.amount,
            request: quote_request_str,
            unit: self.unit.clone(),
            fee_reserve: quote_res.fee_reserve.unwrap_or_default(),
            state: quote_res.state,
            expiry: quote_res.expiry,
            payment_proof: quote_res.payment_preimage,
            estimated_blocks: None,
            fee_index: None,
            payment_method: PaymentMethod::Custom(method.to_string()),

            used_by_operation: None,
            version: 0,
        };

        self.localstore.add_melt_quote(quote.clone()).await?;

        Ok(quote)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cdk_common::nuts::{CurrencyUnit, MeltQuoteCustomResponse, MeltQuoteState};
    use cdk_common::{Amount, MeltQuoteCreateResponse, PaymentMethod};

    use crate::wallet::test_utils::{
        create_test_db, create_test_wallet_with_mock, make_inactive_keyset, MockMintConnector,
    };

    #[tokio::test]
    async fn melt_quote_custom_allows_inactive_only_mint_without_fetching_keys() {
        let client = Arc::new(MockMintConnector::new());
        client.set_mint_keys_response(Ok(vec![make_inactive_keyset()]));
        client.push_post_melt_quote_response(Ok(MeltQuoteCreateResponse::Custom((
            PaymentMethod::Custom("custom".to_string()),
            MeltQuoteCustomResponse {
                quote: "quote-1".to_string(),
                method: PaymentMethod::Custom("custom".to_string()),
                amount: Amount::from(10),
                fee_reserve: Some(Amount::ZERO),
                state: MeltQuoteState::Unpaid,
                expiry: 0,
                payment_preimage: None,
                change: None,
                request: Some("req-1".to_string()),
                unit: Some(CurrencyUnit::Sat),
                extra: serde_json::Value::Null,
            },
        ))));

        let wallet = create_test_wallet_with_mock(create_test_db().await, client.clone()).await;
        let quote = wallet
            .melt_quote_custom("custom", "req-1".to_string(), None, None)
            .await
            .expect("custom melt quote should succeed without an active keyset");

        assert_eq!(quote.id, "quote-1");
        assert!(client.get_mint_keyset_requests().is_empty());
    }

    #[tokio::test]
    async fn melt_quote_custom_discovers_unit_after_other_unit_cached_db() {
        use cdk_common::nuts::Id;

        use crate::wallet::test_utils::{test_keyset, test_mint_url};

        let db = create_test_db().await;
        let sat = test_keyset();
        let mut msat = sat.clone();
        msat.unit = CurrencyUnit::Msat;
        msat.id = Id::v2_from_data(
            &msat.keys,
            &msat.unit,
            msat.input_fee_ppk,
            msat.final_expiry,
        );

        let client = Arc::new(MockMintConnector::new());
        client.set_mint_keys_response(Ok(vec![sat.clone(), msat.clone()]));
        client.push_post_melt_quote_response(Ok(MeltQuoteCreateResponse::Custom((
            PaymentMethod::Custom("custom".to_string()),
            MeltQuoteCustomResponse {
                quote: "quote-msat".to_string(),
                method: PaymentMethod::Custom("custom".to_string()),
                amount: Amount::from(10),
                fee_reserve: Some(Amount::ZERO),
                state: MeltQuoteState::Unpaid,
                expiry: 0,
                payment_preimage: None,
                change: None,
                request: Some("req-msat".to_string()),
                unit: Some(CurrencyUnit::Msat),
                extra: serde_json::Value::Null,
            },
        ))));

        // Cache only SAT keysets in the database.
        let sat_wallet = create_test_wallet_with_mock(db.clone(), client.clone()).await;
        sat_wallet.active_keyset().await.unwrap();

        // Reopen the database with an MSAT wallet and request a custom melt quote.
        let msat_wallet = crate::wallet::WalletBuilder::new()
            .mint_url(test_mint_url())
            .unit(CurrencyUnit::Msat)
            .localstore(db)
            .seed([9; 64])
            .shared_client(client.clone())
            .build()
            .unwrap();
        msat_wallet.set_metadata_cache_ttl(None);

        let quote = msat_wallet
            .melt_quote_custom("custom", "req-msat".to_string(), None, None)
            .await
            .expect("custom melt quote should refresh and discover msat unit");
        assert_eq!(quote.id, "quote-msat");
        assert_eq!(client.get_mint_keyset_requests(), vec![sat.id]);
    }
}
