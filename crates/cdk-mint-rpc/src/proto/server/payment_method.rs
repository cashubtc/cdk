//! Payment method administration service.

use std::str::FromStr;

use cdk::cdk_payment::{self, BackendInfo};
use cdk::nuts::nut04::MintMethodSettings;
use cdk::nuts::nut05::MeltMethodSettings;
use cdk::nuts::{CurrencyUnit, PaymentMethod};
use cdk::types::PaymentProcessorKey;
use cdk::Amount;
use tonic::{Request, Response, Status};

use super::MintRPCServer;
use crate::payment_method::payment_method_service_server::PaymentMethodService;
use crate::payment_method::{BackendKind, BackendNetwork};

impl MintRPCServer {
    /// Updates the settings of one mint (NUT-04) payment method, keeping the
    /// current value of any setting that is not given
    ///
    /// Returns the method settings in effect after the update.
    async fn set_mint_method(
        &self,
        unit: &str,
        method: &str,
        min_amount: Option<u64>,
        max_amount: Option<u64>,
        options: Option<cdk::nuts::nut04::MintMethodOptions>,
        method_name: Option<String>,
    ) -> Result<MintMethodSettings, Status> {
        self.ensure_mutation_allowed().await?;
        let mut info = self
            .mint
            .mint_info()
            .await
            .map_err(|err| Status::internal(err.to_string()))?;

        let unit = CurrencyUnit::from_str(unit)
            .map_err(|_| Status::invalid_argument("Invalid unit".to_string()))?;

        let payment_method = PaymentMethod::from_str(method)
            .map_err(|_| Status::invalid_argument("Invalid method".to_string()))?;

        self.mint
            .get_payment_processor(unit.clone(), payment_method.clone())
            .map_err(|_| Status::invalid_argument("Unit payment method pair is not supported"))?;

        let current_nut04_settings = info.nuts.nut04.remove_settings(&unit, &payment_method);

        let updated_method_settings = MintMethodSettings {
            method: payment_method,
            unit,
            method_name: method_name.or_else(|| {
                current_nut04_settings
                    .as_ref()
                    .and_then(|s| s.method_name.clone())
            }),
            min_amount: min_amount
                .map(Amount::from)
                .or_else(|| current_nut04_settings.as_ref().and_then(|s| s.min_amount)),
            max_amount: max_amount
                .map(Amount::from)
                .or_else(|| current_nut04_settings.as_ref().and_then(|s| s.max_amount)),
            options: options.or_else(|| {
                current_nut04_settings
                    .as_ref()
                    .and_then(|s| s.options.clone())
            }),
        };

        info.nuts
            .nut04
            .methods
            .push(updated_method_settings.clone());

        self.mint
            .set_mint_info(info)
            .await
            .map_err(|err| Status::internal(err.to_string()))?;

        Ok(updated_method_settings)
    }

    /// Enables or disables minting and melting for the whole mint, keeping
    /// the current value of any flag that is not given
    ///
    /// Returns the (minting disabled, melting disabled) flags in effect after
    /// the update, applied in a single write.
    async fn set_disabled(
        &self,
        mint_disabled: Option<bool>,
        melt_disabled: Option<bool>,
    ) -> Result<(bool, bool), Status> {
        self.ensure_mutation_allowed().await?;
        let mut info = self
            .mint
            .mint_info()
            .await
            .map_err(|err| Status::internal(err.to_string()))?;

        if mint_disabled.is_none() && melt_disabled.is_none() {
            return Ok((info.nuts.nut04.disabled, info.nuts.nut05.disabled));
        }

        if let Some(disabled) = mint_disabled {
            info.nuts.nut04.disabled = disabled;
        }

        if let Some(disabled) = melt_disabled {
            info.nuts.nut05.disabled = disabled;
        }

        let flags = (info.nuts.nut04.disabled, info.nuts.nut05.disabled);

        self.mint
            .set_mint_info(info)
            .await
            .map_err(|err| Status::internal(err.to_string()))?;

        Ok(flags)
    }

