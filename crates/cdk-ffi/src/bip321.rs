//! BIP 321 payment instruction FFI bindings.
//!
//! Provides helpers to create and parse `bitcoin:` URIs containing Cashu
//! (`creq`), BOLT11 (`lightning`), BOLT12 (`lno`), and on-chain methods.

use cdk::wallet::bip321::Bip321UriBuilder;
use tracing::instrument;

use crate::error::FfiError;
use crate::types::bip321::{Bip321UriParams, BitcoinNetwork, ParsedPaymentInstruction};

/// Apply optional BOLT11 and BOLT12 parameters to a [`Bip321UriBuilder`].
pub(crate) fn apply_optional_lightning_methods(
    mut builder: Bip321UriBuilder,
    bolt11: Option<String>,
    bolt12: Option<String>,
) -> Bip321UriBuilder {
    if let Some(invoice) = bolt11 {
        builder = builder.with_bolt11_invoice(invoice);
    }
    if let Some(offer) = bolt12 {
        builder = builder.with_bolt12_offer(offer);
    }

    builder
}

/// Create a BIP 321 `bitcoin:` URI from raw string components.
///
/// Combines optional `creq`, `lightning`, and `lno` query parameters into a
/// single URI without requiring a `PaymentRequest` object.
///
/// ```text
/// val uri = createBip321Uri(
///     creq = "CREQB1...",
///     bolt11 = "lnbc100n1p...",
///     bolt12 = "lno1qgsq..."
/// )
/// // => "bitcoin:?creq=CREQB1...&lightning=lnbc100n1p...&lno=lno1qgsq..."
/// ```
#[uniffi::export]
pub fn create_bip321_uri(
    creq: Option<String>,
    bolt11: Option<String>,
    bolt12: Option<String>,
) -> String {
    let mut builder = Bip321UriBuilder::new();
    if let Some(creq) = creq {
        builder = builder.with_cashu_request_str(creq);
    }
    builder = apply_optional_lightning_methods(builder, bolt11, bolt12);
    builder.to_string()
}

/// Create a BIP 321 `bitcoin:` URI with an amount, description, Ark address or
/// custom query parameters.
///
/// Custom keys are case-insensitive and may repeat; their values are
/// percent-encoded with their case preserved. Returns an error if a custom key
/// is empty or is one that BIP 321 parsing already interprets, such as `amount`
/// or `creq`.
///
/// ```text
/// val uri = createBip321UriWithParams(
///     Bip321UriParams(
///         creq = "CREQB1...",
///         bolt11 = "lnbcrt...",
///         arkAddress = "tark1...",
///         amountSats = 330u
///     )
/// )
/// // => "BITCOIN:?AMOUNT=0.0000033&LIGHTNING=LNBCRT...&CREQ=CREQB1...&ARK=TARK1..."
/// ```
#[uniffi::export]
pub fn create_bip321_uri_with_params(params: Bip321UriParams) -> Result<String, FfiError> {
    let mut builder =
        apply_optional_lightning_methods(Bip321UriBuilder::new(), params.bolt11, params.bolt12);
    if let Some(creq) = params.creq {
        builder = builder.with_cashu_request_str(creq);
    }
    if let Some(address) = params.onchain_address {
        builder = builder.with_onchain_address(address);
    }
    if let Some(address) = params.ark_address {
        builder = builder.with_ark_address(&address);
    }
    if let Some(amount_sats) = params.amount_sats {
        builder = builder.with_amount_sats(amount_sats);
    }
    if let Some(label) = params.label {
        builder = builder.with_label(label);
    }
    if let Some(message) = params.message {
        builder = builder.with_message(message);
    }
    for param in params.query_params {
        builder = builder.with_query_param(&param.key, param.value)?;
    }

    Ok(builder.to_string())
}

/// Parse a BIP 321 `bitcoin:` URI or standalone payment instruction string,
/// validating on-chain addresses against the given [`bitcoin::Network`].
///
/// Returns a [`ParsedPaymentInstruction`] from a BIP 321 URI or standalone
/// payment string (Cashu, BOLT11, BOLT12, or on-chain address).
///
/// ```text
/// val parsed = parseBip321PaymentInstruction(
///     "bitcoin:?creq=CREQB1...&lightning=lnbc100n1p...",
///     Network.BITCOIN
/// )
/// // parsed.cashuRequests and parsed.bolt11Invoices are populated when present
/// ```
#[uniffi::export(async_runtime = "tokio")]
#[instrument(skip_all)]
pub async fn parse_bip321_payment_instruction(
    instruction: String,
    network: BitcoinNetwork,
) -> Result<ParsedPaymentInstruction, FfiError> {
    let parsed =
        cdk::wallet::bip321::parse_payment_instruction(&instruction, network.into()).await?;
    Ok(parsed.into())
}

