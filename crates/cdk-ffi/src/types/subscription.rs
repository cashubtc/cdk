//! Subscription-related FFI types
use std::sync::Arc;

use cdk::event::MintEvent;
use cdk::nuts::NotificationPayload as CdkNotificationPayload;
use serde::{Deserialize, Serialize};

use super::proof::ProofStateUpdate;
use super::quote::{
    MeltQuoteBolt11Response, MeltQuoteBolt12Response, MeltQuoteCustomResponse,
    MeltQuoteOnchainResponse, MintQuoteBolt11Response, MintQuoteBolt12Response,
    MintQuoteCustomResponse, MintQuoteOnchainResponse,
};
use crate::error::FfiError;

/// FFI-compatible SubscriptionKind
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
pub enum SubscriptionKind {
    /// Bolt 11 Melt Quote
    Bolt11MeltQuote,
    /// Bolt 11 Mint Quote
    Bolt11MintQuote,
    /// Bolt 12 Mint Quote
    Bolt12MintQuote,
    /// Bolt 12 Melt Quote
    Bolt12MeltQuote,
    /// Onchain Mint Quote
    OnchainMintQuote,
    /// Onchain Melt Quote
    OnchainMeltQuote,
    /// Proof State
    ProofState,
    /// Custom subscription kind
    Custom {
        /// Full NUT-17 kind, such as `arkoor_mint_quote`
        kind: String,
    },
}

impl From<SubscriptionKind> for cdk::nuts::nut17::Kind {
    fn from(kind: SubscriptionKind) -> Self {
        match kind {
            SubscriptionKind::Bolt11MeltQuote => cdk::nuts::nut17::Kind::Bolt11MeltQuote,
            SubscriptionKind::Bolt11MintQuote => cdk::nuts::nut17::Kind::Bolt11MintQuote,
            SubscriptionKind::Bolt12MintQuote => cdk::nuts::nut17::Kind::Bolt12MintQuote,
            SubscriptionKind::Bolt12MeltQuote => cdk::nuts::nut17::Kind::Bolt12MeltQuote,
            SubscriptionKind::OnchainMintQuote => cdk::nuts::nut17::Kind::OnchainMintQuote,
            SubscriptionKind::OnchainMeltQuote => cdk::nuts::nut17::Kind::OnchainMeltQuote,
            SubscriptionKind::ProofState => cdk::nuts::nut17::Kind::ProofState,
            SubscriptionKind::Custom { kind } => cdk::nuts::nut17::Kind::Custom(kind),
        }
    }
}

impl From<cdk::nuts::nut17::Kind> for SubscriptionKind {
    fn from(kind: cdk::nuts::nut17::Kind) -> Self {
        match kind {
            cdk::nuts::nut17::Kind::Bolt11MeltQuote => SubscriptionKind::Bolt11MeltQuote,
            cdk::nuts::nut17::Kind::Bolt11MintQuote => SubscriptionKind::Bolt11MintQuote,
            cdk::nuts::nut17::Kind::Bolt12MintQuote => SubscriptionKind::Bolt12MintQuote,
            cdk::nuts::nut17::Kind::Bolt12MeltQuote => SubscriptionKind::Bolt12MeltQuote,
            cdk::nuts::nut17::Kind::OnchainMintQuote => SubscriptionKind::OnchainMintQuote,
            cdk::nuts::nut17::Kind::OnchainMeltQuote => SubscriptionKind::OnchainMeltQuote,
            cdk::nuts::nut17::Kind::ProofState => SubscriptionKind::ProofState,
            cdk::nuts::nut17::Kind::Custom(kind) => SubscriptionKind::Custom { kind },
        }
    }
}

/// FFI-compatible SubscribeParams
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct SubscribeParams {
    /// Subscription kind
    pub kind: SubscriptionKind,
    /// Filters
    pub filters: Vec<String>,
    /// Subscription ID (optional, will be generated if not provided)
    pub id: Option<String>,
}