    /// Updates the settings of one melt (NUT-05) payment method, keeping the
    /// current value of any setting that is not given
    ///
    /// Returns the method settings in effect after the update.
    async fn set_melt_method(
        &self,
        unit: &str,
        method: &str,
        min_amount: Option<u64>,
        max_amount: Option<u64>,
        options: Option<cdk::nuts::nut05::MeltMethodOptions>,
        method_name: Option<String>,
    ) -> Result<MeltMethodSettings, Status> {
        self.ensure_mutation_allowed().await?;
        let mut info = self
            .mint
            .mint_info()
            .await
            .map_err(|err| Status::internal(err.to_string()))?;

        let unit = CurrencyUnit::from_str(unit)
            .map_err(|_| Status::invalid_argument("Invalid unit".to_string()))?;

        let payment_method = PaymentMethod::from_str(method)
            .map_err(|_| Status::invalid_argument("Invalid method".to_string()))?;

        self.mint
            .get_payment_processor(unit.clone(), payment_method.clone())
            .map_err(|_| Status::invalid_argument("Unit payment method pair is not supported"))?;

        let current_nut05_settings = info.nuts.nut05.remove_settings(&unit, &payment_method);

        let updated_method_settings = MeltMethodSettings {
            method: payment_method,
            unit,
            method_name: method_name.or_else(|| {
                current_nut05_settings
                    .as_ref()
                    .and_then(|s| s.method_name.clone())
            }),
            min_amount: min_amount
                .map(Amount::from)
                .or_else(|| current_nut05_settings.as_ref().and_then(|s| s.min_amount)),
            max_amount: max_amount
                .map(Amount::from)
                .or_else(|| current_nut05_settings.as_ref().and_then(|s| s.max_amount)),
            options: options.or_else(|| {
                current_nut05_settings
                    .as_ref()
                    .and_then(|s| s.options.clone())
            }),
        };

        info.nuts
            .nut05
            .methods
            .push(updated_method_settings.clone());

        self.mint
            .set_mint_info(info)
            .await
            .map_err(|err| Status::internal(err.to_string()))?;

        Ok(updated_method_settings)
    }
}

#[tonic::async_trait]
impl PaymentMethodService for MintRPCServer {
    /// Updates the settings of one mint (NUT-04) payment method
    async fn update_mint_method(
        &self,
        request: Request<crate::payment_method::UpdateMintMethodRequest>,
    ) -> Result<Response<crate::payment_method::UpdateMintMethodResponse>, Status> {
        let request = request.into_inner();
        let parsed_method = PaymentMethod::from_str(&request.method).ok();

        let options = match (request.options, request.bolt12_options) {
            (Some(_), Some(_)) => {
                return Err(Status::invalid_argument(
                    "Cannot set both options and bolt12_options".to_string(),
                ));
            }
            (Some(options), None) => {
                if parsed_method.as_ref().is_some_and(|m| !m.is_bolt11()) {
                    return Err(Status::invalid_argument(
                        "Options can only be set on the bolt11 method".to_string(),
                    ));
                }
                Some(cdk::nuts::nut04::MintMethodOptions::Bolt11 {
                    description: options.description,
                })
            }
            (None, Some(options)) => {
                if parsed_method.as_ref().is_some_and(|m| !m.is_bolt12()) {
                    return Err(Status::invalid_argument(
                        "Bolt12 options can only be set on the bolt12 method".to_string(),
                    ));
                }
                Some(cdk::nuts::nut04::MintMethodOptions::Bolt12 {
                    description: options.description,
                })
            }
            (None, None) => None,
        };

        let settings = self
            .set_mint_method(
                &request.unit,
                &request.method,
                request.min_amount,
                request.max_amount,
                options,
                request.method_name,
            )
            .await?;

        Ok(Response::new(settings.into()))
    }

    /// Updates the settings of one melt (NUT-05) payment method
    async fn update_melt_method(
        &self,
        request: Request<crate::payment_method::UpdateMeltMethodRequest>,
    ) -> Result<Response<crate::payment_method::UpdateMeltMethodResponse>, Status> {
        let request = request.into_inner();

        if request.options.is_some()
            && PaymentMethod::from_str(&request.method).is_ok_and(|method| !method.is_bolt11())
        {
            return Err(Status::invalid_argument(
                "Options can only be set on the bolt11 method".to_string(),
            ));
        }

        let options = request
            .options
            .map(|options| cdk::nuts::nut05::MeltMethodOptions::Bolt11 {
                amountless: options.amountless,
            });

        let settings = self
            .set_melt_method(
                &request.unit,
                &request.method,
                request.min_amount,
                request.max_amount,
                options,
                request.method_name,
            )
            .await?;

        Ok(Response::new(settings.into()))
    }

