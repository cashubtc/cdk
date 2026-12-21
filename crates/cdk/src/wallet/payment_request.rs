//! Utilities for paying NUT-18 Payment Requests.
//!
//! This module prepares and broadcasts payments for Cashu NUT-18 payment requests using either
//! Nostr or HTTP transports when available. If no transport is present in the request, an error
//! is returned so callers can handle alternative delivery mechanisms explicitly.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use anyhow::Result;
use bitcoin::hashes::sha256::Hash as Sha256Hash;
use cdk_common::{Amount, PaymentRequest, PaymentRequestPayload, SupportedMethod, TransportType};
#[cfg(feature = "nostr")]
use futures::StreamExt;
#[cfg(feature = "nostr")]
use nostr::prelude::nip19::{Nip19, Nip19Profile};
#[cfg(all(feature = "nostr", test))]
use nostr::prelude::EventId;
#[cfg(all(feature = "nostr", target_arch = "wasm32"))]
use nostr::prelude::{Filter, Kind, UnwrappedGift};
#[cfg(feature = "nostr")]
use nostr::prelude::{
    FinalizeEvent, FromBech32, Keys, PrivateDirectMessageBuilder, PublicKey, RelayUrl, ToBech32,
};
#[cfg(all(feature = "nostr", target_arch = "wasm32"))]
use nostr_sdk::prelude::ClientNotification;
#[cfg(feature = "nostr")]
use nostr_sdk::prelude::{
    Client as NostrClient, RelayCapabilities, SendEventOutput, SignerAuthenticator,
};
use tracing::instrument;

use crate::error::Error;
use crate::mint_url::MintUrl;
use crate::nuts::nut05::MeltMethodSettings;
use crate::nuts::nut10::{Conditions, SpendingConditions};
use crate::nuts::nut11::SigFlag;
use crate::nuts::nut18::Nut10SecretRequest;
use crate::nuts::{CurrencyUnit, Nut10Secret, PaymentMethod, Transport};
#[cfg(feature = "nostr")]
use crate::wallet::ReceiveOptions;
use crate::wallet::{SendOptions, WalletRepository};
use crate::Wallet;

/// Optional limits that callers can check before confirming a prepared NUT-18
/// payment request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PayRequestOptions {
    /// Maximum receiver-selected method fee (`mf`) that may be paid.
    ///
    /// `None` accepts any method fee.
    pub max_method_fee: Option<Amount>,
    /// Maximum total wallet debit, including method and mint input fees.
    pub max_total_amount: Option<Amount>,
}

/// A prepared NUT-18 payment request with its exact fees frozen for review.
///
/// Call [`Self::confirm`] to send and deliver the payment, or [`Self::cancel`]
/// to release the proofs reserved during preparation.
#[must_use = "must be confirmed or canceled to release reserved proofs"]
pub struct PreparedPaymentRequest {
    wallet: Arc<Wallet>,
    payment_request: PaymentRequest,
    transport: Transport,
    operation_id: uuid::Uuid,
    requested_amount: Amount,
    method: Option<String>,
    method_fee: Amount,
    payment_amount: Amount,
    swap_fee: Amount,
    send_fee: Amount,
    input_fee: Amount,
    total_amount: Amount,
    send_options: SendOptions,
    proofs_to_swap: crate::nuts::Proofs,
    proofs_to_send: crate::nuts::Proofs,
}

impl std::fmt::Debug for PreparedPaymentRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedPaymentRequest")
            .field("operation_id", &self.operation_id)
            .field("mint_url", &self.wallet.mint_url)
            .field("requested_amount", &self.requested_amount)
            .field("method", &self.method)
            .field("method_fee", &self.method_fee)
            .field("swap_fee", &self.swap_fee)
            .field("send_fee", &self.send_fee)
            .field("input_fee", &self.input_fee)
            .field("total_amount", &self.total_amount)
            .finish_non_exhaustive()
    }
}

impl PreparedPaymentRequest {
    /// Operation ID of the reserved send.
    pub fn operation_id(&self) -> uuid::Uuid {
        self.operation_id
    }

    /// Mint selected for the payment.
    pub fn mint_url(&self) -> &MintUrl {
        &self.wallet.mint_url
    }

    /// Currency unit of the payment.
    pub fn unit(&self) -> &CurrencyUnit {
        &self.wallet.unit
    }

    /// Amount requested by the receiver, before the method fee.
    pub fn requested_amount(&self) -> Amount {
        self.requested_amount
    }

    /// Selected payment method, when the request restricts methods.
    pub fn method(&self) -> Option<&str> {
        self.method.as_deref()
    }

    /// Receiver-selected method fee (`mf`) that applies to this mint.
    pub fn method_fee(&self) -> Amount {
        self.method_fee
    }

    /// Requested amount plus the applicable method fee.
    pub fn payment_amount(&self) -> Amount {
        self.payment_amount
    }

    /// Mint input fee paid while swapping proofs into the required denominations.
    pub fn swap_fee(&self) -> Amount {
        self.swap_fee
    }

    /// Mint input fee added so the receiver obtains the full payment amount.
    pub fn send_fee(&self) -> Amount {
        self.send_fee
    }

    /// Total mint input fee for the payment.
    pub fn input_fee(&self) -> Amount {
        self.input_fee
    }

    /// Total amount deducted from the wallet.
    pub fn total_amount(&self) -> Amount {
        self.total_amount
    }

    /// Check this prepared payment against caller-provided fee limits.
    pub fn check_limits(&self, options: PayRequestOptions) -> Result<(), Error> {
        check_payment_request_limits(self.method_fee, self.total_amount, options)
    }

    /// Confirm and deliver the prepared payment.
    ///
    /// If token creation succeeds but transport delivery fails, this returns
    /// [`Error::PaymentRequestDeliveryFailed`]. The token remains a pending
    /// send: do not prepare the payment again. Use the error's operation ID
    /// with [`Wallet::get_pending_send_token`] to retrieve and redeliver the
    /// token, or with [`Wallet::revoke_send`] to reclaim it if it is
    /// reclaimable and has not already been claimed by the receiver.
    #[instrument(skip_all)]
    pub async fn confirm(self) -> Result<(), Error> {
        let operation_id = self.operation_id;
        let token = self
            .wallet
            .confirm_send(
                operation_id,
                self.payment_amount,
                self.send_options,
                self.proofs_to_swap,
                self.proofs_to_send,
                self.swap_fee,
                self.send_fee,
                None,
            )
            .await?;

        let delivery_result = self
            .wallet
            .deliver_payment_request(&self.payment_request, &self.transport, &token)
            .await;

        payment_request_delivery_result(operation_id, delivery_result)
    }

    /// Cancel the prepared payment and release its reserved proofs.
    #[instrument(skip_all)]
    pub async fn cancel(self) -> Result<(), Error> {
        self.wallet
            .cancel_send(self.operation_id, self.proofs_to_swap, self.proofs_to_send)
            .await
    }
}

fn payment_request_delivery_result(
    operation_id: uuid::Uuid,
    delivery_result: Result<(), Error>,
) -> Result<(), Error> {
    delivery_result.map_err(|source| Error::PaymentRequestDeliveryFailed {
        operation_id,
        source: Box::new(source),
    })
}

#[cfg(feature = "nostr")]
fn parse_nostr_payment_target(target: &str) -> Result<(PublicKey, Vec<RelayUrl>), Error> {
    match Nip19::from_bech32(target)
        .map_err(|e| Error::Custom(format!("Invalid Nostr target: {e}")))?
    {
        Nip19::Pubkey(public_key) => Ok((public_key, Vec::new())),
        Nip19::Profile(profile) => Ok((profile.public_key, profile.relays)),
        _ => Err(Error::Custom(
            "Nostr target must be an npub or nprofile".to_string(),
        )),
    }
}