impl From<SubscribeParams> for cdk::nuts::nut17::Params<Arc<String>> {
    fn from(params: SubscribeParams) -> Self {
        let sub_id = params.id.unwrap_or_else(|| {
            // Generate a random ID
            uuid::Uuid::new_v4().to_string()
        });

        cdk::nuts::nut17::Params {
            kind: params.kind.into(),
            filters: params.filters,
            id: Arc::new(sub_id),
        }
    }
}

impl SubscribeParams {
    /// Convert SubscribeParams to JSON string
    pub fn to_json(&self) -> Result<String, FfiError> {
        Ok(serde_json::to_string(self)?)
    }
}

/// Decode SubscribeParams from JSON string
#[uniffi::export]
pub fn decode_subscribe_params(json: String) -> Result<SubscribeParams, FfiError> {
    Ok(serde_json::from_str(&json)?)
}

/// Encode SubscribeParams to JSON string
#[uniffi::export]
pub fn encode_subscribe_params(params: SubscribeParams) -> Result<String, FfiError> {
    Ok(serde_json::to_string(&params)?)
}

/// FFI-compatible active wallet subscription.
///
/// Subscriptions may keep polling or receiving network events while callers
/// wait for notifications. Mobile hosts should cancel, drop, or stop waiting on
/// subscriptions during app background transitions when background network or
/// storage activity is not desired.
#[derive(uniffi::Object)]
pub struct ActiveSubscription {
    inner: std::sync::Arc<tokio::sync::Mutex<cdk::wallet::subscription::ActiveSubscription>>,
    pub sub_id: String,
}