    /// Enables or disables minting and melting for the whole mint
    async fn update_disabled(
        &self,
        request: Request<crate::payment_method::UpdateDisabledRequest>,
    ) -> Result<Response<crate::payment_method::UpdateDisabledResponse>, Status> {
        let request = request.into_inner();

        let (mint_disabled, melt_disabled) = self
            .set_disabled(request.mint_disabled, request.melt_disabled)
            .await?;

        Ok(Response::new(
            crate::payment_method::UpdateDisabledResponse {
                mint_disabled,
                melt_disabled,
            },
        ))
    }

    /// Lists the payment backends of the mint, what each one is, and the units and methods it
    /// serves
    async fn list_payment_backends(
        &self,
        _request: Request<crate::payment_method::ListPaymentBackendsRequest>,
    ) -> Result<Response<crate::payment_method::ListPaymentBackendsResponse>, Status> {
        let mut backends = Vec::new();
        for (processor, keys) in self.mint.get_payment_processors() {
            let info = processor
                .get_backend_info()
                .await
                .inspect_err(|err| {
                    tracing::warn!("Payment backend did not report its info: {}", err)
                })
                .unwrap_or_default();
            backends.push(build_payment_backend(info, keys));
        }

        Ok(Response::new(
            crate::payment_method::ListPaymentBackendsResponse {
                backends: merge_backends(backends),
            },
        ))
    }
}

/// Builds a list entry from what a backend reports and the pairs it serves
fn build_payment_backend(
    info: BackendInfo,
    keys: Vec<PaymentProcessorKey>,
) -> crate::payment_method::PaymentBackend {
    crate::payment_method::PaymentBackend {
        serves: keys
            .into_iter()
            .map(|key| crate::payment_method::ServedMethod {
                unit: key.unit.to_string(),
                method: key.method.to_string(),
            })
            .collect(),
        kind: info
            .kind
            .map_or(BackendKind::Unspecified, BackendKind::from)
            .into(),
        implementation: info.implementation,
        version: info.version,
        id: info.id,
        label: info.label,
        network: info
            .network
            .map_or(BackendNetwork::Unspecified, BackendNetwork::from)
            .into(),
    }
}

/// Merges entries that report the same kind and ID into the first of them
fn merge_backends(
    entries: Vec<crate::payment_method::PaymentBackend>,
) -> Vec<crate::payment_method::PaymentBackend> {
    let mut merged: Vec<crate::payment_method::PaymentBackend> = Vec::new();
    for entry in entries {
        match merged
            .iter_mut()
            .find(|seen| entry.id.is_some() && seen.kind == entry.kind && seen.id == entry.id)
        {
            Some(seen) => seen.serves.extend(entry.serves),
            None => merged.push(entry),
        }
    }
    for backend in &mut merged {
        backend
            .serves
            .sort_by(|a, b| (&a.unit, &a.method).cmp(&(&b.unit, &b.method)));
    }
    merged
}

impl From<cdk_payment::BackendKind> for BackendKind {
    fn from(kind: cdk_payment::BackendKind) -> Self {
        match kind {
            cdk_payment::BackendKind::LightningNode => Self::LightningNode,
            cdk_payment::BackendKind::OnchainWallet => Self::OnchainWallet,
            cdk_payment::BackendKind::SparkWallet => Self::SparkWallet,
            cdk_payment::BackendKind::ArkWallet => Self::ArkWallet,
            cdk_payment::BackendKind::FiatProcessor => Self::FiatProcessor,
            cdk_payment::BackendKind::Other => Self::Other,
            _ => Self::Unspecified,
        }
    }
}

