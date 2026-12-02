//! Invoice and offer decoding utilities
//!
//! Provides standalone functions to decode bolt11 invoices and bolt12 offers
//! without requiring a wallet instance or creating melt quotes.

use std::str::FromStr;

use bitcoin::hashes::{sha256, Hash};
use bitcoin::hex::FromHex;
use lightning::offers::offer::Offer;
use lightning_invoice::Bolt11Invoice;

use crate::error::Error;

/// Type of Lightning payment request
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PaymentType {
    /// Bolt11 invoice
    Bolt11,
    /// Bolt12 offer
    Bolt12,
}

/// Decoded invoice or offer information
#[derive(Debug, Clone)]
pub struct DecodedInvoice {
    /// Type of payment request (Bolt11 or Bolt12)
    pub payment_type: PaymentType,
    /// Amount in millisatoshis, if specified
    pub amount_msat: Option<u64>,
    /// Expiry timestamp (Unix timestamp), if specified
    pub expiry: Option<u64>,
    /// Description or offer description, if specified
    pub description: Option<String>,
    /// BOLT11 payment hash as lowercase hex. BOLT12 offers have no payment hash.
    pub payment_hash: Option<String>,
}

/// Decode a bolt11 invoice or bolt12 offer from a string
///
/// This function attempts to parse the input as a bolt11 invoice first,
/// then as a bolt12 offer if bolt11 parsing fails.
///
/// # Arguments
///
/// * `invoice_str` - The invoice or offer string to decode
///
/// # Returns
///
/// * `Ok(DecodedInvoice)` - Successfully decoded invoice/offer information
/// * `Err(Error)` - Failed to parse as either bolt11 or bolt12
///
/// # Example
///
/// ```ignore
/// let decoded = decode_invoice("lnbc...")?;
/// match decoded.payment_type {
///     PaymentType::Bolt11 => println!("Bolt11 invoice"),
///     PaymentType::Bolt12 => println!("Bolt12 offer"),
/// }
/// ```
pub fn decode_invoice(invoice_str: &str) -> Result<DecodedInvoice, Error> {
    // Try to parse as Bolt11 first
    if let Ok(invoice) = Bolt11Invoice::from_str(invoice_str) {
        let amount_msat = invoice.amount_milli_satoshis();

        let expiry = invoice.expires_at().map(|duration| duration.as_secs());

        let description = match invoice.description() {
            lightning_invoice::Bolt11InvoiceDescriptionRef::Direct(desc) => Some(desc.to_string()),
            lightning_invoice::Bolt11InvoiceDescriptionRef::Hash(hash) => {
                Some(format!("Hash: {}", hash.0))
            }
        };

        return Ok(DecodedInvoice {
            payment_type: PaymentType::Bolt11,
            amount_msat,
            expiry,
            description,
            payment_hash: Some(invoice.payment_hash().to_string()),
        });
    }

    // Try to parse as Bolt12
    if let Ok(offer) = Offer::from_str(invoice_str) {
        let amount_msat = offer.amount().and_then(|amount| {
            // Bolt12 amounts can be in different currencies
            // For now, we only extract if it's in Bitcoin (millisatoshis)
            match amount {
                lightning::offers::offer::Amount::Bitcoin { amount_msats } => Some(amount_msats),
                _ => None,
            }
        });

        let expiry = offer.absolute_expiry().map(|duration| duration.as_secs());

        let description = offer.description().map(|d| d.to_string());

        return Ok(DecodedInvoice {
            payment_type: PaymentType::Bolt12,
            amount_msat,
            expiry,
            description,
            payment_hash: None,
        });
    }

    // If both parsing attempts failed
    Err(Error::InvalidInvoice)
}