impl ActiveSubscription {
    pub(crate) fn new(
        inner: cdk::wallet::subscription::ActiveSubscription,
        sub_id: String,
    ) -> Self {
        Self {
            inner: std::sync::Arc::new(tokio::sync::Mutex::new(inner)),
            sub_id,
        }
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl ActiveSubscription {
    /// Get the subscription ID
    pub fn id(&self) -> String {
        self.sub_id.clone()
    }

    /// Receive the next notification.
    ///
    /// This waits for subscription activity. Mobile hosts should stop waiting or
    /// cancel the subscription during app background transitions unless
    /// background network activity is intended.
    pub async fn recv(&self) -> Result<NotificationPayload, FfiError> {
        let mut guard = self.inner.lock().await;
        guard
            .recv()
            .await
            .ok_or_else(|| FfiError::internal("Subscription closed"))
            .map(Into::into)
    }

    /// Try to receive a notification without blocking.
    ///
    /// Mobile hosts should still cancel or drop the subscription during app
    /// background transitions when background network activity is not desired.
    pub async fn try_recv(&self) -> Result<Option<NotificationPayload>, FfiError> {
        let mut guard = self.inner.lock().await;
        Ok(guard.try_recv().map(Into::into))
    }
}

/// FFI-compatible NotificationPayload
#[derive(Debug, Clone, uniffi::Enum)]
pub enum NotificationPayload {
    /// Proof state update
    ProofState { proof_states: Vec<ProofStateUpdate> },
    /// Mint quote update
    MintQuoteUpdate { quote: MintQuoteBolt11Response },
    /// Melt quote update
    MeltQuoteUpdate { quote: MeltQuoteBolt11Response },
    /// Onchain mint quote update
    MintQuoteOnchainUpdate { quote: MintQuoteOnchainResponse },
    /// Onchain melt quote update
    MeltQuoteOnchainUpdate { quote: MeltQuoteOnchainResponse },
    /// BOLT12 mint quote update
    MintQuoteBolt12Update { quote: MintQuoteBolt12Response },
    /// BOLT12 melt quote update
    MeltQuoteBolt12Update { quote: MeltQuoteBolt12Response },
    /// Custom mint quote update
    MintQuoteCustomUpdate {
        /// Payment method name, such as `arkoor`
        method: String,
        /// Updated mint quote
        quote: MintQuoteCustomResponse,
    },
    /// Custom melt quote update
    MeltQuoteCustomUpdate {
        /// Payment method name, such as `arkoor`
        method: String,
        /// Updated melt quote
        quote: MeltQuoteCustomResponse,
    },
}

impl From<MintEvent<String>> for NotificationPayload {
    fn from(event: MintEvent<String>) -> Self {
        match event.into_inner() {
            CdkNotificationPayload::ProofState(state) => Self::ProofState {
                proof_states: vec![state.into()],
            },
            CdkNotificationPayload::MintQuoteBolt11Response(quote) => Self::MintQuoteUpdate {
                quote: quote.into(),
            },
            CdkNotificationPayload::MeltQuoteBolt11Response(quote) => Self::MeltQuoteUpdate {
                quote: quote.into(),
            },
            CdkNotificationPayload::MintQuoteOnchainResponse(quote) => {
                Self::MintQuoteOnchainUpdate {
                    quote: quote.into(),
                }
            }
            CdkNotificationPayload::MeltQuoteOnchainResponse(quote) => {
                Self::MeltQuoteOnchainUpdate {
                    quote: quote.into(),
                }
            }
            CdkNotificationPayload::MintQuoteBolt12Response(quote) => Self::MintQuoteBolt12Update {
                quote: quote.into(),
            },
            CdkNotificationPayload::MeltQuoteBolt12Response(quote) => Self::MeltQuoteBolt12Update {
                quote: quote.into(),
            },
            CdkNotificationPayload::CustomMintQuoteResponse(method, quote) => {
                Self::MintQuoteCustomUpdate {
                    method,
                    quote: quote.into(),
                }
            }
            CdkNotificationPayload::CustomMeltQuoteResponse(method, quote) => {
                Self::MeltQuoteCustomUpdate {
                    method,
                    quote: quote.into(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;
    use crate::types::{CurrencyUnit, PaymentMethod, QuoteState};

    const PUBKEY: &str = "03d56ce4e446a85bbdaa547b4ec2b073d40ff802831352b8272b7dd7a4de5a7cac";
    const KEYSET_ID: &str = "009a1f293253e41e";

    fn quote_notification(kind: &str, payload: Value) -> NotificationPayload {
        let event: MintEvent<String> =
            serde_json::from_value(json!({ "kind": kind, "payload": payload })).unwrap();
        event.into()
    }

    #[test]
    fn custom_subscription_params_preserve_the_full_kind() {
        let kind = cdk::nuts::nut17::Kind::Custom("arkoor_mint_quote".to_string());
        let params = SubscribeParams {
            kind: kind.clone().into(),
            filters: vec!["quote-id".to_string()],
            id: Some("subscription-id".to_string()),
        };
        let params = decode_subscribe_params(encode_subscribe_params(params).unwrap()).unwrap();
        let params: cdk::nuts::nut17::Params<Arc<String>> = params.into();

        assert_eq!(params.kind, kind);
        assert_eq!(params.filters, ["quote-id"]);
        assert_eq!(params.id.as_str(), "subscription-id");
        assert_eq!(
            serde_json::to_value(params).unwrap()["kind"],
            "arkoor_mint_quote"
        );
    }

    #[test]
    fn custom_mint_notification_preserves_method_and_extra() {
        let payload = quote_notification(
            "arkoor_mint_quote",
            json!({
                "quote": "custom-mint-id",
                "request": "arkoor-request",
                "unit": "sat",
                "amount_paid": 12,
                "amount_issued": 4,
                "updated_at": 100,
                "note": "mint-specific"
            }),
        );

        let NotificationPayload::MintQuoteCustomUpdate { method, quote } = payload else {
            panic!("expected a custom mint quote update");
        };
        assert_eq!(method, "arkoor");
        assert_eq!(quote.method, PaymentMethod::Custom { method });
        assert_eq!(quote.quote, "custom-mint-id");
        assert_eq!(quote.amount_paid.value, 12);
        assert_eq!(quote.amount_issued.value, 4);
        assert_eq!(quote.updated_at, 100);
        assert_eq!(
            serde_json::from_str::<Value>(&quote.extra.unwrap()).unwrap(),
            json!({ "note": "mint-specific" })
        );
    }

    #[test]
    fn custom_melt_notification_preserves_method_extra_and_change() {
        let payload = quote_notification(
            "arkoor_melt_quote",
            json!({
                "quote": "custom-melt-id",
                "amount": 12,
                "fee_reserve": 2,
                "state": "PAID",
                "expiry": 100,
                "payment_preimage": "custom-payment-proof",
                "change": [{ "id": KEYSET_ID, "amount": 1, "C_": PUBKEY }],
                "note": "melt-specific"
            }),
        );

        let NotificationPayload::MeltQuoteCustomUpdate { method, quote } = payload else {
            panic!("expected a custom melt quote update");
        };
        assert_eq!(method, "arkoor");
        assert_eq!(quote.method, PaymentMethod::Custom { method });
        assert_eq!(quote.quote, "custom-melt-id");
        assert_eq!(quote.state, QuoteState::Paid);
        assert_eq!(quote.fee_reserve.unwrap().value, 2);
        assert_eq!(quote.payment_proof.as_deref(), Some("custom-payment-proof"));
        let change = quote.change.unwrap();
        let [signature] = change.as_slice() else {
            panic!("expected one change signature");
        };
        assert_eq!(signature.amount.value, 1);
        assert_eq!(signature.keyset_id, KEYSET_ID);
        assert_eq!(signature.c, PUBKEY);
        assert_eq!(
            serde_json::from_str::<Value>(&quote.extra.unwrap()).unwrap(),
            json!({ "note": "melt-specific" })
        );
    }

    #[test]
    fn bolt12_mint_notification_preserves_quote_fields() {
        let payload = quote_notification(
            "bolt12_mint_quote",
            json!({
                "quote": "bolt12-mint-id",
                "request": "lno1...",
                "unit": "sat",
                "pubkey": PUBKEY,
                "amount_paid": 12,
                "amount_issued": 4,
                "updated_at": 100
            }),
        );

        let NotificationPayload::MintQuoteBolt12Update { quote } = payload else {
            panic!("expected a BOLT12 mint quote update");
        };
        assert_eq!(quote.quote, "bolt12-mint-id");
        assert_eq!(quote.request, "lno1...");
        assert_eq!(quote.method, PaymentMethod::Bolt12);
        assert_eq!(quote.unit, CurrencyUnit::Sat);
        assert_eq!(quote.pubkey, PUBKEY);
        assert!(quote.amount.is_none());
        assert_eq!(quote.amount_paid.value, 12);
        assert_eq!(quote.amount_issued.value, 4);
        assert_eq!(quote.updated_at, 100);
    }

    #[test]
    fn bolt12_melt_notification_preserves_change_signatures() {
        let dleq_e = "01".repeat(32);
        let dleq_s = "02".repeat(32);
        let payload = quote_notification(
            "bolt12_melt_quote",
            json!({
                "quote": "bolt12-melt-id",
                "amount": 12,
                "fee_reserve": 2,
                "state": "PAID",
                "expiry": 100,
                "payment_preimage": "bolt12-payment-proof",
                "change": [{
                    "id": KEYSET_ID,
                    "amount": 1,
                    "C_": PUBKEY,
                    "dleq": { "e": dleq_e, "s": dleq_s }
                }]
            }),
        );

        let NotificationPayload::MeltQuoteBolt12Update { quote } = payload else {
            panic!("expected a BOLT12 melt quote update");
        };
        assert_eq!(quote.quote, "bolt12-melt-id");
        assert_eq!(quote.method, PaymentMethod::Bolt12);
        assert_eq!(quote.state, QuoteState::Paid);
        assert_eq!(quote.fee_reserve.value, 2);
        assert_eq!(quote.payment_proof.as_deref(), Some("bolt12-payment-proof"));
        assert!(quote.request.is_none());
        assert!(quote.unit.is_none());
        let change = quote.change.unwrap();
        let [signature] = change.as_slice() else {
            panic!("expected one change signature");
        };
        assert_eq!(signature.amount.value, 1);
        assert_eq!(signature.keyset_id, KEYSET_ID);
        assert_eq!(signature.c, PUBKEY);
        let dleq = signature.dleq.as_ref().unwrap();
        assert_eq!(dleq.e, dleq_e);
        assert_eq!(dleq.s, dleq_s);
    }
}