impl From<cdk_payment::BackendNetwork> for BackendNetwork {
    fn from(network: cdk_payment::BackendNetwork) -> Self {
        match network {
            cdk_payment::BackendNetwork::Mainnet => Self::Mainnet,
            cdk_payment::BackendNetwork::Testnet => Self::Testnet,
            cdk_payment::BackendNetwork::Testnet4 => Self::Testnet4,
            cdk_payment::BackendNetwork::Signet => Self::Signet,
            cdk_payment::BackendNetwork::Regtest => Self::Regtest,
            cdk_payment::BackendNetwork::Live => Self::Live,
            cdk_payment::BackendNetwork::Test => Self::Test,
            _ => Self::Unspecified,
        }
    }
}

impl From<MintMethodSettings> for crate::payment_method::UpdateMintMethodResponse {
    fn from(settings: MintMethodSettings) -> Self {
        let (options, bolt12_options) = match settings.options {
            Some(cdk::nuts::nut04::MintMethodOptions::Bolt11 { description }) => (
                Some(crate::payment_method::Bolt11MintMethodOptions { description }),
                None,
            ),
            Some(cdk::nuts::nut04::MintMethodOptions::Bolt12 { description }) => (
                Some(crate::payment_method::Bolt11MintMethodOptions { description }),
                Some(crate::payment_method::Bolt12MintMethodOptions { description }),
            ),
            _ => (None, None),
        };

        Self {
            unit: settings.unit.to_string(),
            method: settings.method.to_string(),
            min_amount: settings.min_amount.map(u64::from),
            max_amount: settings.max_amount.map(u64::from),
            options,
            method_name: settings.method_name,
            bolt12_options,
        }
    }
}

impl From<MeltMethodSettings> for crate::payment_method::UpdateMeltMethodResponse {
    fn from(settings: MeltMethodSettings) -> Self {
        let options = settings.options.map(|options| match options {
            cdk::nuts::nut05::MeltMethodOptions::Bolt11 { amountless } => {
                crate::payment_method::Bolt11MeltMethodOptions { amountless }
            }
        });

        Self {
            unit: settings.unit.to_string(),
            method: settings.method.to_string(),
            min_amount: settings.min_amount.map(u64::from),
            max_amount: settings.max_amount.map(u64::from),
            options,
            method_name: settings.method_name,
        }
    }
}

#[cfg(test)]
mod tests {
    use cdk_common::nut00::KnownMethod;
    use tonic::Code;

    use super::super::test_utils::{create_test_rpc_server, create_test_rpc_server_with_bolt12};
    use super::*;

    #[test]
    fn test_update_mint_method_response_maps_bolt12_description_options() {
        let settings = MintMethodSettings {
            method: PaymentMethod::Known(KnownMethod::Bolt12),
            unit: CurrencyUnit::Sat,
            method_name: Some("Bolt12".to_string()),
            min_amount: Some(Amount::from(1)),
            max_amount: Some(Amount::from(1_000)),
            options: Some(cdk::nuts::nut04::MintMethodOptions::Bolt12 { description: true }),
        };

        let response: crate::payment_method::UpdateMintMethodResponse = settings.into();

        assert_eq!(response.unit, "sat");
        assert_eq!(response.method, "bolt12");
        assert_eq!(response.min_amount, Some(1));
        assert_eq!(response.max_amount, Some(1_000));
        assert_eq!(
            response.options,
            Some(crate::payment_method::Bolt11MintMethodOptions { description: true })
        );
        assert_eq!(
            response.bolt12_options,
            Some(crate::payment_method::Bolt12MintMethodOptions { description: true })
        );
        assert_eq!(response.method_name.as_deref(), Some("Bolt12"));
    }

    fn mint_method_request(
        method: &str,
        min_amount: Option<u64>,
        max_amount: Option<u64>,
        options: Option<bool>,
        bolt12_options: Option<bool>,
    ) -> Request<crate::payment_method::UpdateMintMethodRequest> {
        Request::new(crate::payment_method::UpdateMintMethodRequest {
            unit: "sat".to_owned(),
            method: method.to_owned(),
            min_amount,
            max_amount,
            options: options
                .map(|description| crate::payment_method::Bolt11MintMethodOptions { description }),
            method_name: None,
            bolt12_options: bolt12_options
                .map(|description| crate::payment_method::Bolt12MintMethodOptions { description }),
        })
    }