/// Check whether a hex-encoded 32-byte preimage matches a BOLT11 invoice.
///
/// Returns `Ok(false)` for a malformed or mismatched preimage, and
/// [`Error::InvalidInvoice`] if the input is not a valid BOLT11 invoice.
pub fn verify_bolt11_preimage(invoice_str: &str, preimage_hex: &str) -> Result<bool, Error> {
    let invoice = Bolt11Invoice::from_str(invoice_str).map_err(|_| Error::InvalidInvoice)?;
    let Ok(preimage) = <[u8; 32]>::from_hex(preimage_hex) else {
        return Ok(false);
    };

    Ok(sha256::Hash::hash(&preimage) == *invoice.payment_hash())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bitcoin::secp256k1::{Secp256k1, SecretKey};
    use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};

    use super::*;

    const BOLT12_OFFER: &str = "lno1zcss9mk8y3wkklfvevcrszlmu23kfrxh49px20665dqwmn4p72pksese";

    #[test]
    fn test_decode_bolt11() {
        // This is a valid bolt11 invoice for 100 sats
        let bolt11 = "lnbc1u1p53kkd9pp5ve8pd9zr60yjyvs6tn77mndavzrl5lwd2gx5hk934f6q8jwguzgsdqqcqzzsxqyz5vqrzjqvueefmrckfdwyyu39m0lf24sqzcr9vcrmxrvgfn6empxz7phrjxvrttncqq0lcqqyqqqqlgqqqqqqgq2qsp5482y73fxmlvg4t66nupdaph93h7dcmfsg2ud72wajf0cpk3a96rq9qxpqysgqujexd0l89u5dutn8hxnsec0c7jrt8wz0z67rut0eah0g7p6zhycn2vff0ts5vwn2h93kx8zzqy3tzu4gfhkya2zpdmqelg0ceqnjztcqma65pr";

        let result = decode_invoice(bolt11);
        assert!(result.is_ok());

        let decoded = result.unwrap();
        assert_eq!(decoded.payment_type, PaymentType::Bolt11);
        assert_eq!(decoded.amount_msat, Some(100000));
        assert_eq!(
            decoded.payment_hash.as_deref(),
            Some("664e169443d3c922321a5cfdedcdbd6087fa7dcd520d4bd8b1aa7403c9c8e091")
        );
    }

    #[test]
    fn test_decode_bolt12_offer_has_no_payment_hash() {
        let decoded = decode_invoice(BOLT12_OFFER).unwrap();
        assert_eq!(decoded.payment_type, PaymentType::Bolt12);
        assert_eq!(decoded.payment_hash, None);
    }

    #[test]
    fn test_verify_bolt11_preimage_on_mainnet_and_regtest() {
        const PAYMENT_HASH: &str =
            "9a2db2e23f1504cd056606553ac049c5e718e8f9ce9233876df1a7a1821af885";
        let signing_key = SecretKey::from_slice(&[42; 32]).unwrap();
        let secp = Secp256k1::new();

        for currency in [Currency::Bitcoin, Currency::Regtest] {
            let invoice = InvoiceBuilder::new(currency)
                .description("Preimage verification".to_string())
                .payment_hash(PAYMENT_HASH.parse().unwrap())
                .payment_secret(PaymentSecret([21; 32]))
                .duration_since_epoch(Duration::from_secs(1_700_000_000))
                .min_final_cltv_expiry_delta(18)
                .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &signing_key))
                .unwrap()
                .to_string();

            let decoded = decode_invoice(&invoice).unwrap();
            assert_eq!(decoded.payment_hash.as_deref(), Some(PAYMENT_HASH));
            assert!(verify_bolt11_preimage(&invoice, &"ab".repeat(32)).unwrap());
            assert!(verify_bolt11_preimage(&invoice, &"AB".repeat(32)).unwrap());
            assert!(!verify_bolt11_preimage(&invoice, &"cd".repeat(32)).unwrap());
            assert!(!verify_bolt11_preimage(&invoice, &"ab".repeat(31)).unwrap());
            assert!(!verify_bolt11_preimage(&invoice, &"zz".repeat(32)).unwrap());
        }
    }

    #[test]
    fn test_verify_bolt11_preimage_rejects_non_bolt11_requests() {
        for request in [BOLT12_OFFER, "invalid_string"] {
            assert!(matches!(
                verify_bolt11_preimage(request, &"ab".repeat(32)),
                Err(Error::InvalidInvoice)
            ));
        }
    }

    #[test]
    fn test_invalid_invoice() {
        let result = decode_invoice("invalid_string");
        assert!(result.is_err());
    }
}
