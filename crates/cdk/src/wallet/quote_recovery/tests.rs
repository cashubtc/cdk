use std::sync::Arc;

use cdk_common::database::WalletDatabase;
use serde_json::json;

use super::*;
use crate::wallet::test_utils::{test_mint_info, MockMintConnector};
use crate::wallet::WalletBuilder;

const SEED: [u8; 64] = [17; 64];

fn page(id: &str, lock: PublicKey, next: Option<&str>) -> Value {
    json!({
        "quotes": [{
            "quote": id, "request": "fixture", "amount": 10, "unit": "sat",
            "amount_paid": 10, "amount_issued": 0, "updated_at": 1, "pubkey": lock,
        }],
        "next_cursor": next,
    })
}

fn decode(value: Value) -> Result<QuoteLookupPage, Error> {
    decode_lookup_page(
        &PaymentMethod::BOLT11,
        &serde_json::to_vec(&value).unwrap(),
        2,
    )
}

#[test]
fn quote_lookup_wallet_checks_explicit_wire_fields() {
    let lock = SecretKey::generate().public_key();
    for missing in ["amount_paid", "amount_issued", "updated_at", "pubkey"] {
        let mut value = page("first", lock, None);
        value["quotes"][0].as_object_mut().unwrap().remove(missing);
        assert!(decode(value).is_err());
    }
    let mut wrong_method = page("first", lock, None);
    wrong_method["quotes"][0]["method"] = json!("bolt12");
    assert!(decode(wrong_method).is_err());
    let mut missing_cursor = page("first", lock, None);
    missing_cursor
        .as_object_mut()
        .unwrap()
        .remove("next_cursor");
    assert!(decode(missing_cursor).is_err());
}

#[test]
fn quote_lookup_wallet_matches_full_width_derivation_vector() {
    let identity =
        PublicKey::from_hex("0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798")
            .unwrap();
    let key = crate::nuts::nut13::derive_v3_quote_lock_key(&SEED, &identity, u64::MAX).unwrap();
    assert_eq!(
        key.to_secret_hex(),
        "532cd4476ddcc00e6753d74cdd49455a65bdc86da3505fcf1845c84e15147c1d"
    );
}

#[tokio::test]
async fn quote_lookup_wallet_restarts_expired_cursor_and_rejects_invalid_page() {
    let lock = crate::nuts::nut20::derive_quote_locking_key(&SEED, 0)
        .unwrap()
        .public_key();
    let wrong_lock = SecretKey::generate().public_key();
    let identity = SecretKey::generate().public_key();
    let mut info = test_mint_info();
    info.pubkey = Some(identity);
    info.time = None;
    info.nuts.nutxx = Some(nutxx::Settings {
        supported: true,
        max_pubkeys: 2,
        max_page_size: 2,
    });
    let connector = Arc::new(MockMintConnector::new());
    connector.set_mint_info_response(Ok(info));
    let short = page("first", lock, Some("cursor"));
    let mut invalid = page("second", lock, None);
    invalid["quotes"]
        .as_array_mut()
        .unwrap()
        .push(page("third", wrong_lock, None)["quotes"][0].clone());
    connector.lookup_pages.lock().unwrap().extend([
        decode(short.clone()),
        Err(Error::QuoteLookup(nutxx::Error::TimestampOutsideWindow)),
        Err(Error::InvalidMintQuoteLookupCursor),
        decode(short),
        decode(invalid),
    ]);
    let store = Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap());
    let mut wallet = WalletBuilder::new()
        .seed(SEED)
        .unit(CurrencyUnit::Sat)
        .mint_url("https://example.com".parse().unwrap())
        .localstore(store.clone())
        .build()
        .unwrap();
    wallet.set_client(connector.clone());
    let request = QuoteRecoveryRequest {
        method: PaymentMethod::BOLT11,
        counters: 0..1,
        derivation: QuoteKeyDerivation::Nut20,
        batch_size: None,
        page_size: None,
        only_mintable: false,
        import: true,
        cancellation: None,
    };
    let report = wallet.recover_mint_quotes(request.clone()).await.unwrap();
    assert_eq!(report.next_counter, 0);
    assert_eq!(
        report.stopped.as_deref(),
        Some("Invalid mint quote lookup page")
    );
    assert_eq!(report.quotes.len(), 1);
    assert_eq!(store.get_mint_quotes().await.unwrap().len(), 1);
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let cancelled = wallet
        .recover_mint_quotes(QuoteRecoveryRequest {
            cancellation: Some(cancellation),
            ..request
        })
        .await
        .unwrap();
    assert_eq!(cancelled.next_counter, 0);
    assert_eq!(
        cancelled.stopped.as_deref(),
        Some("Quote recovery cancelled")
    );
    let requests = connector.lookup_requests.lock().unwrap();
    let cursors: Vec<_> = requests
        .iter()
        .map(|request| request.cursor.as_deref())
        .collect();
    assert_eq!(
        cursors,
        [None, Some("cursor"), Some("cursor"), None, Some("cursor")]
    );
    assert!(requests
        .iter()
        .all(|request| request.pubkeys == [lock.to_string()]));
}