    async fn stored_mint_settings(
        server: &MintRPCServer,
        method: KnownMethod,
    ) -> MintMethodSettings {
        server
            .mint
            .mint_info()
            .await
            .unwrap()
            .nuts
            .nut04
            .get_settings(&CurrencyUnit::Sat, &PaymentMethod::Known(method))
            .unwrap()
    }

    #[tokio::test]
    async fn test_payment_method_service_update_mint_method_keeps_omitted_settings() {
        let server = create_test_rpc_server().await;

        // Flip BOLT11 description from the backend's initial `true` to `false`
        // so the test proves the request options were actually applied.
        let response = PaymentMethodService::update_mint_method(
            &server,
            mint_method_request("bolt11", Some(1), Some(1_000), Some(false), None),
        )
        .await
        .unwrap()
        .into_inner();

        assert_eq!(response.unit, "sat");
        assert_eq!(response.method, "bolt11");
        assert_eq!(response.min_amount, Some(1));
        assert_eq!(response.max_amount, Some(1_000));
        assert_eq!(
            response.options,
            Some(crate::payment_method::Bolt11MintMethodOptions { description: false })
        );
        assert_eq!(response.bolt12_options, None);

        let response = PaymentMethodService::update_mint_method(
            &server,
            mint_method_request("bolt11", None, Some(5_000), None, None),
        )
        .await
        .unwrap()
        .into_inner();

        assert_eq!(response.min_amount, Some(1));
        assert_eq!(response.max_amount, Some(5_000));
        assert_eq!(
            response.options,
            Some(crate::payment_method::Bolt11MintMethodOptions { description: false })
        );
        assert_eq!(response.bolt12_options, None);

        let settings = stored_mint_settings(&server, KnownMethod::Bolt11).await;
        assert_eq!(settings.min_amount, Some(Amount::from(1)));
        assert_eq!(settings.max_amount, Some(Amount::from(5_000)));
        assert_eq!(
            settings.options,
            Some(cdk::nuts::nut04::MintMethodOptions::Bolt11 { description: false })
        );
    }

    #[tokio::test]
    async fn test_payment_method_service_update_bolt12_description_and_preserves_omitted() {
        let server = create_test_rpc_server_with_bolt12().await;

        // Disable BOLT12 description
        let response = PaymentMethodService::update_mint_method(
            &server,
            mint_method_request("bolt12", Some(10), Some(2_000), None, Some(false)),
        )
        .await
        .unwrap()
        .into_inner();

        assert_eq!(response.method, "bolt12");
        assert_eq!(
            response.bolt12_options,
            Some(crate::payment_method::Bolt12MintMethodOptions { description: false })
        );
        assert_eq!(
            response.options,
            Some(crate::payment_method::Bolt11MintMethodOptions { description: false })
        );
        assert_eq!(
            stored_mint_settings(&server, KnownMethod::Bolt12)
                .await
                .options,
            Some(cdk::nuts::nut04::MintMethodOptions::Bolt12 { description: false })
        );

        // Omitted bolt12_options preserves description: false
        let response = PaymentMethodService::update_mint_method(
            &server,
            mint_method_request("bolt12", None, Some(5_000), None, None),
        )
        .await
        .unwrap()
        .into_inner();

        assert_eq!(response.min_amount, Some(10));
        assert_eq!(response.max_amount, Some(5_000));
        assert_eq!(
            response.bolt12_options,
            Some(crate::payment_method::Bolt12MintMethodOptions { description: false })
        );

        // Re-enable BOLT12 description (case-insensitive method name)
        let response = PaymentMethodService::update_mint_method(
            &server,
            mint_method_request("BOLT12", None, None, None, Some(true)),
        )
        .await
        .unwrap()
        .into_inner();

        assert_eq!(
            response.bolt12_options,
            Some(crate::payment_method::Bolt12MintMethodOptions { description: true })
        );
        assert_eq!(
            stored_mint_settings(&server, KnownMethod::Bolt12)
                .await
                .options,
            Some(cdk::nuts::nut04::MintMethodOptions::Bolt12 { description: true })
        );
    }