/// Resolve a BIP353 human-readable address into a parsed payment instruction.
///
/// This uses the wallet's configured connector to resolve the address, then parses the resolved
/// `bitcoin:` URI into a [`ParsedPaymentInstruction`] so callers can inspect the available
/// methods before deciding how to pay or whether a BIP353 melt is possible.
///
/// The `network` parameter controls which on-chain address prefixes are accepted
/// in the resolved URI.
#[cfg(all(feature = "bip353", not(target_arch = "wasm32")))]
#[uniffi::export(async_runtime = "tokio")]
#[instrument(skip_all)]
pub async fn resolve_bip353_payment_instruction(
    wallet: std::sync::Arc<crate::wallet::Wallet>,
    address: String,
    network: BitcoinNetwork,
) -> Result<ParsedPaymentInstruction, FfiError> {
    let client = wallet.inner().mint_connector();
    let parsed =
        cdk::wallet::resolve_bip353_payment_instruction(&client, &address, network.into()).await?;
    Ok(parsed.into())
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;
    use crate::types::bip321::Bip321QueryParam;

    const TEST_CREQ: &str = "CREQB1QYQQWER9D4HNZV3NQGQQSQQQQQQQQQQRAQPSQQGQQSQQZQG9QQVXSAR5WPEN5TE0D45KUAPWV4UXZMTSD3JJUCM0D5RQQRJRDANXVET9YPCXZ7TDV4H8GXHR3TQ";
    const TEST_BOLT11: &str = "lnbc100n1ptest";

    fn assert_uri_prefix(uri: &str) {
        assert!(uri.starts_with("BITCOIN:?"));
    }

    #[test]
    fn test_create_bip321_uri_cashu_and_bolt11() {
        let uri = create_bip321_uri(
            Some(TEST_CREQ.to_string()),
            Some(TEST_BOLT11.to_string()),
            None,
        );

        assert_uri_prefix(&uri);
        assert!(uri.contains(&format!("CREQ={TEST_CREQ}")));
        assert!(uri.contains(&format!("LIGHTNING={}", TEST_BOLT11.to_ascii_uppercase())));
    }

    #[test]
    fn test_create_bip321_uri_cashu_only() {
        let uri = create_bip321_uri(Some(TEST_CREQ.to_string()), None, None);

        assert_uri_prefix(&uri);
        assert!(uri.contains("CREQ="));
        assert!(!uri.contains("LIGHTNING="));
        assert!(!uri.contains("LNO="));
    }

    #[test]
    fn test_create_bip321_uri_bolt11_only() {
        let uri = create_bip321_uri(None, Some(TEST_BOLT11.to_string()), None);

        assert_uri_prefix(&uri);
        assert!(uri.contains(&format!("LIGHTNING={}", TEST_BOLT11.to_ascii_uppercase())));
        assert!(!uri.contains("CREQ="));
    }

    #[test]
    fn test_create_bip321_uri_all_methods() {
        let bolt12 = "lno1qgsqtest";

        let uri = create_bip321_uri(
            Some(TEST_CREQ.to_string()),
            Some(TEST_BOLT11.to_string()),
            Some(bolt12.to_string()),
        );

        assert_uri_prefix(&uri);
        assert!(uri.contains("CREQ="));
        assert!(uri.contains("LIGHTNING="));
        assert!(uri.contains("LNO="));
    }

    #[test]
    fn test_create_bip321_uri_empty() {
        let uri = create_bip321_uri(None, None, None);
        assert_eq!(uri, "BITCOIN:");
    }

    #[test]
    fn test_create_bip321_uri_preserves_base64_cashu_request() {
        let creq = cdk::nuts::PaymentRequest::from_str(TEST_CREQ)
            .expect("should parse test request")
            .to_string();
        assert!(creq.starts_with("creqA"));

        let uri = create_bip321_uri(Some(creq.clone()), None, None);

        assert!(uri.contains(creq.trim_end_matches('=')));
    }

    #[tokio::test]
    async fn test_create_bip321_uri_with_params_roundtrip() {
        let addr = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq";
        let custom = Bip321QueryParam {
            key: "x-note".to_string(),
            value: "Aa b".to_string(),
        };
        let uri = create_bip321_uri_with_params(Bip321UriParams {
            creq: Some(TEST_CREQ.to_string()),
            bolt11: None,
            bolt12: None,
            onchain_address: Some(addr.to_string()),
            ark_address: Some("tark1test".to_string()),
            amount_sats: Some(1000),
            label: Some("Shop".to_string()),
            message: Some("Coffee to go".to_string()),
            query_params: vec![custom.clone()],
        })
        .expect("valid params");

        assert_eq!(
            uri,
            format!(
                "BITCOIN:{}?AMOUNT=0.00001&LABEL=SHOP&MESSAGE=COFFEE%20TO%20GO&CREQ={TEST_CREQ}&ARK=TARK1TEST&X-NOTE=Aa%20b",
                addr.to_ascii_uppercase()
            )
        );

        let parsed = parse_bip321_payment_instruction(uri, BitcoinNetwork::Bitcoin)
            .await
            .expect("should parse created URI");
        assert_eq!(
            parsed.query_params,
            vec![
                Bip321QueryParam {
                    key: "ark".to_string(),
                    value: "TARK1TEST".to_string(),
                },
                custom,
            ]
        );
    }

    #[test]
    fn test_create_bip321_uri_with_params_rejects_reserved_key() {
        let result = create_bip321_uri_with_params(Bip321UriParams {
            query_params: vec![Bip321QueryParam {
                key: "Amount".to_string(),
                value: "1".to_string(),
            }],
            ..Default::default()
        });
        assert!(result.is_err());
    }
}