#[cfg(feature = "nostr")]
fn ensure_nostr_delivery_succeeded(gift_wrap: &SendEventOutput) -> Result<(), Error> {
    if gift_wrap.success.is_empty() {
        let mut failed_relays = gift_wrap
            .failed
            .keys()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        failed_relays.sort();

        return Err(Error::NostrPublishFailed {
            event_id: gift_wrap.value.to_string(),
            failed_relays,
        });
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SelectedPaymentMethod {
    method: Option<String>,
    fee: Amount,
}

fn check_payment_request_limits(
    method_fee: Amount,
    total_amount: Amount,
    options: PayRequestOptions,
) -> Result<(), Error> {
    if options
        .max_method_fee
        .is_some_and(|max_fee| method_fee > max_fee)
        || options
            .max_total_amount
            .is_some_and(|max_amount| total_amount > max_amount)
    {
        return Err(Error::MaxFeeExceeded);
    }

    Ok(())
}

impl Wallet {
    /// Prepare a NUT-18 payment request and freeze its selected mint fees.
    ///
    /// The returned payment must be explicitly completed with
    /// [`PreparedPaymentRequest::confirm`] or released with
    /// [`PreparedPaymentRequest::cancel`].
    ///
    /// A request whose only transport is HTTP POST fails here when the
    /// wallet's mint connector cannot hand proofs to that target: no delivery
    /// support ([`Error::PaymentRequestDeliveryUnsupported`]), an unusable URL,
    /// or a transport that verifies no certificate
    /// ([`Error::UnverifiedTlsEndpoint`]). All three are knowable before any
    /// proofs are reserved, and finding out at confirm time would leave the
    /// payer with a pending send to revoke.
    #[instrument(skip_all)]
    pub async fn prepare_pay_request(
        self: &Arc<Self>,
        payment_request: PaymentRequest,
        custom_amount: Option<Amount>,
    ) -> Result<PreparedPaymentRequest, Error> {
        let unit = payment_request_unit(&payment_request)?;
        let requested_amount = match payment_request.amount {
            Some(amount) => amount,
            None => match custom_amount {
                Some(a) => a,
                None => return Err(Error::AmountUndefined),
            },
        };

        if unit != self.unit {
            return Err(Error::UnsupportedUnit);
        }

        if payment_request_mint_list_is_strict(&payment_request)
            && payment_request_uses_unlisted_mint(&payment_request, &self.mint_url)
        {
            return Err(Error::Custom(format!(
                "Mint {} is not accepted by this payment request. Accepted mints: {:?}",
                self.mint_url, payment_request.mints
            )));
        }

        let selected_method = wallet_payment_request_method(self, &payment_request, &unit)
            .await?
            .ok_or(Error::UnsupportedPaymentMethod)?;
        let method_fee = if payment_request_method_fee_applies(&payment_request, &self.mint_url) {
            selected_method.fee
        } else {
            Amount::ZERO
        };
        let payment_amount = requested_amount
            .checked_add(method_fee)
            .ok_or(Error::AmountOverflow)?;

        // The locking policy is settled before any proofs are reserved.
        // Filter active keysets by lock compatibility and mint leaf support
        // before ranking by fee so dual-family mints fall back cleanly when an
        // offered Nutroot leaf is not advertised.
        let (conditions, nutroot) = self.select_payment_request_lock(&payment_request).await?;

        // Prefer Nostr to avoid revealing the payer's IP address, then fall back
        // to HTTP POST when Nostr is unavailable in this build or request.
        let transport = payment_request_transport(&payment_request.transports)
            .cloned()
            .ok_or_else(|| {
                Error::Custom("No transport available in payment request".to_string())
            })?;

        ensure_wallet_can_deliver(self, &transport)?;

        let prepared_send = self
            .prepare_send(
                payment_amount,
                SendOptions {
                    conditions,
                    nutroot,
                    include_fee: true,
                    ..Default::default()
                },
            )
            .await?;

        let input_fee = match prepared_send
            .swap_fee()
            .checked_add(prepared_send.send_fee())
        {
            Some(input_fee) => input_fee,
            None => {
                prepared_send.cancel().await?;
                return Err(Error::AmountOverflow);
            }
        };
        let total_amount = match payment_amount.checked_add(input_fee) {
            Some(total_amount) => total_amount,
            None => {
                prepared_send.cancel().await?;
                return Err(Error::AmountOverflow);
            }
        };

        Ok(PreparedPaymentRequest {
            wallet: self.clone(),
            payment_request,
            transport,
            operation_id: prepared_send.operation_id(),
            requested_amount,
            method: selected_method.method,
            method_fee,
            payment_amount,
            swap_fee: prepared_send.swap_fee(),
            send_fee: prepared_send.send_fee(),
            input_fee,
            total_amount,
            send_options: prepared_send.options().clone(),
            proofs_to_swap: prepared_send.proofs_to_swap().clone(),
            proofs_to_send: prepared_send.proofs_to_send().clone(),
        })
    }

    #[instrument(skip_all)]
    async fn deliver_payment_request(
        &self,
        payment_request: &PaymentRequest,
        transport: &Transport,
        token: &crate::nuts::Token,
    ) -> Result<(), Error> {
        // We need the keysets information to properly convert from token proof to proof
        let proofs = self.token_proofs(token).await?;

        let payload = PaymentRequestPayload {
            id: payment_request.payment_id.clone(),
            memo: None,
            mint: self.mint_url.clone(),
            unit: self.unit.clone(),
            proofs,
        };

        match transport._type {
            TransportType::Nostr => {
                #[cfg(feature = "nostr")]
                {
                    let keys = Keys::generate();
                    let client = NostrClient::builder()
                        .authenticator(SignerAuthenticator::new(keys.clone()))
                        .build();
                    let (receiver, relays) = parse_nostr_payment_target(&transport.target)?;

                    let gift_wrap_event = PrivateDirectMessageBuilder::new(
                        receiver,
                        serde_json::to_string(&payload)
                            .map_err(|e| Error::Custom(format!("Serialize payload: {e}")))?,
                    )
                    .finalize(&keys)
                    .map_err(|e| Error::Custom(format!("Build Nostr gift wrap: {e}")))?;

                    for relay in relays.iter() {
                        client
                            .add_relay(relay)
                            .capabilities(RelayCapabilities::WRITE)
                            .await
                            .map_err(|e| Error::Custom(format!("Add relay {relay}: {e}")))?;
                    }

                    client.connect().await;

                    let gift_wrap = client
                        .send_event(&gift_wrap_event)
                        .broadcast()
                        .await
                        .map_err(|e| Error::Custom(format!("Publish Nostr event: {e}")))?;

                    if !gift_wrap.failed.is_empty() {
                        tracing::warn!(
                            "Could not publish to {}",
                            gift_wrap
                                .failed
                                .keys()
                                .map(|relay| relay.to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                    }

                    ensure_nostr_delivery_succeeded(&gift_wrap)?;

                    tracing::info!(
                        "Published event {} successfully to {}",
                        gift_wrap.value,
                        gift_wrap
                            .success
                            .keys()
                            .map(|s| s.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    );

                    Ok(())
                }
                #[cfg(not(feature = "nostr"))]
                Err(Error::Custom(
                    "Nostr is not enabled in this build".to_string(),
                ))
            }

            TransportType::HttpPost => {
                self.client
                    .post_payment_request_payload(&transport.target, &payload)
                    .await?;

                tracing::info!("Successfully posted payment");
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    #[cfg(feature = "nostr")]
    #[test]
    fn parse_nostr_payment_target_accepts_npub_and_nprofile() {
        let public_key = Keys::generate().public_key();
        let relay = RelayUrl::parse("wss://relay.example.com").expect("valid relay URL");
        let npub = public_key.to_bech32().expect("npub");
        let nprofile = Nip19Profile::new(public_key, [relay.clone()])
            .to_bech32()
            .expect("nprofile");

        assert_eq!(
            parse_nostr_payment_target(&npub).expect("parse npub"),
            (public_key, vec![])
        );
        assert_eq!(
            parse_nostr_payment_target(&nprofile).expect("parse nprofile"),
            (public_key, vec![relay])
        );
    }

    #[cfg(feature = "nostr")]
    #[tokio::test]
    async fn create_request_preserves_public_destination_and_id() {
        let public_key = Keys::generate().public_key();
        let params = CreateRequestParams {
            payment_id: Some("wallet-request-id".to_string()),
            nostr_pubkey: Some(public_key.to_bech32().expect("npub")),
            nostr_relays: Some(vec!["wss://relay.example.com".to_string()]),
            transport: "nostr".to_string(),
            ..Default::default()
        };
        let (request, wait) = test_repository()
            .await
            .create_request(params)
            .await
            .expect("request");
        assert!(wait.is_none());
        let decoded = PaymentRequest::from_str(&request.to_string()).expect("decode");
        assert_eq!(decoded.payment_id.as_deref(), Some("wallet-request-id"));
        let profile = Nip19Profile::from_bech32(&decoded.transports[0].target).expect("nprofile");
        assert_eq!(profile.public_key, public_key);
        assert_eq!(
            profile.relays,
            vec![RelayUrl::parse("wss://relay.example.com").expect("relay")]
        );
    }

    #[tokio::test]
    async fn create_request_preserves_id_without_nostr_transport() {
        let params = CreateRequestParams {
            payment_id: Some("custom-id".to_string()),
            ..Default::default()
        };
        let result = test_repository()
            .await
            .create_request(params)
            .await
            .expect("request");
        #[cfg(feature = "nostr")]
        let request = result.0;
        #[cfg(not(feature = "nostr"))]
        let request = result;
        assert_eq!(request.payment_id.as_deref(), Some("custom-id"));
        assert!(request.amount.is_none());
        assert!(request.transports.is_empty());
    }

    async fn test_repository() -> WalletRepository {
        use cdk_common::database::{Error as DatabaseError, WalletDatabase};

        let localstore: Arc<dyn WalletDatabase<DatabaseError> + Send + Sync> = Arc::new(
            cdk_sqlite::wallet::memory::empty()
                .await
                .expect("in-memory database"),
        );

        crate::wallet::WalletRepositoryBuilder::new()
            .localstore(localstore)
            .seed([0u8; 64])
            .build()
            .await
            .expect("repository")
    }

    /// A nutroot option its payers must refuse is refused at creation.
    #[tokio::test]
    async fn create_request_rejects_an_invalid_nutroot_option() {
        use crate::nuts::nut10::nutroot::internal_key::nums_h;
        use crate::nuts::nut18::NutrootOption;

        let repository = test_repository().await;
        let params = |nutroot| CreateRequestParams {
            transport: "none".to_string(),
            unit: "sat".to_string(),
            nutroot: Some(nutroot),
            ..Default::default()
        };
        // Script-only with no leaf to spend.
        assert!(repository
            .create_request(params(NutrootOption {
                k: nums_h(),
                l: None,
                b: None,
            }))
            .await
            .is_err());
        // A blind-me key that is in no leaf.
        let key = crate::nuts::SecretKey::generate().public_key();
        assert!(repository
            .create_request(params(NutrootOption {
                k: key,
                l: None,
                b: Some(vec![key]),
            }))
            .await
            .is_err());
        repository
            .create_request(params(NutrootOption {
                k: key,
                l: None,
                b: None,
            }))
            .await
            .expect("a valid nutroot option");
    }

    #[tokio::test]
    async fn create_request_rejects_invalid_parameters() {
        let repository = test_repository().await;
        let pubkey = crate::nuts::SecretKey::generate().public_key().to_hex();
        let cases = [
            CreateRequestParams {
                transport: "invalid".to_string(),
                ..Default::default()
            },
            CreateRequestParams {
                transport: "http".to_string(),
                ..Default::default()
            },
            CreateRequestParams {
                mints: Some(vec!["not a URL".to_string()]),
                ..Default::default()
            },
            CreateRequestParams {
                pubkeys: Some(vec!["invalid".to_string()]),
                ..Default::default()
            },
            CreateRequestParams {
                pubkeys: Some(vec![]),
                ..Default::default()
            },
            CreateRequestParams {
                pubkeys: Some(vec![pubkey.clone()]),
                num_sigs: 0,
                ..Default::default()
            },
            CreateRequestParams {
                pubkeys: Some(vec![pubkey.clone()]),
                num_sigs: 2,
                ..Default::default()
            },
            CreateRequestParams {
                pubkeys: Some(vec![pubkey.clone(), pubkey]),
                num_sigs: 2,
                ..Default::default()
            },
            CreateRequestParams {
                hash: Some("invalid".to_string()),
                ..Default::default()
            },
            CreateRequestParams {
                preimage: Some("invalid".to_string()),
                ..Default::default()
            },
            CreateRequestParams {
                hash: Some("ab".repeat(32)),
                preimage: Some("00".repeat(32)),
                ..Default::default()
            },
        ];
        for (index, params) in cases.into_iter().enumerate() {
            assert!(
                repository.create_request(params).await.is_err(),
                "invalid case {index} was accepted"
            );
        }
    }

    #[cfg(feature = "nostr")]
    #[tokio::test]
    async fn create_request_rejects_invalid_nostr_parameters() {
        let repository = test_repository().await;
        let pubkey = Keys::generate().public_key().to_hex();
        let cases = [
            CreateRequestParams {
                transport: "nostr".to_string(),
                ..Default::default()
            },
            CreateRequestParams {
                transport: "nostr".to_string(),
                nostr_relays: Some(vec!["invalid".to_string()]),
                ..Default::default()
            },
            CreateRequestParams {
                transport: "nostr".to_string(),
                nostr_relays: Some(vec!["wss://relay.example.com".to_string()]),
                nostr_pubkey: Some("invalid".to_string()),
                ..Default::default()
            },
            CreateRequestParams {
                nostr_pubkey: Some(pubkey),
                ..Default::default()
            },
        ];
        for (index, params) in cases.into_iter().enumerate() {
            assert!(
                repository.create_request(params).await.is_err(),
                "invalid Nostr case {index} was accepted"
            );
        }
    }

    /// A request advertising the same key twice would build a lock the payer
    /// cannot satisfy, so it has to fail on the requester's side. Mirrors what
    /// `create_request` does with the parsed conditions.
    #[tokio::test]
    async fn get_pr_spending_conditions_rejects_duplicate_pubkey() {
        let pubkey = crate::nuts::SecretKey::generate().public_key().to_hex();
        let params = CreateRequestParams {
            pubkeys: Some(vec![pubkey.clone(), pubkey]),
            ..Default::default()
        };

        let conditions = test_repository()
            .await
            .get_pr_spending_conditions(&params)
            .expect("params should parse")
            .expect("conditions should be present");

        let err = Error::from(
            Nut10SecretRequest::try_from(conditions)
                .expect_err("duplicate pubkey should be rejected"),
        );

        assert!(
            matches!(
                err,
                Error::NUT11(crate::nuts::nut11::Error::DuplicatePubkey)
            ),
            "Expected DuplicatePubkey, got: {err:?}"
        );
    }

    #[test]
    fn create_request_params_default_is_strict_by_default() {
        let params = CreateRequestParams::default();

        assert_eq!(params.unit, "sat");
        assert_eq!(params.num_sigs, 1);
        assert_eq!(params.transport, "none");
        assert!(params.amount.is_none());
        assert!(params.mint_preferred.is_none());
        assert!(params.supported_methods.is_empty());
    }

    #[allow(clippy::use_debug)]
    #[test]
    fn create_request_params_debug_redacts_preimage() {
        let preimage = "known-request-preimage";
        let params = CreateRequestParams {
            amount: Some(42),
            preimage: Some(preimage.to_string()),
            transport: "nostr".to_string(),
            ..Default::default()
        };

        let debug = format!("{params:?}");

        assert!(!debug.contains(preimage));
        assert!(debug.contains("amount: Some(42)"));
        assert!(debug.contains("unit: \"sat\""));
        assert!(debug.contains("preimage: Some(\"[REDACTED]\")"));
        assert!(debug.contains("transport: \"nostr\""));
    }

    #[test]
    fn create_request_rejects_invalid_mint_urls() {
        let result = parse_payment_request_mints(Some(&["not a URL".to_string()]));

        assert!(result.is_err());
    }

    #[cfg(feature = "nostr")]
    #[tokio::test]
    async fn create_request_exposes_supported_method_fees() {
        let params = CreateRequestParams {
            amount: Some(100),
            supported_methods: vec![SupportedMethod::with_fee("bolt11", 5)],
            ..Default::default()
        };

        let (request, wait_info) = test_repository()
            .await
            .create_request(params)
            .await
            .expect("create request");

        assert_eq!(
            request.supported_methods,
            vec![SupportedMethod::with_fee("bolt11", 5)]
        );
        assert!(wait_info.is_none());
    }

    #[cfg(not(feature = "nostr"))]
    #[tokio::test]
    async fn create_request_exposes_supported_method_fees() {
        let params = CreateRequestParams {
            amount: Some(100),
            supported_methods: vec![SupportedMethod::with_fee("bolt11", 5)],
            ..Default::default()
        };

        let request = test_repository()
            .await
            .create_request(params)
            .await
            .expect("create request");

        assert_eq!(
            request.supported_methods,
            vec![SupportedMethod::with_fee("bolt11", 5)]
        );
    }

    #[test]
    fn payment_request_rejects_missing_unit_with_amount() {
        let payment_request = payment_request(None, Some(Amount::from(1)), vec![]);

        assert!(matches!(
            payment_request_unit(&payment_request),
            Err(Error::InvalidPaymentRequest)
        ));
    }

    #[test]
    fn payment_request_rejects_missing_unit_with_supported_methods() {
        let payment_request = payment_request(
            None,
            None,
            vec![SupportedMethod::new(PaymentMethod::BOLT11.to_string())],
        );

        assert!(matches!(
            payment_request_unit(&payment_request),
            Err(Error::InvalidPaymentRequest)
        ));
    }

    #[test]
    fn legacy_amountless_request_without_unit_defaults_to_sats() {
        let payment_request = payment_request(None, None, vec![]);

        assert_eq!(
            payment_request_unit(&payment_request).expect("legacy unit"),
            CurrencyUnit::Sat
        );
    }

    #[test]
    fn strict_mint_policy_only_accepts_listed_mints() {
        let listed_mint = MintUrl::from_str("https://listed.example.com").expect("valid URL");
        let unlisted_mint = MintUrl::from_str("https://unlisted.example.com").expect("valid URL");
        let mints = vec![listed_mint.clone()];

        assert!(payment_request_mint_policy_accepts_mint(
            &mints,
            None,
            &listed_mint
        ));
        assert!(!payment_request_mint_policy_accepts_mint(
            &mints,
            None,
            &unlisted_mint
        ));
        assert!(!payment_request_mint_policy_accepts_mint(
            &mints,
            Some(false),
            &unlisted_mint
        ));
    }

    #[test]
    fn preferred_or_empty_mint_policy_accepts_unlisted_mints() {
        let listed_mint = MintUrl::from_str("https://listed.example.com").expect("valid URL");
        let unlisted_mint = MintUrl::from_str("https://unlisted.example.com").expect("valid URL");
        let mints = vec![listed_mint];

        assert!(payment_request_mint_policy_accepts_mint(
            &mints,
            Some(true),
            &unlisted_mint
        ));
        assert!(payment_request_mint_policy_accepts_mint(
            &[],
            None,
            &unlisted_mint
        ));
    }

    #[test]
    fn method_fee_defaults_to_zero_when_request_has_no_method_restriction() {
        let fee = payment_request_method_fee_from_melt_methods(&[], &[], false, &CurrencyUnit::Sat)
            .expect("fee")
            .map(|selection| selection.fee);

        assert_eq!(fee, Some(Amount::ZERO));
    }

    #[test]
    fn method_fee_uses_lowest_supported_melt_method_fee() {
        let supported_methods = vec![
            SupportedMethod {
                method: PaymentMethod::BOLT11.to_string(),
                fee: Some(Amount::from(4)),
            },
            SupportedMethod {
                method: PaymentMethod::BOLT12.to_string(),
                fee: Some(Amount::from(2)),
            },
        ];
        let melt_methods = vec![
            melt_method(PaymentMethod::BOLT11, CurrencyUnit::Sat),
            melt_method(PaymentMethod::BOLT12, CurrencyUnit::Sat),
        ];

        let fee = payment_request_method_fee_from_melt_methods(
            &supported_methods,
            &melt_methods,
            false,
            &CurrencyUnit::Sat,
        )
        .expect("fee")
        .map(|selection| selection.fee);

        assert_eq!(fee, Some(Amount::from(2)));
    }

    #[test]
    fn method_fee_ignores_melt_methods_for_other_units() {
        let supported_methods = vec![SupportedMethod {
            method: PaymentMethod::BOLT11.to_string(),
            fee: Some(Amount::from(4)),
        }];
        let melt_methods = vec![melt_method(PaymentMethod::BOLT11, CurrencyUnit::Usd)];

        let fee = payment_request_method_fee_from_melt_methods(
            &supported_methods,
            &melt_methods,
            false,
            &CurrencyUnit::Sat,
        )
        .expect("fee")
        .map(|selection| selection.fee);

        assert_eq!(fee, None);
    }

    #[test]
    fn method_fee_requires_matching_melt_method() {
        let supported_methods = vec![SupportedMethod {
            method: PaymentMethod::BOLT11.to_string(),
            fee: Some(Amount::from(4)),
        }];
        let melt_methods = vec![melt_method(PaymentMethod::BOLT12, CurrencyUnit::Sat)];

        let fee = payment_request_method_fee_from_melt_methods(
            &supported_methods,
            &melt_methods,
            false,
            &CurrencyUnit::Sat,
        )
        .expect("fee")
        .map(|selection| selection.fee);

        assert_eq!(fee, None);
    }

    #[test]
    fn method_fee_rejects_methods_when_melting_is_disabled() {
        let supported_methods = vec![SupportedMethod {
            method: PaymentMethod::BOLT11.to_string(),
            fee: Some(Amount::from(4)),
        }];
        let melt_methods = vec![melt_method(PaymentMethod::BOLT11, CurrencyUnit::Sat)];

        let fee = payment_request_method_fee_from_melt_methods(
            &supported_methods,
            &melt_methods,
            true,
            &CurrencyUnit::Sat,
        )
        .expect("fee")
        .map(|selection| selection.fee);

        assert_eq!(fee, None);
    }

    #[test]
    fn method_fee_selection_includes_the_selected_method() {
        let supported_methods = vec![
            SupportedMethod::with_fee(PaymentMethod::BOLT11.to_string(), Amount::from(5)),
            SupportedMethod::with_fee(PaymentMethod::BOLT12.to_string(), Amount::from(2)),
        ];
        let melt_methods = vec![
            melt_method(PaymentMethod::BOLT11, CurrencyUnit::Sat),
            melt_method(PaymentMethod::BOLT12, CurrencyUnit::Sat),
        ];

        let selected = payment_request_method_fee_from_melt_methods(
            &supported_methods,
            &melt_methods,
            false,
            &CurrencyUnit::Sat,
        )
        .expect("method selection")
        .expect("supported method");

        assert_eq!(selected.method.as_deref(), Some("bolt12"));
        assert_eq!(selected.fee, Amount::from(2));
    }

    #[test]
    fn default_limits_allow_reviewed_fees() {
        let result = check_payment_request_limits(
            Amount::from(1),
            Amount::from(101),
            PayRequestOptions::default(),
        );

        assert!(result.is_ok());
    }

    #[test]
    fn explicit_limits_accept_fees_at_the_boundary() {
        let result = check_payment_request_limits(
            Amount::from(500),
            Amount::from(602),
            PayRequestOptions {
                max_method_fee: Some(Amount::from(500)),
                max_total_amount: Some(Amount::from(602)),
            },
        );

        assert!(result.is_ok());
    }

    #[test]
    fn total_amount_limit_includes_method_and_input_fees() {
        let result = check_payment_request_limits(
            Amount::from(500),
            Amount::from(602),
            PayRequestOptions {
                max_method_fee: Some(Amount::from(500)),
                max_total_amount: Some(Amount::from(601)),
            },
        );

        assert!(matches!(result, Err(Error::MaxFeeExceeded)));
    }

    #[test]
    fn delivery_failure_error_preserves_the_pending_send_operation_id() {
        let operation_id = uuid::Uuid::new_v4();
        let error = payment_request_delivery_result(
            operation_id,
            Err(Error::Custom("transport failed".to_string())),
        )
        .expect_err("delivery failure");

        match error {
            Error::PaymentRequestDeliveryFailed {
                operation_id: failed_operation_id,
                source,
            } => {
                assert_eq!(failed_operation_id, operation_id);
                assert_eq!(source.to_string(), "`transport failed`");
            }
            error => panic!("unexpected error: {error}"),
        }
    }

    #[cfg(feature = "nostr")]
    #[test]
    fn nostr_delivery_fails_when_all_relays_fail() {
        let relay = RelayUrl::parse("wss://relay.example.com").expect("valid relay URL");
        let gift_wrap = SendEventOutput {
            value: EventId::from_byte_array([0; 32]),
            success: Default::default(),
            failed: [(relay, "relay rejected event".to_string())]
                .into_iter()
                .collect(),
        };

        let error = ensure_nostr_delivery_succeeded(&gift_wrap).expect_err("delivery failure");

        match error {
            Error::NostrPublishFailed {
                event_id,
                failed_relays,
            } => {
                assert_eq!(event_id, EventId::from_byte_array([0; 32]).to_string());
                assert_eq!(failed_relays, vec!["wss://relay.example.com".to_string()]);
            }
            error => panic!("unexpected error: {error}"),
        }
    }

    #[test]
    fn method_fee_only_applies_to_nonpreferred_mints() {
        let listed = MintUrl::from_str("https://listed.example.com").expect("valid URL");
        let unlisted = MintUrl::from_str("https://unlisted.example.com").expect("valid URL");
        let mut request = payment_request(Some(CurrencyUnit::Sat), Some(Amount::from(1)), vec![]);

        assert!(payment_request_method_fee_applies(&request, &listed));

        request.mints.push(listed.clone());
        assert!(!payment_request_method_fee_applies(&request, &listed));
        assert!(payment_request_method_fee_applies(&request, &unlisted));
    }

    #[test]
    fn payment_request_prefers_nostr_transport_for_privacy() {
        let http = Transport {
            _type: TransportType::HttpPost,
            target: "https://receiver.example.com".to_string(),
            tags: vec![],
        };
        let nostr = Transport {
            _type: TransportType::Nostr,
            target: "nprofile1example".to_string(),
            tags: vec![vec!["n".to_string(), "17".to_string()]],
        };

        #[cfg(feature = "nostr")]
        {
            assert_eq!(
                payment_request_transport(&[http.clone(), nostr.clone()]),
                Some(&nostr)
            );
            assert_eq!(
                payment_request_transport(&[nostr.clone(), http.clone()]),
                Some(&nostr)
            );
        }
        #[cfg(not(feature = "nostr"))]
        {
            assert_eq!(
                payment_request_transport(&[http.clone(), nostr.clone()]),
                Some(&http)
            );
            assert_eq!(
                payment_request_transport(&[nostr, http.clone()]),
                Some(&http)
            );
        }
    }

    #[tokio::test]
    async fn prepared_payment_exposes_exact_fee_breakdown_and_cancel_releases_proofs() {
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, test_keyset_id, test_mint_url,
            test_proof_info, MockMintConnector, PaymentRequestDeliverability,
        };

        let db = create_test_db().await;
        db.update_proofs(
            vec![test_proof_info(test_keyset_id(), 1024, test_mint_url())],
            vec![],
        )
        .await
        .expect("store proof");
        let mock = MockMintConnector::new();
        mock.set_payment_request_deliverability(PaymentRequestDeliverability::Deliverable);
        let wallet = Arc::new(create_test_wallet_with_mock(db, Arc::new(mock)).await);
        let request = payment_request_with_http_transport(Amount::from(100), Amount::from(500));

        let prepared = wallet
            .prepare_pay_request(request, None)
            .await
            .expect("prepare payment request");

        assert_eq!(prepared.requested_amount(), Amount::from(100));
        assert_eq!(prepared.method(), Some("bolt11"));
        assert_eq!(prepared.method_fee(), Amount::from(500));
        assert_eq!(prepared.payment_amount(), Amount::from(600));
        assert_eq!(
            prepared.total_amount(),
            prepared.payment_amount() + prepared.input_fee()
        );
        assert!(prepared.input_fee() > Amount::ZERO);
        assert!(wallet.total_reserved_balance().await.expect("balance") > Amount::ZERO);

        prepared.cancel().await.expect("cancel prepared payment");

        assert_eq!(
            wallet.total_reserved_balance().await.expect("balance"),
            Amount::ZERO
        );
        assert_eq!(
            wallet.total_balance().await.expect("balance"),
            Amount::from(1024)
        );
    }

    /// Delivery capability is knowable before the send starts, so an HTTP-only
    /// request must be refused while the payer's proofs are still spendable.
    /// Learning at confirm time would leave a pending send to revoke.
    #[tokio::test]
    async fn prepare_pay_request_rejects_http_only_request_without_connector_delivery() {
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, test_keyset_id, test_mint_url,
            test_proof_info, MockMintConnector,
        };

        let db = create_test_db().await;
        db.update_proofs(
            vec![test_proof_info(test_keyset_id(), 1024, test_mint_url())],
            vec![],
        )
        .await
        .expect("store proof");
        let wallet =
            Arc::new(create_test_wallet_with_mock(db, Arc::new(MockMintConnector::new())).await);
        let request = payment_request_with_http_transport(Amount::from(100), Amount::from(500));

        let error = wallet
            .prepare_pay_request(request, None)
            .await
            .expect_err("prepare should refuse an undeliverable transport");

        assert!(
            matches!(error, Error::PaymentRequestDeliveryUnsupported),
            "unexpected error: {error:?}"
        );
        assert_eq!(
            wallet.total_reserved_balance().await.expect("balance"),
            Amount::ZERO
        );
        assert_eq!(
            wallet.total_balance().await.expect("balance"),
            Amount::from(1024)
        );
        assert!(wallet
            .get_pending_sends()
            .await
            .expect("pending sends")
            .is_empty());
    }

    /// A transport that verifies no certificate refuses an https receiver, and
    /// it knows that before the swap. Discovering it during delivery would cost
    /// the payer the input fee for a payment that can never go through.
    #[tokio::test]
    async fn prepare_pay_request_rejects_http_only_request_over_unverified_tls() {
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, test_keyset_id, test_mint_url,
            test_proof_info, MockMintConnector, PaymentRequestDeliverability,
        };

        let db = create_test_db().await;
        db.update_proofs(
            vec![test_proof_info(test_keyset_id(), 1024, test_mint_url())],
            vec![],
        )
        .await
        .expect("store proof");
        let mock = MockMintConnector::new();
        mock.set_payment_request_deliverability(PaymentRequestDeliverability::UnverifiedTls);
        let wallet = Arc::new(create_test_wallet_with_mock(db, Arc::new(mock)).await);
        let request = payment_request_with_http_transport(Amount::from(100), Amount::from(500));

        let error = wallet
            .prepare_pay_request(request, None)
            .await
            .expect_err("prepare should refuse an unverified receiver");

        assert!(
            matches!(error, Error::UnverifiedTlsEndpoint { ref host } if host == "receiver.example.com"),
            "unexpected error: {error:?}"
        );
        assert_eq!(
            wallet.total_reserved_balance().await.expect("balance"),
            Amount::ZERO
        );
        assert_eq!(
            wallet.total_balance().await.expect("balance"),
            Amount::from(1024)
        );
        assert!(wallet
            .get_pending_sends()
            .await
            .expect("pending sends")
            .is_empty());
    }

    #[tokio::test]
    async fn prepare_pay_request_accepts_http_transport_when_connector_delivers() {
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, test_keyset_id, test_mint_url,
            test_proof_info, MockMintConnector, PaymentRequestDeliverability,
        };

        let db = create_test_db().await;
        db.update_proofs(
            vec![test_proof_info(test_keyset_id(), 1024, test_mint_url())],
            vec![],
        )
        .await
        .expect("store proof");
        let mock = MockMintConnector::new();
        mock.set_payment_request_deliverability(PaymentRequestDeliverability::Deliverable);
        let wallet = Arc::new(create_test_wallet_with_mock(db, Arc::new(mock)).await);
        let request = payment_request_with_http_transport(Amount::from(100), Amount::from(500));

        let prepared = wallet
            .prepare_pay_request(request, None)
            .await
            .expect("prepare payment request");

        assert_eq!(prepared.payment_amount(), Amount::from(600));

        prepared.cancel().await.expect("cancel prepared payment");

        assert_eq!(
            wallet.total_reserved_balance().await.expect("balance"),
            Amount::ZERO
        );
    }

    /// The connector's transport carries proxy and Tor settings, so a connector
    /// without delivery support must fail rather than reach the network
    /// directly. The target is unroutable: a reintroduced direct-network
    /// fallback would surface as `Error::HttpError` instead.
    #[tokio::test]
    async fn deliver_payment_request_http_requires_connector_support() {
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, test_keyset, test_mint_url, test_proof,
            MockMintConnector,
        };

        let keyset = test_keyset();
        let keyset_id = keyset.id;
        let db = create_test_db().await;
        let mint_url = test_mint_url();
        db.add_mint(mint_url.clone(), None)
            .await
            .expect("mint should be stored");

        let mock = MockMintConnector::new();
        mock.set_mint_keys_response(Ok(vec![keyset]));
        let wallet = Arc::new(create_test_wallet_with_mock(db, Arc::new(mock)).await);

        let token = crate::nuts::Token::new(
            mint_url,
            vec![test_proof(keyset_id, 1)],
            None,
            CurrencyUnit::Sat,
        );
        let transport = Transport {
            _type: TransportType::HttpPost,
            target: "http://127.0.0.1:1/pay".to_string(),
            tags: vec![],
        };

        let error = wallet
            .deliver_payment_request(
                &payment_request(Some(CurrencyUnit::Sat), Some(Amount::from(1)), vec![]),
                &transport,
                &token,
            )
            .await
            .expect_err("delivery should fail");

        assert!(
            matches!(error, Error::PaymentRequestDeliveryUnsupported),
            "unexpected error: {error:?}"
        );
    }

    /// NUT-18: each proof follows the option for its keyset. Every
    /// combination of `nut10` and `nutroot` on both keyset families.
    #[test]
    fn payment_request_lock_follows_the_keyset_family() {
        use crate::nuts::nut18::NutrootOption;
        use crate::nuts::{Kind, SecretKey};

        let pubkey = SecretKey::generate().public_key();
        let nut10 = Nut10SecretRequest::new(Kind::P2PK, pubkey.to_hex(), None::<Vec<Vec<String>>>);
        let nutroot = NutrootOption {
            k: SecretKey::generate().public_key(),
            l: None,
            b: None,
        };
        let request = |nut10: Option<Nut10SecretRequest>, nutroot: Option<NutrootOption>| {
            let mut request =
                payment_request(Some(CurrencyUnit::Sat), Some(Amount::from(1)), vec![]);
            request.nut10 = nut10;
            request.nutroot = nutroot;
            request
        };

        for v3 in [false, true] {
            // Neither option: bearer proofs from any keyset.
            let (conditions, lock) = payment_request_lock(&request(None, None), v3).unwrap();
            assert!(conditions.is_none() && lock.is_none());
        }

        // Pre-v3 keyset: the nut10 option locks, a nutroot-only request is
        // refused.
        let (conditions, lock) =
            payment_request_lock(&request(Some(nut10.clone()), None), false).unwrap();
        assert!(
            matches!(conditions, Some(SpendingConditions::P2PKConditions { data, .. }) if data == pubkey)
        );
        assert!(lock.is_none());
        let (conditions, lock) =
            payment_request_lock(&request(Some(nut10.clone()), Some(nutroot.clone())), false)
                .unwrap();
        assert!(conditions.is_some() && lock.is_none());
        assert!(matches!(
            payment_request_lock(&request(None, Some(nutroot.clone())), false),
            Err(Error::NutrootRequiresV3Keyset)
        ));

        // v3 keyset: the nutroot option locks, a nut10-only request is
        // refused.
        let (conditions, lock) =
            payment_request_lock(&request(None, Some(nutroot.clone())), true).unwrap();
        assert!(conditions.is_none());
        assert_eq!(lock.as_ref(), Some(&nutroot));
        let (conditions, lock) =
            payment_request_lock(&request(Some(nut10.clone()), Some(nutroot.clone())), true)
                .unwrap();
        assert!(conditions.is_none());
        assert_eq!(lock.as_ref(), Some(&nutroot));
        assert!(payment_request_lock(&request(Some(nut10), None), true).is_err());

        // An invalid nutroot option is refused before paying.
        let invalid = NutrootOption {
            b: Some(vec![SecretKey::generate().public_key()]),
            ..nutroot
        };
        assert!(matches!(
            payment_request_lock(&request(None, Some(invalid)), true),
            Err(Error::NUT18(
                crate::nuts::nut18::Error::NutrootBlindKeyNotInTree
            ))
        ));
    }

    fn payment_request(
        unit: Option<CurrencyUnit>,
        amount: Option<Amount>,
        supported_methods: Vec<SupportedMethod>,
    ) -> PaymentRequest {
        PaymentRequest {
            payment_id: None,
            amount,
            unit,
            single_use: None,
            mints: vec![],
            mint_preferred: None,
            supported_methods,
            description: None,
            transports: vec![],
            nut10: None,
            nutroot: None,
        }
    }

    fn payment_request_with_http_transport(amount: Amount, method_fee: Amount) -> PaymentRequest {
        PaymentRequest {
            payment_id: None,
            amount: Some(amount),
            unit: Some(CurrencyUnit::Sat),
            single_use: None,
            mints: vec![],
            mint_preferred: None,
            supported_methods: vec![SupportedMethod::with_fee(
                PaymentMethod::BOLT11.to_string(),
                method_fee,
            )],
            description: None,
            transports: vec![Transport {
                _type: TransportType::HttpPost,
                target: "https://receiver.example.com".to_string(),
                tags: vec![],
            }],
            nut10: None,
            nutroot: None,
        }
    }

    /// Delivery rides the selected wallet's connector, so the richest accepted
    /// mint is not automatically payable. Ranking on balance alone would hand
    /// back a wallet that can never reach the receiver while a funded sibling
    /// can.
    #[tokio::test]
    async fn repository_prepare_pay_request_skips_a_mint_that_cannot_deliver() {
        use cdk_common::database::{Error as DatabaseError, WalletDatabase};

        use crate::wallet::test_utils::{
            test_keyset_id, test_mint_url, test_proof_info, MockMintConnector,
            PaymentRequestDeliverability,
        };
        use crate::wallet::WalletConfig;

        let localstore: Arc<dyn WalletDatabase<DatabaseError> + Send + Sync> = Arc::new(
            cdk_sqlite::wallet::memory::empty()
                .await
                .expect("in-memory database"),
        );
        let deliverable_mint =
            MintUrl::from_str("https://deliverable-mint.example.com").expect("mint url");
        localstore
            .update_proofs(
                vec![
                    test_proof_info(test_keyset_id(), 2048, test_mint_url()),
                    test_proof_info(test_keyset_id(), 1024, deliverable_mint.clone()),
                ],
                vec![],
            )
            .await
            .expect("store proofs");

        let repository = crate::wallet::WalletRepositoryBuilder::new()
            .localstore(localstore)
            .seed([0u8; 64])
            .build()
            .await
            .expect("repository");

        let undeliverable = MockMintConnector::new();
        undeliverable.set_payment_request_deliverability(PaymentRequestDeliverability::Unsupported);
        repository
            .create_wallet(
                test_mint_url(),
                CurrencyUnit::Sat,
                Some(WalletConfig::new().with_mint_connector(Arc::new(undeliverable))),
            )
            .await
            .expect("richer wallet");

        let deliverable = MockMintConnector::new();
        deliverable.set_payment_request_deliverability(PaymentRequestDeliverability::Deliverable);
        repository
            .create_wallet(
                deliverable_mint.clone(),
                CurrencyUnit::Sat,
                Some(WalletConfig::new().with_mint_connector(Arc::new(deliverable))),
            )
            .await
            .expect("poorer wallet");

        let request = payment_request_with_http_transport(Amount::from(100), Amount::from(500));

        let prepared = repository
            .prepare_pay_request(request, None, None)
            .await
            .expect("prepare should pick the mint that can deliver");

        assert_eq!(prepared.mint_url(), &deliverable_mint);

        prepared.cancel().await.expect("cancel prepared payment");
    }

    /// A locked request is payable only from keysets one of its options
    /// covers, so the richest mint is skipped when its keysets are not.
    #[tokio::test]
    async fn repository_prepare_pay_request_skips_a_mint_the_lock_does_not_cover() {
        use cdk_common::database::{Error as DatabaseError, WalletDatabase};
        use cdk_common::nuts::nut02::{KeySet, KeySetVersion, MintKeySet};

        use crate::wallet::test_utils::{
            test_keyset_id, test_mint_url, test_proof_info, MockMintConnector,
            PaymentRequestDeliverability,
        };
        use crate::wallet::WalletConfig;

        let v3_keyset = MintKeySet::generate_from_seed(
            &bitcoin::secp256k1::Secp256k1::new(),
            &[7u8; 32],
            &[1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 1024, 2048],
            CurrencyUnit::Sat,
            "m/0'/0'/0'".parse().expect("derivation path"),
            0,
            None,
            KeySetVersion::Version02,
        )
        .expect("v3 keyset");
        let v3_keyset = KeySet {
            id: v3_keyset.id,
            unit: v3_keyset.unit,
            active: Some(true),
            keys: v3_keyset.keys.into(),
            input_fee_ppk: v3_keyset.input_fee_ppk,
            final_expiry: v3_keyset.final_expiry,
        };
        let legacy_mint = MintUrl::from_str("https://legacy-mint.example.com").expect("mint url");

        let localstore: Arc<dyn WalletDatabase<DatabaseError> + Send + Sync> = Arc::new(
            cdk_sqlite::wallet::memory::empty()
                .await
                .expect("in-memory database"),
        );
        localstore
            .update_proofs(
                vec![
                    cdk_common::wallet::ProofInfo::new(
                        {
                            let (secret, spend_key) = crate::secret::Secret::generate_v3();
                            let mut proof = crate::nuts::Proof::new(
                                Amount::from(2048),
                                v3_keyset.id,
                                secret,
                                crate::nuts::nut01::BlsG1PublicKey::hash_to_curve(b"proof"),
                            );
                            proof.spend_info =
                                Some(cdk_common::nut00::SpendInfo::bearer(spend_key));
                            proof
                        },
                        test_mint_url(),
                        crate::nuts::State::Unspent,
                        CurrencyUnit::Sat,
                    )
                    .expect("v3 proof info"),
                    test_proof_info(test_keyset_id(), 1024, legacy_mint.clone()),
                ],
                vec![],
            )
            .await
            .expect("store proofs");
        let repository = crate::wallet::WalletRepositoryBuilder::new()
            .localstore(localstore)
            .seed([0u8; 64])
            .build()
            .await
            .expect("repository");

        let v3 = MockMintConnector::new();
        v3.set_active_keyset(v3_keyset);
        v3.set_payment_request_deliverability(PaymentRequestDeliverability::Deliverable);
        repository
            .create_wallet(
                test_mint_url(),
                CurrencyUnit::Sat,
                Some(WalletConfig::new().with_mint_connector(Arc::new(v3))),
            )
            .await
            .expect("richer v3 wallet");
        let legacy = MockMintConnector::new();
        legacy.set_payment_request_deliverability(PaymentRequestDeliverability::Deliverable);
        repository
            .create_wallet(
                legacy_mint.clone(),
                CurrencyUnit::Sat,
                Some(WalletConfig::new().with_mint_connector(Arc::new(legacy))),
            )
            .await
            .expect("poorer pre-v3 wallet");

        // A nut10-only request: the v3 mint cannot pay it.
        let mut request = payment_request_with_http_transport(Amount::from(100), Amount::from(500));
        let conditions =
            SpendingConditions::new_p2pk(crate::nuts::SecretKey::generate().public_key(), None);
        request.nut10 = Some(Nut10SecretRequest::try_from(conditions).expect("nut10 option"));

        let prepared = repository
            .prepare_pay_request(request.clone(), None, None)
            .await
            .expect("prepare should pick the mint the lock covers");
        assert_eq!(prepared.mint_url(), &legacy_mint);
        prepared.cancel().await.expect("cancel prepared payment");

        // A nutroot-only request: now only the v3 mint can pay it.
        request.nut10 = None;
        request.nutroot = Some(crate::nuts::nut18::NutrootOption {
            k: crate::nuts::SecretKey::generate().public_key(),
            l: None,
            b: None,
        });
        let prepared = repository
            .prepare_pay_request(request, None, None)
            .await
            .expect("prepare should pick the v3 mint");
        assert_eq!(prepared.mint_url(), &test_mint_url());
        prepared.cancel().await.expect("cancel prepared payment");
    }

    /// With every funded mint unable to reach the receiver, blaming the balance
    /// would send the payer looking for more ecash they already have.
    #[tokio::test]
    async fn repository_prepare_pay_request_reports_why_no_mint_can_deliver() {
        use cdk_common::database::{Error as DatabaseError, WalletDatabase};

        use crate::wallet::test_utils::{
            test_keyset_id, test_mint_url, test_proof_info, MockMintConnector,
            PaymentRequestDeliverability,
        };
        use crate::wallet::WalletConfig;

        let localstore: Arc<dyn WalletDatabase<DatabaseError> + Send + Sync> = Arc::new(
            cdk_sqlite::wallet::memory::empty()
                .await
                .expect("in-memory database"),
        );
        localstore
            .update_proofs(
                vec![test_proof_info(test_keyset_id(), 2048, test_mint_url())],
                vec![],
            )
            .await
            .expect("store proofs");

        let repository = crate::wallet::WalletRepositoryBuilder::new()
            .localstore(localstore)
            .seed([0u8; 64])
            .build()
            .await
            .expect("repository");

        let undeliverable = MockMintConnector::new();
        undeliverable.set_payment_request_deliverability(PaymentRequestDeliverability::Unsupported);
        repository
            .create_wallet(
                test_mint_url(),
                CurrencyUnit::Sat,
                Some(WalletConfig::new().with_mint_connector(Arc::new(undeliverable))),
            )
            .await
            .expect("funded wallet");

        let request = payment_request_with_http_transport(Amount::from(100), Amount::from(500));

        let error = repository
            .prepare_pay_request(request, None, None)
            .await
            .expect_err("no mint can deliver");

        assert!(
            matches!(error, Error::PaymentRequestDeliveryUnsupported),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn repository_prepare_pay_request_ignores_underfunded_delivery_refusals() {
        use crate::wallet::test_utils::{
            create_test_db, test_keyset_id, test_mint_url, test_proof_info, MockMintConnector,
            PaymentRequestDeliverability,
        };
        use crate::wallet::WalletConfig;

        for undeliverable_balance in [0, 32] {
            let localstore = create_test_db().await;
            let deliverable_mint =
                MintUrl::from_str("https://deliverable-mint.example.com").expect("mint url");
            let mut proofs = vec![test_proof_info(
                test_keyset_id(),
                64,
                deliverable_mint.clone(),
            )];
            if undeliverable_balance > 0 {
                proofs.push(test_proof_info(
                    test_keyset_id(),
                    undeliverable_balance,
                    test_mint_url(),
                ));
            }
            localstore
                .update_proofs(proofs, vec![])
                .await
                .expect("store proofs");

            let repository = crate::wallet::WalletRepositoryBuilder::new()
                .localstore(localstore)
                .seed([0u8; 64])
                .build()
                .await
                .expect("repository");

            for (mint_url, deliverability) in [
                (test_mint_url(), PaymentRequestDeliverability::Unsupported),
                (deliverable_mint, PaymentRequestDeliverability::Deliverable),
            ] {
                let mock = MockMintConnector::new();
                mock.set_payment_request_deliverability(deliverability);
                repository
                    .create_wallet(
                        mint_url,
                        CurrencyUnit::Sat,
                        Some(WalletConfig::new().with_mint_connector(Arc::new(mock))),
                    )
                    .await
                    .expect("wallet");
            }

            let request = payment_request_with_http_transport(Amount::from(100), Amount::ZERO);
            let error = repository
                .prepare_pay_request(request, None, None)
                .await
                .expect_err("neither wallet can fund the payment");

            assert!(
                matches!(error, Error::InsufficientFunds),
                "unexpected error with undeliverable balance {undeliverable_balance}: {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn dual_family_mint_selects_compatible_active_keyset_for_payment_requests() {
        use std::collections::BTreeMap;

        use cdk_common::nuts::nut01::BlsSecretKey;
        use cdk_common::nuts::nut18::NutrootOption;
        use cdk_common::nuts::{KeySet, Keys, Kind, MintPublicKey, SecretKey};

        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, test_mint_url, test_proof_info,
            MockMintConnector, PaymentRequestDeliverability,
        };
        use crate::wallet::WalletConfig;

        let pubkey = SecretKey::generate().public_key();
        let nut10_lock =
            Nut10SecretRequest::new(Kind::P2PK, pubkey.to_hex(), None::<Vec<Vec<String>>>);
        let nutroot_lock = NutrootOption {
            k: SecretKey::generate().public_key(),
            l: None,
            b: None,
        };

        // Test both fee orderings: (pre-v3 cheaper, v3 more expensive) AND
        // (v3 cheaper, pre-v3 more expensive).
        for (pre_v3_fee, v3_fee) in [(0u64, 100u64), (100u64, 0u64)] {
            for lock_is_nutroot in [true, false] {
                let db = create_test_db().await;
                let mock_client = Arc::new(MockMintConnector::new());
                mock_client
                    .set_payment_request_deliverability(PaymentRequestDeliverability::Deliverable);

                let pre_v3_id = mock_client.keysets.lock().unwrap()[0].id;
                mock_client.keysets.lock().unwrap()[0].input_fee_ppk = pre_v3_fee;

                let mut v3_keys_map = BTreeMap::new();
                for exp in 0..8 {
                    let amt = Amount::from(1u64 << exp);
                    let pk = BlsSecretKey::generate().unwrap().public_key_g2();
                    v3_keys_map.insert(amt, MintPublicKey::Bls(pk));
                }
                let v3_keys = Keys::new(v3_keys_map);
                let v3_id =
                    cdk_common::nuts::Id::v3_from_data(&v3_keys, &CurrencyUnit::Sat, v3_fee);
                mock_client.keysets.lock().unwrap().push(KeySet {
                    id: v3_id,
                    unit: CurrencyUnit::Sat,
                    active: Some(true),
                    keys: v3_keys,
                    input_fee_ppk: v3_fee,
                    final_expiry: None,
                });

                // Fund the wallet on pre-v3 so it can swap onto either family.
                db.update_proofs(
                    vec![test_proof_info(pre_v3_id, 128, test_mint_url())],
                    vec![],
                )
                .await
                .unwrap();

                let mut request =
                    payment_request_with_http_transport(Amount::from(32), Amount::ZERO);
                if lock_is_nutroot {
                    request.nutroot = Some(nutroot_lock.clone());
                } else {
                    request.nut10 = Some(nut10_lock.clone());
                }

                // 1. Direct Wallet::prepare_pay_request selects the compatible family.
                let wallet =
                    Arc::new(create_test_wallet_with_mock(db.clone(), mock_client.clone()).await);
                let prepared = wallet
                    .prepare_pay_request(request.clone(), None)
                    .await
                    .expect(
                        "dual-family mint must satisfy compatible lock regardless of fee order",
                    );
                if lock_is_nutroot {
                    assert!(prepared.send_options.nutroot.is_some());
                    assert!(prepared.send_options.conditions.is_none());
                } else {
                    assert!(prepared.send_options.conditions.is_some());
                    assert!(prepared.send_options.nutroot.is_none());
                }
                prepared.cancel().await.expect("cancel prepared request");

                // 2. WalletRepository::prepare_pay_request also accepts the mint
                //    instead of skipping it.
                let repository = crate::wallet::WalletRepositoryBuilder::new()
                    .localstore(db.clone())
                    .seed([0u8; 64])
                    .build()
                    .await
                    .expect("repository");
                repository
                    .create_wallet(
                        test_mint_url(),
                        CurrencyUnit::Sat,
                        Some(WalletConfig::new().with_mint_connector(mock_client)),
                    )
                    .await
                    .expect("wallet");
                let repo_prepared = repository
                    .prepare_pay_request(request, None, None)
                    .await
                    .expect("repository must not skip dual-family mint with eligible keyset");
                if lock_is_nutroot {
                    assert!(repo_prepared.send_options.nutroot.is_some());
                } else {
                    assert!(repo_prepared.send_options.conditions.is_some());
                }
                repo_prepared
                    .cancel()
                    .await
                    .expect("cancel repo prepared request");
            }
        }
    }

    fn melt_method(method: PaymentMethod, unit: CurrencyUnit) -> MeltMethodSettings {
        MeltMethodSettings {
            method,
            unit,
            method_name: None,
            min_amount: None,
            max_amount: None,
            options: None,
        }
    }
}

impl Wallet {
    /// Resolve the locking option (`nut10` vs `nutroot`) for a payment request
    /// against this wallet's active keysets, checking Nutroot leaf-type support
    /// before ranking candidates by fee so dual-option requests fall back to an
    /// active pre-v3 keyset when the mint does not advertise a requested leaf.
    pub(crate) async fn select_payment_request_lock(
        &self,
        payment_request: &PaymentRequest,
    ) -> Result<
        (
            Option<SpendingConditions>,
            Option<crate::nuts::nut18::NutrootOption>,
        ),
        Error,
    > {
        use crate::nuts::nut02::KeySetVersion;

        let active: Vec<_> = self
            .keysets(Default::default())
            .await?
            .into_iter()
            .filter(|k| k.active.unwrap_or(false))
            .collect();
        if active.is_empty() {
            return Err(Error::NoActiveKeyset);
        }

        let cheapest_v3 = active
            .iter()
            .filter(|k| k.id.get_version() == KeySetVersion::Version02)
            .min_by_key(|k| k.input_fee_ppk);
        let cheapest_pre_v3 = active
            .iter()
            .filter(|k| k.id.get_version() != KeySetVersion::Version02)
            .min_by_key(|k| k.input_fee_ppk);

        match (&payment_request.nut10, &payment_request.nutroot) {
            (Some(_), Some(nutroot)) => {
                let mut v3_candidate = None;
                let mut v3_error = None;
                if let Some(ks) = cheapest_v3 {
                    match self.validate_nutroot_lock(ks.id, nutroot).await {
                        Ok(()) => v3_candidate = Some(ks),
                        Err(err) => v3_error = Some(err),
                    }
                }
                match (v3_candidate, cheapest_pre_v3) {
                    (Some(v3_ks), Some(pre_ks)) => {
                        let use_v3 = v3_ks.input_fee_ppk <= pre_ks.input_fee_ppk;
                        payment_request_lock(payment_request, use_v3)
                    }
                    (Some(_), None) => payment_request_lock(payment_request, true),
                    (None, Some(_)) => payment_request_lock(payment_request, false),
                    (None, None) => Err(v3_error.unwrap_or(Error::NoActiveKeyset)),
                }
            }
            (None, Some(nutroot)) => {
                let Some(ks) = cheapest_v3 else {
                    return payment_request_lock(payment_request, false);
                };
                self.validate_nutroot_lock(ks.id, nutroot).await?;
                payment_request_lock(payment_request, true)
            }
            (Some(_), None) => payment_request_lock(payment_request, cheapest_pre_v3.is_none()),
            (None, None) => Ok((None, None)),
        }
    }
}

/// The lock a payment from the given keyset family must carry
///
/// Each proof follows the option for its keyset (NUT-18): proofs from a v3
/// keyset are locked by the `nutroot` option and proofs from a pre-v3 keyset
/// by the `nut10` option. A request carrying only one of them cannot be paid
/// from the other keyset family; one carrying neither accepts bearer proofs
/// from any keyset.
fn payment_request_lock(
    payment_request: &PaymentRequest,
    v3: bool,
) -> Result<
    (
        Option<SpendingConditions>,
        Option<crate::nuts::nut18::NutrootOption>,
    ),
    Error,
> {
    match (v3, &payment_request.nut10, &payment_request.nutroot) {
        (true, _, Some(nutroot)) => {
            nutroot.validate()?;
            Ok((None, Some(nutroot.clone())))
        }
        (true, Some(_), None) => Err(Error::Custom(
            "The payment request has no nutroot option for v3 keysets".to_string(),
        )),
        (false, Some(nut10_request), _) => {
            // NUT-18 encodes spending conditions as a `Nut10SecretRequest`
            // (kind + data + tags); a full NUT-10 secret adds the nonce.
            let secret: Nut10Secret = nut10_request.clone().into();
            Ok((Some(SpendingConditions::try_from(secret)?), None))
        }
        (false, None, Some(_)) => Err(Error::NutrootRequiresV3Keyset),
        (_, None, None) => Ok((None, None)),
    }
}

fn payment_request_unit(payment_request: &PaymentRequest) -> Result<CurrencyUnit, Error> {
    match &payment_request.unit {
        Some(unit) => Ok(unit.clone()),
        None if payment_request.amount.is_none()
            && payment_request.supported_methods.is_empty() =>
        {
            Ok(CurrencyUnit::Sat)
        }
        None => Err(Error::InvalidPaymentRequest),
    }
}

fn payment_request_mint_list_is_strict(payment_request: &PaymentRequest) -> bool {
    payment_request_mint_policy_is_strict(&payment_request.mints, payment_request.mint_preferred)
}

fn payment_request_mint_policy_is_strict(mints: &[MintUrl], mint_preferred: Option<bool>) -> bool {
    !mints.is_empty() && mint_preferred != Some(true)
}

#[cfg(any(feature = "nostr", test))]
fn payment_request_mint_policy_accepts_mint(
    mints: &[MintUrl],
    mint_preferred: Option<bool>,
    mint_url: &MintUrl,
) -> bool {
    !payment_request_mint_policy_is_strict(mints, mint_preferred) || mints.contains(mint_url)
}

fn payment_request_uses_unlisted_mint(
    payment_request: &PaymentRequest,
    mint_url: &MintUrl,
) -> bool {
    !payment_request.mints.is_empty() && !payment_request.mints.contains(mint_url)
}

async fn payment_request_amount_for_wallet(
    amount: Amount,
    payment_request: &PaymentRequest,
    wallet: &Wallet,
    unit: &CurrencyUnit,
) -> Result<Amount, Error> {
    if payment_request_mint_list_is_strict(payment_request)
        && payment_request_uses_unlisted_mint(payment_request, &wallet.mint_url)
    {
        return Err(Error::Custom(format!(
            "Mint {} is not accepted by this payment request. Accepted mints: {:?}",
            wallet.mint_url, payment_request.mints
        )));
    }

    let method_fee = wallet_payment_request_method(wallet, payment_request, unit)
        .await?
        .ok_or(Error::UnsupportedPaymentMethod)?
        .fee;

    if payment_request_method_fee_applies(payment_request, &wallet.mint_url) {
        return amount.checked_add(method_fee).ok_or(Error::AmountOverflow);
    }

    Ok(amount)
}

fn payment_request_method_fee_applies(
    payment_request: &PaymentRequest,
    mint_url: &MintUrl,
) -> bool {
    payment_request.mints.is_empty() || !payment_request.mints.contains(mint_url)
}

/// Whether this wallet's connector can hand proofs to the chosen transport.
///
/// Only HTTP POST rides the mint connector; Nostr delivery goes out over its
/// own relays, so it never consults the connector.
fn ensure_wallet_can_deliver(wallet: &Wallet, transport: &Transport) -> Result<(), Error> {
    if transport._type == TransportType::HttpPost {
        wallet
            .client
            .ensure_payment_request_deliverable(&transport.target)?;
    }

    Ok(())
}

fn payment_request_transport(transports: &[Transport]) -> Option<&Transport> {
    #[cfg(feature = "nostr")]
    if let Some(nostr) = transports
        .iter()
        .find(|transport| transport._type == TransportType::Nostr)
    {
        return Some(nostr);
    }

    transports
        .iter()
        .find(|transport| transport._type == TransportType::HttpPost)
}

fn parse_payment_request_mints(mints: Option<&[String]>) -> Result<Vec<MintUrl>, Error> {
    mints
        .unwrap_or_default()
        .iter()
        .map(|url| {
            MintUrl::from_str(url)
                .map_err(|err| Error::Custom(format!("Invalid mint URL `{url}`: {err}")))
        })
        .collect()
}

async fn wallet_payment_request_method(
    wallet: &Wallet,
    payment_request: &PaymentRequest,
    unit: &CurrencyUnit,
) -> Result<Option<SelectedPaymentMethod>, Error> {
    if payment_request.supported_methods.is_empty() {
        return Ok(Some(SelectedPaymentMethod {
            method: None,
            fee: Amount::ZERO,
        }));
    }

    let mint_info = wallet.load_mint_info().await?;

    payment_request_method_fee_from_melt_methods(
        &payment_request.supported_methods,
        &mint_info.nuts.nut05.methods,
        mint_info.nuts.nut05.disabled,
        unit,
    )
}

fn payment_request_method_fee_from_melt_methods(
    supported_methods: &[SupportedMethod],
    melt_methods: &[MeltMethodSettings],
    melting_disabled: bool,
    unit: &CurrencyUnit,
) -> Result<Option<SelectedPaymentMethod>, Error> {
    if supported_methods.is_empty() {
        return Ok(Some(SelectedPaymentMethod {
            method: None,
            fee: Amount::ZERO,
        }));
    }

    if melting_disabled {
        return Ok(None);
    }

    let requested_methods = supported_methods
        .iter()
        .map(|method| {
            PaymentMethod::from_str(&method.method).map(|payment_method| {
                (
                    payment_method,
                    method.method.clone(),
                    method.fee.unwrap_or(Amount::ZERO),
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut selected_method: Option<SelectedPaymentMethod> = None;
    for (method, method_name, fee) in requested_methods {
        let melt_supports_method = melt_methods
            .iter()
            .any(|settings| settings.unit == *unit && settings.method == method);

        if melt_supports_method {
            selected_method = match selected_method {
                Some(current) if current.fee <= fee => Some(current),
                _ => Some(SelectedPaymentMethod {
                    method: Some(method_name),
                    fee,
                }),
            };
        }
    }

    Ok(selected_method)
}

/// Parameters for creating a PaymentRequest
///
/// This mirrors the CLI inputs and is used by `create_request` to build a
/// NUT-18 PaymentRequest. When `transport` is set to `nostr`, the function
/// returns `NostrWaitInfo` for ephemeral identities. With `nostr_pubkey`, the
/// caller handles reception using its existing identity.
#[derive(Clone)]
pub struct CreateRequestParams {
    /// Optional amount to request (in the smallest unit for the chosen currency unit)
    pub amount: Option<u64>,
    /// Currency unit string (e.g., "sat")
    pub unit: String,
    /// Optional human-readable description for the request
    pub description: Option<String>,
    /// Optional set of public keys for P2PK spending conditions (multisig supported)
    pub pubkeys: Option<Vec<String>>, // multiple P2PK pubkeys
    /// Required number of signatures if `pubkeys` is provided (defaults typically to 1)
    pub num_sigs: u64, // required signatures for P2PK
    /// Optional HTLC hash condition (mutually exclusive with `preimage`)
    pub hash: Option<String>, // HTLC hash
    /// Optional HTLC preimage (mutually exclusive with `hash`)
    pub preimage: Option<String>, // HTLC preimage
    /// Transport type for the request: "nostr", "http", or "none"
    pub transport: String, // "nostr", "http", or "none"
    /// Target URL for HTTP transport (required if `transport == http`)
    pub http_url: Option<String>, // when transport == http
    /// List of Nostr relay URLs to include in the nprofile (used if `transport == nostr`)
    pub nostr_relays: Option<Vec<String>>, // when transport == nostr
    /// Optional list of mint URLs the receiver accepts or prefers; `None` emits no mint list
    pub mints: Option<Vec<String>>,
    /// Whether the mint list is preferred rather than required
    pub mint_preferred: Option<bool>,
    /// Payment methods the payer's mint must support, with optional per-method fees
    pub supported_methods: Vec<SupportedMethod>,
    /// Caller-selected request ID. None omits the ID.
    pub payment_id: Option<String>,
    /// Public Nostr receiving key (hex or npub). None generates ephemeral keys.
    /// Used with nostr_relays; no private key is required or returned for this destination.
    pub nostr_pubkey: Option<String>,
    /// NUT-18 `nutroot` option, for payments from v3 keysets: the receiver
    /// key `k` (or the NUMS point), requested leaves and blind-me keys
    pub nutroot: Option<crate::nuts::nut18::NutrootOption>,
}

impl fmt::Debug for CreateRequestParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreateRequestParams")
            .field("payment_id", &self.payment_id)
            .field("nostr_pubkey", &self.nostr_pubkey)
            .field("amount", &self.amount)
            .field("unit", &self.unit)
            .field("description", &self.description)
            .field("pubkeys", &self.pubkeys)
            .field("num_sigs", &self.num_sigs)
            .field("hash", &self.hash)
            .field("preimage", &self.preimage.as_ref().map(|_| "[REDACTED]"))
            .field("transport", &self.transport)
            .field("http_url", &self.http_url)
            .field("nostr_relays", &self.nostr_relays)
            .field("mints", &self.mints)
            .field("mint_preferred", &self.mint_preferred)
            .field("supported_methods", &self.supported_methods)
            .finish()
    }
}

impl Default for CreateRequestParams {
    fn default() -> Self {
        Self {
            payment_id: None,
            nostr_pubkey: None,
            amount: None,
            unit: "sat".to_string(),
            description: None,
            pubkeys: None,
            num_sigs: 1,
            hash: None,
            preimage: None,
            transport: "none".to_string(),
            http_url: None,
            nostr_relays: None,
            mints: None,
            mint_preferred: None,
            supported_methods: vec![],
            nutroot: None,
        }
    }
}

/// Extra information needed to wait for an incoming Nostr payment
///
/// Returned by `create_request` for an ephemeral Nostr identity. Pass this to
/// `wait_for_nostr_payment` to connect, subscribe, and receive the incoming
/// payment on the specified relays.
#[cfg(feature = "nostr")]
#[derive(Debug, Clone)]
pub struct NostrWaitInfo {
    /// Ephemeral keys used to connect to relays and unwrap the gift-wrapped event
    pub keys: Keys,
    /// Nostr relays to read from while waiting for the payment
    pub relays: Vec<String>,
    /// The recipient public key to subscribe to for incoming events
    pub pubkey: PublicKey,
    /// Mint URLs accepted or preferred by the original payment request
    pub mints: Vec<MintUrl>,
    /// Whether the original request's mint list is preferred instead of strict
    pub mint_preferred: Option<bool>,
    receive_options: ReceiveOptions,
}

#[cfg(feature = "nostr")]
impl NostrWaitInfo {
    /// Supply signing keys, preimages and receive policy for this request.
    /// The original request's locking options remain authoritative.
    pub fn with_receive_options(mut self, mut options: ReceiveOptions) -> Self {
        options.payment_request_lock = self.receive_options.payment_request_lock.clone();
        self.receive_options = options;
        self
    }

    /// Locking options retained from the original request.
    pub fn payment_request_lock(&self) -> Option<&crate::nuts::nut18::PaymentRequestLock> {
        self.receive_options.payment_request_lock.as_ref()
    }

    /// Nutroot option retained from the original request.
    pub fn nutroot_option(&self) -> Option<&crate::nuts::nut18::NutrootOption> {
        self.receive_options
            .payment_request_lock
            .as_ref()
            .and_then(|lock| lock.nutroot.as_ref())
    }
}

impl WalletRepository {
    /// Select a wallet and prepare a NUT-18 payment request for review.
    ///
    /// This method selects an appropriate mint:
    /// - If `mint_url` is provided, it verifies the payment request accepts that mint
    ///   and uses it to pay.
    /// - If `mint_url` is None, it automatically selects the mint that:
    ///   1. Is accepted by the payment request (matches one of the request's mints, or request accepts any mint)
    ///   2. Can deliver to the request's transport over its own connector
    ///   3. Has the highest balance among matching mints
    ///
    /// Delivery capability is part of the ranking, not a check on the winner:
    /// a richer mint whose connector cannot reach the receiver is skipped so a
    /// poorer accepted one that can still pays. When that leaves no candidate
    /// at all, the refusal is reported instead of `InsufficientFunds`, which
    /// would blame the balance for a transport the wallet can never use.
    ///
    /// # Arguments
    ///
    /// * `payment_request` - The NUT-18 payment request to pay
    /// * `mint_url` - Optional specific mint to use. If None, automatically selects the best matching mint.
    /// * `custom_amount` - Custom amount to pay (required if payment request has no amount)
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The payment request has no amount and no custom amount is provided
    /// - The specified mint is not accepted by the payment request
    /// - No matching mint has sufficient balance
    /// - No transport is available in the payment request
    /// - The request only offers HTTP POST and the mint connector cannot hand
    ///   proofs to that target: no delivery support, an unusable URL, or a
    ///   transport that verifies no certificate
    ///
    /// The returned payment must be explicitly completed with
    /// [`PreparedPaymentRequest::confirm`] or released with
    /// [`PreparedPaymentRequest::cancel`].
    #[instrument(skip_all)]
    pub async fn prepare_pay_request(
        &self,
        payment_request: PaymentRequest,
        mint_url: Option<MintUrl>,
        custom_amount: Option<Amount>,
    ) -> Result<PreparedPaymentRequest, Error> {
        let unit = payment_request_unit(&payment_request)?;
        let amount = match payment_request.amount {
            Some(amount) => amount,
            None => match custom_amount {
                Some(a) => a,
                None => return Err(Error::AmountUndefined),
            },
        };

        // Get the list of mints accepted by the payment request (empty means any mint is accepted)
        let accepted_mints = &payment_request.mints;
        let mint_list_is_preferred = payment_request.mint_preferred == Some(true);

        let transport = payment_request_transport(&payment_request.transports)
            .cloned()
            .ok_or_else(|| {
                Error::Custom("No transport available in payment request".to_string())
            })?;

        // Select candidate wallets to try for payment
        let candidate_wallets = if let Some(specified_mint) = &mint_url {
            // User specified a mint - verify it's accepted by strict payment requests.
            if payment_request_mint_list_is_strict(&payment_request)
                && !accepted_mints.contains(specified_mint)
            {
                return Err(Error::Custom(format!(
                    "Mint {} is not accepted by this payment request. Accepted mints: {:?}",
                    specified_mint, accepted_mints
                )));
            }

            // Get the wallet for the specified mint and unit
            vec![self.get_wallet(specified_mint, &unit).await?]
        } else {
            // No mint specified - rank all eligible matching mints by preference
            // and balance so that if the richest wallet's balance consists of
            // unspendable proofs (e.g. receiver-keyed v3 proofs whose external
            // keys are absent), preparation falls through to the next eligible
            // wallet.
            let balances = self.get_balances().await?;
            let mut preferred_candidates: Vec<(Amount, Arc<Wallet>)> = Vec::new();
            let mut fallback_candidates: Vec<(Amount, Arc<Wallet>)> = Vec::new();
            let mut delivery_refusal: Option<Error> = None;
            let mut lock_refusal: Option<Error> = None;
            let locked = payment_request.nut10.is_some() || payment_request.nutroot.is_some();

            for (wallet_key, balance) in balances.iter() {
                // Only consider wallets with matching unit
                if wallet_key.unit != unit {
                    continue;
                }

                let mint_is_listed =
                    accepted_mints.is_empty() || accepted_mints.contains(&wallet_key.mint_url);

                if !mint_is_listed && !mint_list_is_preferred {
                    continue;
                }

                let wallet = match self.get_wallet(&wallet_key.mint_url, &unit).await {
                    Ok(wallet) => wallet,
                    Err(err) => {
                        tracing::warn!(
                            "Skipping mint {} while selecting a payment-request wallet: {}",
                            wallet_key.mint_url,
                            err
                        );
                        continue;
                    }
                };

                let required_amount = match payment_request_amount_for_wallet(
                    amount,
                    &payment_request,
                    &wallet,
                    &unit,
                )
                .await
                {
                    Ok(required_amount) => required_amount,
                    Err(err) => {
                        tracing::warn!(
                            "Skipping mint {} after its payment-method probe failed: {}",
                            wallet_key.mint_url,
                            err
                        );
                        continue;
                    }
                };

                // Only funded, eligible wallets can make delivery the reason for refusal.
                if *balance < required_amount {
                    continue;
                }

                // A locked request is payable only from keysets one of its
                // locking options covers (NUT-18) and whose leaf types are supported.
                if locked {
                    if let Err(err) = wallet.select_payment_request_lock(&payment_request).await {
                        tracing::warn!(
                            "Skipping mint {} because the request has no compatible locking option for its keysets: {}",
                            wallet_key.mint_url,
                            err
                        );
                        lock_refusal = lock_refusal.or(Some(err));
                        continue;
                    }
                }

                if let Err(err) = ensure_wallet_can_deliver(&wallet, &transport) {
                    tracing::warn!(
                        "Skipping mint {} because its connector cannot deliver to the request's transport: {}",
                        wallet_key.mint_url,
                        err
                    );
                    delivery_refusal = delivery_refusal.or(Some(err));
                    continue;
                }

                if mint_is_listed {
                    preferred_candidates.push((*balance, wallet));
                } else {
                    fallback_candidates.push((*balance, wallet));
                }
            }

            preferred_candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
            fallback_candidates.sort_by_key(|a| std::cmp::Reverse(a.0));

            let candidates: Vec<Arc<Wallet>> = preferred_candidates
                .into_iter()
                .chain(fallback_candidates)
                .map(|(_, wallet)| wallet)
                .collect();

            if candidates.is_empty() {
                return Err(delivery_refusal
                    .or(lock_refusal)
                    .unwrap_or(Error::InsufficientFunds));
            }

            candidates
        };

        // Freeze the first eligible wallet that can actually fund the payment
        // from spendable proofs, along with its method and input fees.
        let mut last_insufficient: Option<Error> = None;
        for wallet in candidate_wallets {
            match wallet
                .prepare_pay_request(payment_request.clone(), custom_amount)
                .await
            {
                Ok(prepared) => return Ok(prepared),
                Err(Error::InsufficientFunds) if mint_url.is_none() => {
                    tracing::warn!(
                        "Mint {} has insufficient spendable proofs; trying next eligible wallet",
                        wallet.mint_url
                    );
                    last_insufficient = Some(Error::InsufficientFunds);
                }
                Err(err) => return Err(err),
            }
        }

        Err(last_insufficient.unwrap_or(Error::InsufficientFunds))
    }

    /// Derive enforceable NUT-10 spending conditions from high-level request params.
    ///
    /// Why:
    /// - Centralizes translation of CLI/SDK inputs (P2PK multisig and HTLC variants) into
    ///   a single, canonical `SpendingConditions` shape so requests are consistent.
    /// - Rejects invalid signature thresholds, repeated keys, and malformed inputs.
    /// - Encourages safe defaults by selecting `SigFlag::SigInputs` and composing conditions
    ///   that can be verified by recipients and mints.
    ///
    /// Behavior notes (rationale):
    /// - If no P2PK or HTLC data is given, returns `Ok(None)` so callers emit a plain request
    ///   without additional constraints.
    /// - With `pubkeys` only, constructs P2PK-style conditions where the first key is used as
    ///   the primary spend key and the remainder contribute to multisig according to `num_sigs`.
    /// - With `hash` or `preimage`, constructs an HTLC condition, optionally embedding P2PK
    ///   conditions to require signatures in addition to the hash lock.
    ///
    /// Errors:
    /// - Invalid SHA-256 `hash` strings or invalid HTLC/P2PK parameterizations surface as errors
    ///   from parsing and `SpendingConditions` constructors.
    /// - Conditions are validated here, so a request advertising a key twice within one
    ///   signing pathway fails at creation with `DuplicatePubkey` rather than on the
    ///   payer's side.
    fn get_pr_spending_conditions(
        &self,
        params: &CreateRequestParams,
    ) -> Result<Option<SpendingConditions>, Error> {
        if params.hash.is_some() && params.preimage.is_some() {
            return Err(Error::Custom(
                "Specify either hash or preimage, not both".to_string(),
            ));
        }
        // Spending conditions
        let spending_conditions: Option<SpendingConditions> =
            if let Some(pubkey_strings) = &params.pubkeys {
                // parse pubkeys
                let mut parsed_pubkeys = Vec::new();
                for p in pubkey_strings {
                    parsed_pubkeys.push(crate::nuts::nut01::PublicKey::from_str(p)?);
                }

                if parsed_pubkeys.is_empty() {
                    return Err(Error::Custom(
                        "Spending public keys must not be empty".to_string(),
                    ));
                } else {
                    if params.num_sigs == 0 || params.num_sigs > parsed_pubkeys.len() as u64 {
                        return Err(Error::Custom("Invalid signature threshold".to_string()));
                    }
                    let num_sigs = params.num_sigs;

                    if let Some(hash_str) = &params.hash {
                        let conditions = Conditions {
                            locktime: None,
                            pubkeys: Some(parsed_pubkeys),
                            refund_keys: None,
                            num_sigs: Some(num_sigs),
                            sig_flag: SigFlag::SigInputs,
                            num_sigs_refund: None,
                        };

                        match Sha256Hash::from_str(hash_str) {
                            Ok(hash) => Some(SpendingConditions::HTLCConditions {
                                data: hash,
                                conditions: Some(conditions),
                            }),
                            Err(err) => {
                                return Err(Error::Custom(format!("Error parsing hash: {err}")))
                            }
                        }
                    } else if let Some(preimage) = &params.preimage {
                        let conditions = Conditions {
                            locktime: None,
                            pubkeys: Some(parsed_pubkeys),
                            refund_keys: None,
                            num_sigs: Some(num_sigs),
                            sig_flag: SigFlag::SigInputs,
                            num_sigs_refund: None,
                        };

                        Some(SpendingConditions::new_htlc(
                            preimage.to_string(),
                            Some(conditions),
                        )?)
                    } else {
                        Some(SpendingConditions::new_p2pk(
                            *parsed_pubkeys.first().expect("not empty"),
                            Some(Conditions {
                                locktime: None,
                                pubkeys: Some(parsed_pubkeys[1..].to_vec()),
                                refund_keys: None,
                                num_sigs: Some(num_sigs),
                                sig_flag: SigFlag::SigInputs,
                                num_sigs_refund: None,
                            }),
                        ))
                    }
                }
            } else if let Some(hash_str) = &params.hash {
                match Sha256Hash::from_str(hash_str) {
                    Ok(hash) => Some(SpendingConditions::HTLCConditions {
                        data: hash,
                        conditions: None,
                    }),
                    Err(err) => return Err(Error::Custom(format!("Error parsing hash: {err}"))),
                }
            } else if let Some(preimage) = &params.preimage {
                Some(SpendingConditions::new_htlc(preimage.to_string(), None)?)
            } else {
                None
            };

        Ok(spending_conditions)
    }

    /// Create a NUT-18 payment request without contacting mints or relays.
    ///
    /// Preserves the caller's payment ID and explicit mint policy. No mint list
    /// accepts any mint. P2PK/multisig and HTLC inputs become NUT-10 conditions.
    /// Requests are single-use. Unknown transports and malformed conditions fail.
    ///
    /// For Nostr, `nostr_pubkey` supplies an existing public receiving identity
    /// (hex or npub), combined with `nostr_relays` to encode an nprofile. The app
    /// handles reception using its existing signer; no private key is needed here
    /// and no wait info is returned. When omitted, generates ephemeral keys and
    /// returns `NostrWaitInfo` for `wait_for_nostr_payment`.
    #[cfg(feature = "nostr")]
    pub async fn create_request(
        &self,
        params: CreateRequestParams,
    ) -> Result<(PaymentRequest, Option<NostrWaitInfo>), Error> {
        if params.nostr_pubkey.is_some() && !params.transport.eq_ignore_ascii_case("nostr") {
            return Err(Error::Custom(
                "Nostr public key requires Nostr transport".to_string(),
            ));
        }
        // A request no payer could honour is refused here, not by its payers.
        if let Some(nutroot) = &params.nutroot {
            nutroot.validate()?;
        }
        // Parse the explicitly configured mint policy. No list means any mint.
        let mints = parse_payment_request_mints(params.mints.as_deref())?;

        let nut10 = self
            .get_pr_spending_conditions(&params)?
            .map(Nut10SecretRequest::try_from)
            .transpose()?;

        // Transports
        let transport_type = params.transport.to_lowercase();
        let (transports, nostr_info): (Vec<Transport>, Option<NostrWaitInfo>) = match transport_type
            .as_str()
        {
            "nostr" => {
                let (pubkey, keys) = match &params.nostr_pubkey {
                    Some(public_key) => (
                        PublicKey::parse(public_key)
                            .map_err(|e| Error::Custom(format!("Invalid Nostr public key: {e}")))?,
                        None,
                    ),
                    None => {
                        let keys = Keys::generate();
                        (keys.public_key(), Some(keys))
                    }
                };
                let relays = if let Some(custom_relays) = &params.nostr_relays {
                    if !custom_relays.is_empty() {
                        custom_relays.clone()
                    } else {
                        return Err(Error::Custom("No relays provided".to_string()));
                    }
                } else {
                    return Err(Error::Custom("No relays provided".to_string()));
                };

                // Parse relay URLs for nprofile
                let relay_urls = relays
                    .iter()
                    .map(|r| RelayUrl::parse(r))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| Error::Custom(format!("Couldn't parse relays: {e}")))?;

                let nprofile = Nip19Profile::new(pubkey, relay_urls);
                let nostr_transport = Transport {
                    _type: TransportType::Nostr,
                    target: nprofile.to_bech32().map_err(|e| {
                        Error::Custom(format!("Couldn't convert nprofile to bech32: {e}"))
                    })?,
                    tags: vec![vec!["n".to_string(), "17".to_string()]],
                };

                (
                    vec![nostr_transport],
                    keys.map(|keys| NostrWaitInfo {
                        keys,
                        relays,
                        pubkey: nprofile.public_key,
                        mints: mints.clone(),
                        mint_preferred: params.mint_preferred,
                        receive_options: ReceiveOptions {
                            payment_request_lock: Some(crate::nuts::nut18::PaymentRequestLock {
                                nut10: nut10.clone(),
                                nutroot: params.nutroot.clone(),
                            }),
                            ..Default::default()
                        },
                    }),
                )
            }
            "http" => {
                if let Some(url) = &params.http_url {
                    let http_transport = Transport {
                        _type: TransportType::HttpPost,
                        target: url.clone(),
                        tags: vec![],
                    };
                    (vec![http_transport], None)
                } else {
                    return Err(Error::Custom(
                        "HTTP transport requires an HTTP URL".to_string(),
                    ));
                }
            }
            "none" => (vec![], None),
            _ => {
                return Err(Error::Custom(format!(
                    "Unsupported payment request transport `{}`",
                    params.transport
                )))
            }
        };

        let req = PaymentRequest {
            payment_id: params.payment_id,
            amount: params.amount.map(Amount::from),
            unit: Some(CurrencyUnit::from_str(&params.unit)?),
            single_use: Some(true),
            mints,
            mint_preferred: params.mint_preferred,
            supported_methods: params.supported_methods,
            description: params.description,
            transports,
            nut10,
            nutroot: params.nutroot,
        };

        Ok((req, nostr_info))
    }

    /// Create a NUT-18 PaymentRequest from high-level parameters (Nostr disabled build).
    ///
    /// Why:
    /// - Keep request construction consistent even when Nostr is not compiled in.
    /// - Preserve the caller's payment ID and explicit mint policy.
    /// - Allow callers to attach an HTTP transport when out-of-band delivery is acceptable.
    ///
    /// Behavior notes:
    /// - Rejects `transport == "nostr"` early so callers can surface a clear UX error.
    /// - Encodes P2PK/multisig and HTLC constraints into a NUT-10 secret request for enforceable spending conditions.
    ///
    /// Returns the constructed PaymentRequest and sets `single_use = true` to discourage replay.
    #[cfg(not(feature = "nostr"))]
    pub async fn create_request(
        &self,
        params: CreateRequestParams,
    ) -> Result<PaymentRequest, Error> {
        if params.nostr_pubkey.is_some() && !params.transport.eq_ignore_ascii_case("nostr") {
            return Err(Error::Custom(
                "Nostr public key requires Nostr transport".to_string(),
            ));
        }
        // A request no payer could honour is refused here, not by its payers.
        if let Some(nutroot) = &params.nutroot {
            nutroot.validate()?;
        }
        // Parse the explicitly configured mint policy. No list means any mint.
        let mints = parse_payment_request_mints(params.mints.as_deref())?;

        // Transports
        let transport_type = params.transport.to_lowercase();
        let transports: Vec<Transport> = match transport_type.as_str() {
            "nostr" => {
                return Err(Error::Custom(
                    "Nostr is not supported in this build".to_string(),
                ))
            }
            "http" => {
                if let Some(url) = &params.http_url {
                    let http_transport = Transport {
                        _type: TransportType::HttpPost,
                        target: url.clone(),
                        tags: vec![],
                    };
                    vec![http_transport]
                } else {
                    return Err(Error::Custom(
                        "HTTP transport requires an HTTP URL".to_string(),
                    ));
                }
            }
            "none" => vec![],
            _ => {
                return Err(Error::Custom(format!(
                    "Unsupported payment request transport `{}`",
                    params.transport
                )))
            }
        };

        let nut10 = self
            .get_pr_spending_conditions(&params)?
            .map(Nut10SecretRequest::try_from)
            .transpose()?;

        let req = PaymentRequest {
            payment_id: params.payment_id,
            amount: params.amount.map(Amount::from),
            unit: Some(CurrencyUnit::from_str(&params.unit)?),
            single_use: Some(true),
            mints,
            mint_preferred: params.mint_preferred,
            supported_methods: params.supported_methods,
            description: params.description,
            transports,
            nut10,
            nutroot: params.nutroot,
        };

        Ok(req)
    }

    /// Wait for a Nostr payment for the previously constructed PaymentRequest and receive it into the wallet.
    #[cfg(all(feature = "nostr", not(target_arch = "wasm32")))]
    pub async fn wait_for_nostr_payment(&self, info: NostrWaitInfo) -> Result<Amount, Error> {
        use crate::wallet::streams::nostr::NostrPaymentEventStream;

        let NostrWaitInfo {
            keys,
            relays,
            pubkey,
            mints,
            mint_preferred,
            receive_options,
        } = info;

        let mut stream = NostrPaymentEventStream::new(keys, relays, pubkey);
        let cancel = stream.cancel_token();

        // Optional: you may expose cancel to caller, or use a timeout here.
        // tokio::spawn(async move { tokio::time::sleep(Duration::from_secs(120)).await; cancel.cancel(); });

        while let Some(item) = stream.next().await {
            match item {
                Ok(payload) => {
                    if !payment_request_mint_policy_accepts_mint(
                        &mints,
                        mint_preferred,
                        &payload.mint,
                    ) {
                        continue;
                    }

                    let token = crate::nuts::Token::new(
                        payload.mint.clone(),
                        payload.proofs,
                        payload.memo,
                        payload.unit.clone(),
                    );

                    // Get or create wallet for the token's mint
                    let unit = payload.unit.clone();
                    let wallet = match self.get_wallet(&payload.mint, &unit).await {
                        Ok(w) => w,
                        Err(_) => self.create_wallet(payload.mint.clone(), unit, None).await?,
                    };

                    // Receive using the individual wallet
                    let token_str = token.to_string();
                    let received = wallet.receive(&token_str, receive_options.clone()).await?;

                    // Stop after first successful receipt
                    cancel.cancel();
                    return Ok(received);
                }
                Err(_) => {
                    // Keep listening on parse errors; if you prefer fail-fast, return the error
                    continue;
                }
            }
        }

        // If stream ended without receiving a payment, return zero.
        Ok(Amount::ZERO)
    }

    /// Wait for a Nostr payment for the previously constructed PaymentRequest and receive it into the wallet.
    ///
    /// wasm32 fallback: Streams are not available; we await the first matching notification and process it.
    #[cfg(all(feature = "nostr", target_arch = "wasm32"))]
    pub async fn wait_for_nostr_payment(&self, info: NostrWaitInfo) -> Result<Amount, Error> {
        let NostrWaitInfo {
            keys,
            relays,
            pubkey,
            mints,
            mint_preferred,
            receive_options,
        } = info;

        let client = NostrClient::builder()
            .authenticator(SignerAuthenticator::new(keys.clone()))
            .build();

        for r in &relays {
            client
                .add_relay(r.clone())
                .capabilities(RelayCapabilities::READ)
                .await
                .map_err(|e| crate::error::Error::Custom(format!("Add relay {r}: {e}")))?;
        }

        client.connect().await;

        // Subscribe to events addressed to `pubkey`
        let filter = Filter::new().pubkey(pubkey).kind(Kind::GiftWrap);
        let mut notifications = client.notifications();
        client
            .subscribe(filter)
            .await
            .map_err(|e| crate::error::Error::Custom(format!("Subscribe: {e}")))?;

        // Await notifications until we successfully parse a payment payload and receive it
        while let Some(notification) = notifications.next().await {
            if let ClientNotification::Event { event, .. } = notification {
                match UnwrappedGift::from_gift_wrap(&keys, &event) {
                    Ok(unwrapped) => {
                        let rumor = unwrapped.rumor;
                        match crate::wallet::decode_payment_request_payload(rumor.content).await {
                            Ok(payload) => {
                                if !payment_request_mint_policy_accepts_mint(
                                    &mints,
                                    mint_preferred,
                                    &payload.mint,
                                ) {
                                    continue;
                                }

                                let token = crate::nuts::Token::new(
                                    payload.mint.clone(),
                                    payload.proofs,
                                    payload.memo,
                                    payload.unit.clone(),
                                );

                                // Get or create wallet for the token's mint
                                let unit = payload.unit.clone();
                                let wallet = match self.get_wallet(&payload.mint, &unit).await {
                                    Ok(w) => w,
                                    Err(_) => {
                                        self.create_wallet(payload.mint.clone(), unit, None).await?
                                    }
                                };

                                // Receive using the individual wallet
                                let token_str = token.to_string();
                                let received =
                                    wallet.receive(&token_str, receive_options.clone()).await?;

                                return Ok(received);
                            }
                            Err(_) => {
                                // Ignore malformed payloads and continue listening
                                continue;
                            }
                        }
                    }
                    Err(_) => {
                        // Ignore unwrap errors and continue listening
                        continue;
                    }
                }
            }
        }

        Ok(Amount::ZERO)
    }
}