    #[tokio::test]
    async fn test_payment_method_service_update_mint_method_rejects_unknown_pair() {
        let server = create_test_rpc_server().await;

        for bolt12_options in [None, Some(true)] {
            let error = PaymentMethodService::update_mint_method(
                &server,
                mint_method_request("bolt12", None, None, None, bolt12_options),
            )
            .await
            .expect_err("method without a payment processor should be rejected");

            // The message separates this from the options guard, which must not
            // fire on a request that carries no options.
            assert_eq!(error.code(), Code::InvalidArgument);
            assert_eq!(error.message(), "Unit payment method pair is not supported");
        }
    }

    #[tokio::test]
    async fn test_payment_method_service_rejects_options_on_non_bolt11_method() {
        let server = create_test_rpc_server_with_bolt12().await;

        let invalid_mint_cases = [
            (
                "onchain",
                Some(true),
                None,
                "Options can only be set on the bolt11 method",
            ),
            (
                "bolt12",
                Some(true),
                None,
                "Options can only be set on the bolt11 method",
            ),
            (
                "bolt11",
                None,
                Some(true),
                "Bolt12 options can only be set on the bolt12 method",
            ),
            (
                "onchain",
                None,
                Some(true),
                "Bolt12 options can only be set on the bolt12 method",
            ),
            (
                "bolt11",
                Some(true),
                Some(true),
                "Cannot set both options and bolt12_options",
            ),
            (
                "bolt12",
                Some(true),
                Some(true),
                "Cannot set both options and bolt12_options",
            ),
        ];

        for (method, options, bolt12_options, expected_message) in invalid_mint_cases {
            let error = PaymentMethodService::update_mint_method(
                &server,
                mint_method_request(method, None, None, options, bolt12_options),
            )
            .await
            .expect_err("invalid option combination should be rejected");

            assert_eq!(error.code(), Code::InvalidArgument);
            assert_eq!(error.message(), expected_message);
        }

        let error = PaymentMethodService::update_melt_method(
            &server,
            Request::new(crate::payment_method::UpdateMeltMethodRequest {
                unit: "sat".to_owned(),
                method: "onchain".to_owned(),
                min_amount: None,
                max_amount: None,
                options: Some(crate::payment_method::Bolt11MeltMethodOptions { amountless: true }),
                method_name: None,
            }),
        )
        .await
        .expect_err("bolt11 options on an onchain method should be rejected");

        assert_eq!(error.code(), Code::InvalidArgument);
        assert_eq!(
            error.message(),
            "Options can only be set on the bolt11 method"
        );
    }

    #[tokio::test]
    async fn test_payment_method_service_update_disabled_keeps_omitted_flag() {
        let server = create_test_rpc_server().await;

        let response = PaymentMethodService::update_disabled(
            &server,
            Request::new(crate::payment_method::UpdateDisabledRequest {
                mint_disabled: Some(true),
                melt_disabled: None,
            }),
        )
        .await
        .unwrap()
        .into_inner();

        assert!(response.mint_disabled);
        assert!(!response.melt_disabled);
        let info = server.mint.mint_info().await.unwrap();
        assert!(info.nuts.nut04.disabled);
        assert!(!info.nuts.nut05.disabled);

        let response = PaymentMethodService::update_disabled(
            &server,
            Request::new(crate::payment_method::UpdateDisabledRequest {
                mint_disabled: Some(false),
                melt_disabled: Some(true),
            }),
        )
        .await
        .unwrap()
        .into_inner();

        assert!(!response.mint_disabled);
        assert!(response.melt_disabled);
        let info = server.mint.mint_info().await.unwrap();
        assert!(!info.nuts.nut04.disabled);
        assert!(info.nuts.nut05.disabled);
    }

    #[tokio::test]
    async fn test_payment_method_service_update_disabled_with_no_flags_changes_nothing() {
        let server = create_test_rpc_server().await;

        // Set both flags first; on a fresh server every flag is already false
        PaymentMethodService::update_disabled(
            &server,
            Request::new(crate::payment_method::UpdateDisabledRequest {
                mint_disabled: Some(true),
                melt_disabled: Some(true),
            }),
        )
        .await
        .unwrap();

        let response = PaymentMethodService::update_disabled(
            &server,
            Request::new(crate::payment_method::UpdateDisabledRequest {
                mint_disabled: None,
                melt_disabled: None,
            }),
        )
        .await
        .unwrap()
        .into_inner();

        assert!(response.mint_disabled);
        assert!(response.melt_disabled);
        let info = server.mint.mint_info().await.unwrap();
        assert!(info.nuts.nut04.disabled);
        assert!(info.nuts.nut05.disabled);
    }

    #[tokio::test]
    async fn test_payment_method_service_list_payment_backends_reports_served_methods() {
        let server = create_test_rpc_server().await;

        let response = PaymentMethodService::list_payment_backends(
            &server,
            Request::new(crate::payment_method::ListPaymentBackendsRequest {}),
        )
        .await
        .unwrap()
        .into_inner();

        assert_eq!(
            response.backends,
            vec![crate::payment_method::PaymentBackend {
                serves: vec![crate::payment_method::ServedMethod {
                    unit: "sat".to_owned(),
                    method: "bolt11".to_owned(),
                }],
                ..Default::default()
            }]
        );
    }

    #[test]
    fn test_merge_backends_joins_entries_with_the_same_kind_and_id() {
        let node = BackendInfo {
            kind: Some(cdk_payment::BackendKind::LightningNode),
            id: Some("02aa".to_owned()),
            network: Some(cdk_payment::BackendNetwork::Regtest),
            ..Default::default()
        };
        let key = PaymentProcessorKey::new;
        let served = |unit: &str, method: &str| crate::payment_method::ServedMethod {
            unit: unit.to_owned(),
            method: method.to_owned(),
        };

        let backends = merge_backends(vec![
            build_payment_backend(
                BackendInfo::default(),
                vec![key(CurrencyUnit::Eur, PaymentMethod::BOLT11)],
            ),
            build_payment_backend(
                node.clone(),
                vec![
                    key(CurrencyUnit::Sat, PaymentMethod::BOLT11),
                    key(CurrencyUnit::Usd, PaymentMethod::BOLT11),
                ],
            ),
            build_payment_backend(node, vec![key(CurrencyUnit::Sat, PaymentMethod::BOLT12)]),
            build_payment_backend(
                BackendInfo::default(),
                vec![key(CurrencyUnit::Usd, PaymentMethod::BOLT12)],
            ),
        ]);

        assert_eq!(
            backends,
            vec![
                crate::payment_method::PaymentBackend {
                    serves: vec![served("eur", "bolt11")],
                    ..Default::default()
                },
                crate::payment_method::PaymentBackend {
                    serves: vec![
                        served("sat", "bolt11"),
                        served("sat", "bolt12"),
                        served("usd", "bolt11"),
                    ],
                    kind: BackendKind::LightningNode.into(),
                    id: Some("02aa".to_owned()),
                    network: BackendNetwork::Regtest.into(),
                    ..Default::default()
                },
                crate::payment_method::PaymentBackend {
                    serves: vec![served("usd", "bolt12")],
                    ..Default::default()
                },
            ]
        );
    }

    #[tokio::test]
    async fn test_payment_method_service_update_melt_method_keeps_omitted_settings() {
        let server = create_test_rpc_server().await;

        PaymentMethodService::update_melt_method(
            &server,
            Request::new(crate::payment_method::UpdateMeltMethodRequest {
                unit: "sat".to_owned(),
                method: "bolt11".to_owned(),
                min_amount: Some(2),
                max_amount: Some(2_000),
                options: Some(crate::payment_method::Bolt11MeltMethodOptions { amountless: true }),
                method_name: None,
            }),
        )
        .await
        .unwrap();

        let response = PaymentMethodService::update_melt_method(
            &server,
            Request::new(crate::payment_method::UpdateMeltMethodRequest {
                unit: "sat".to_owned(),
                method: "bolt11".to_owned(),
                min_amount: None,
                max_amount: None,
                options: None,
                method_name: Some("Lightning".to_owned()),
            }),
        )
        .await
        .unwrap()
        .into_inner();

        assert_eq!(response.min_amount, Some(2));
        assert_eq!(response.max_amount, Some(2_000));
        assert_eq!(
            response.options,
            Some(crate::payment_method::Bolt11MeltMethodOptions { amountless: true })
        );
        assert_eq!(response.method_name, Some("Lightning".to_owned()));
    }
}
