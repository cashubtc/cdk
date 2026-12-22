use bitcoin::secp256k1::Keypair;
use serde_json::json;

use super::*;
use crate::nuts::nut10::nutroot::{tweak, tweaked_secret_key};
use crate::nuts::{MintInfo, Nuts};

const NOW: u64 = 1_788_825_600;
const MINT: &str = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
const KEY_A: &str = "02f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9";
const KEY_B: &str = "03fff97bd5755eeea420453a14355235d382f6472f8568a18b2f057a1460297556";
const SIG_A: &str = "62729d674ebea7f5edce9d751e4777893ddad3e46e965f475ab2dd248648bf30116f22d812261727130463c97e8a2d1b83127318a759d0f6caac0da9f98a0bd1";
const SIG_A_BATCH: &str = "c97e102f913e81c27cb953e5ef2d3a6f6db942e55846972899f016e144828d83e8754e97caa64d99e7ccb556bc79eb7cff0e96734209bcad4768c9bdc31ba4c4";
const SIG_B_BATCH: &str = "92a1144d464817d94af5ae7d0d602abbf43cacbfb793e0ba5251d745f3345bf45f9dbbb3ed944c66231b02657862d92c5588faddf17a8d3fabc69c409f872683";

const SETTINGS: Settings = Settings {
    supported: true,
    max_pubkeys: 2,
    max_page_size: 2,
};

fn single() -> Value {
    json!({"pubkeys":[KEY_A],"pubkey_signatures":[SIG_A],"timestamp":NOW})
}

fn batch() -> Value {
    json!({
        "pubkeys":[KEY_A, KEY_B],
        "pubkey_signatures":[SIG_A_BATCH, SIG_B_BATCH],
        "timestamp":NOW,
        "only_mintable":true,
        "limit":1
    })
}

fn mint() -> PublicKey {
    PublicKey::from_hex(MINT).unwrap()
}

fn verify(body: Value, now: u64) -> Result<VerifiedLookup, Error> {
    SETTINGS.verify_request(body, &PaymentMethod::BOLT11, &mint(), now)
}

fn secret(last_byte: u8) -> SecretKey {
    let mut bytes = [0; 32];
    bytes[31] = last_byte;
    SecretKey::from_hex(hex::encode(bytes)).unwrap()
}

#[test]
fn published_signing_vectors() {
    // NUTs #459, tests/xx-tests.md at 14cde7d.
    let cases = [
        (
            single(),
            &[3][..],
            "f2005c010006626f6c7431310200210279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f817980300046a9f500004002102f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f905000100",
            "1398762f020bf14d9d726d06fc7fe61dbd14db50d82318471ba4f458dcbf99fc",
            "91a5fd9c3b5eb3ccda536583497afe1e391c366c19e776a59ed6270940d65796",
        ),
        (
            batch(),
            &[3, 6][..],
            "f2007d010006626f6c7431310200210279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f817980300046a9f500004004202f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f903fff97bd5755eeea420453a14355235d382f6472f8568a18b2f057a146029755605000101",
            "2e83d460c29371cbcd7b2ae7bc1801803a85276bb3bb03ba286d36664ded49e5",
            "80a4c0563662a4f2cda7c95f9d4f3070ac5f7347b029891cb212df87ae96ddf7",
        ),
    ];
    for (body, secret_bytes, container, request_digest, message) in cases {
        let verified = verify(body.clone(), NOW).unwrap();
        let record = lookup_record(
            &PaymentMethod::BOLT11,
            &mint(),
            NOW,
            &verified.pubkeys,
            verified.only_mintable,
        )
        .unwrap();
        assert_eq!(hex::encode(&record), container);
        assert_eq!(sha256::Hash::hash(&record).to_string(), request_digest);
        assert_eq!(hex::encode(lookup_digest(&record)), message);
        for (index, byte) in secret_bytes.iter().enumerate() {
            let key = secret(*byte);
            assert_eq!(key.public_key(), verified.pubkeys[index]);
            let keypair = Keypair::from_secret_key(&SECP256K1, key.as_secp256k1());
            let signature = SECP256K1.sign_schnorr_with_aux_rand(
                &Message::from_digest(lookup_digest(&record)),
                &keypair,
                &[0; 32],
            );
            assert_eq!(signature.to_string(), body["pubkey_signatures"][index]);
        }
        println!(
            "{} key(s): container {container}\nrequest digest {request_digest}\nmessage {message}",
            verified.pubkeys.len()
        );
    }
}

#[test]
fn timestamp_boundaries_and_errors() {
    for now in [NOW - 300, NOW + 300] {
        assert!(verify(single(), now).is_ok());
    }
    for now in [NOW - 301, NOW + 301, u64::MAX] {
        assert_eq!(verify(single(), now), Err(Error::TimestampOutsideWindow));
    }
    let mut body = single();
    body.as_object_mut().unwrap().remove("timestamp");
    assert_eq!(verify(body, NOW), Err(Error::MissingTimestamp));
    for timestamp in [json!(-1), json!(null), json!(1.5), json!("1788825600")] {
        let mut body = single();
        body["timestamp"] = timestamp;
        assert_eq!(verify(body, NOW), Err(Error::InvalidTimestamp));
    }
}

#[test]
fn signing_context_matches_the_request() {
    for (field, value) in [
        ("timestamp", json!(NOW + 1)),
        ("only_mintable", json!(false)),
        ("pubkeys", json!([format!("03{}", &KEY_A[2..]), KEY_B])),
        ("pubkey_signatures", json!([SIG_B_BATCH, SIG_A_BATCH])),
        ("pubkey_signatures", json!([SIG_A_BATCH, SIG_A_BATCH])),
    ] {
        let mut body = batch();
        body[field] = value;
        assert_eq!(verify(body, NOW), Err(Error::InvalidSignature), "{field}");
    }
    let mut reordered = batch();
    reordered["pubkeys"] = json!([KEY_B, KEY_A]);
    reordered["pubkey_signatures"] = json!([SIG_B_BATCH, SIG_A_BATCH]);
    assert_eq!(verify(reordered, NOW), Err(Error::InvalidSignature));
    let mut removed = batch();
    removed["pubkeys"] = json!([KEY_A]);
    removed["pubkey_signatures"] = json!([SIG_A_BATCH]);
    assert_eq!(verify(removed, NOW), Err(Error::InvalidSignature));
    let mut omitted = batch();
    omitted.as_object_mut().unwrap().remove("only_mintable");
    assert_eq!(verify(omitted, NOW), Err(Error::InvalidSignature));
    for (method, mint_key) in [
        (PaymentMethod::BOLT12, mint()),
        (PaymentMethod::BOLT11, secret(2).public_key()),
    ] {
        assert_eq!(
            SETTINGS.verify_request(batch(), &method, &mint_key, NOW),
            Err(Error::InvalidSignature)
        );
    }
}

#[test]
fn limits_cursors_and_hex_case() {
    let expected = verify(single(), NOW).unwrap();
    assert_eq!(expected.limit, 2);
    assert!(!expected.only_mintable);
    assert_eq!(expected.cursor, None);

    let mut body = single();
    body["pubkeys"] = json!([KEY_A.to_uppercase()]);
    body["pubkey_signatures"] = json!([SIG_A.to_uppercase()]);
    body["only_mintable"] = json!(false);
    body["cursor"] = json!(null);
    body["limit"] = json!(u64::MAX);
    assert_eq!(verify(body, NOW).unwrap(), expected);

    let mut body = batch();
    assert_eq!(verify(body.clone(), NOW).unwrap().limit, 1);
    body["limit"] = json!(2);
    body["cursor"] = json!("opaque-cursor");
    let verified = verify(body, NOW).unwrap();
    assert_eq!(verified.limit, 2);
    assert_eq!(verified.cursor.as_deref(), Some("opaque-cursor"));
}

#[test]
fn validates_the_whole_batch() {
    for (field, value) in [
        ("pubkeys", json!([])),
        ("pubkey_signatures", json!([])),
        ("pubkey_signatures", json!([SIG_A_BATCH])),
        (
            "pubkey_signatures",
            json!([SIG_A_BATCH, {"signatures":[SIG_B_BATCH]}]),
        ),
        ("only_mintable", json!(null)),
        ("only_mintable", json!(1)),
        ("limit", json!(null)),
        ("limit", json!(0)),
        ("limit", json!(-1)),
        ("limit", json!(1.5)),
        ("limit", json!("2")),
        ("cursor", json!(false)),
    ] {
        let mut body = batch();
        body[field] = value;
        assert_eq!(verify(body, NOW), Err(Error::InvalidRequest), "{field}");
    }

    for bad_key in [
        &KEY_B[2..],
        "not-hex",
        "02ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    ] {
        let mut body = batch();
        body["pubkeys"][1] = json!(bad_key);
        assert_eq!(verify(body, NOW), Err(Error::InvalidPubkey));
    }
    let mut body = batch();
    body["pubkeys"][1] = json!(KEY_A.to_uppercase());
    assert_eq!(verify(body, NOW), Err(Error::DuplicatePubkey));

    let mut body = batch();
    body["pubkey_signatures"][1] = json!("{\"signatures\":[]}");
    assert_eq!(verify(body, NOW), Err(Error::InvalidSignature));

    let mut body = batch();
    body["pubkeys"] = json!([KEY_A, KEY_B, MINT]);
    body["pubkey_signatures"] = json!(null);
    assert_eq!(
        verify(body, NOW),
        Err(Error::BatchSizeExceeded { actual: 3, max: 2 })
    );
}

#[test]
fn signs_for_the_direct_tweaked_key() {
    let internal = secret(3);
    let tweak = tweak(&internal.public_key(), None);
    let signing_key = tweaked_secret_key(&internal, &tweak).unwrap();
    let mut request = PostMintQuotesByPubkeyRequest::sign(
        &PaymentMethod::BOLT11,
        &mint(),
        NOW,
        true,
        &[signing_key.clone()],
    )
    .unwrap();
    request.limit = NonZeroU64::new(1);
    request.cursor = Some("opaque-cursor".to_string());
    let verified = verify(serde_json::to_value(request).unwrap(), NOW).unwrap();
    assert_eq!(verified.pubkeys, [signing_key.public_key()]);
    assert_ne!(verified.pubkeys[0], internal.public_key());
}

#[test]
fn advertised_limits_fit_the_longest_method() {
    let method = PaymentMethod::Custom("a".repeat(71));
    let methods = [PaymentMethod::BOLT11, method.clone()];
    let capped = Settings::for_methods(u16::MAX, 100, Some(50), &methods).unwrap();
    assert_eq!(capped.max_pubkeys, 50);
    assert_eq!(capped.max_page_size, 100);
    assert!(Settings::for_methods(0, 100, None, &methods).is_none());
    assert!(Settings::for_methods(50, 0, None, &methods).is_none());
    assert!(Settings::for_methods(50, 100, Some(0), &methods).is_none());
    assert!(Settings::for_methods(50, 100, None, &[]).is_none());
    let uncapped = Settings::for_methods(u16::MAX, 100, None, &methods).unwrap();
    let mut keys = vec![mint(); usize::from(uncapped.max_pubkeys)];
    assert!(lookup_record(&method, &mint(), u64::MAX, &keys, true).is_ok());
    keys.push(mint());
    assert!(matches!(
        lookup_record(&method, &mint(), u64::MAX, &keys, true),
        Err(tlv::Error::ValueTooLong(_))
    ));

    let oversized_method = PaymentMethod::Custom("a".repeat(tlv::MAX_RECORD_VALUE_LEN));
    assert!(matches!(
        SETTINGS.verify_request(single(), &oversized_method, &mint(), NOW),
        Err(Error::Transcript(tlv::Error::ValueTooLong(_)))
    ));
}

#[test]
fn nut06_settings_and_required_response_cursor() {
    assert!(serde_json::to_value(MintInfo::default()).unwrap()["nuts"]
        .get("xx")
        .is_none());
    let info = MintInfo {
        nuts: Nuts {
            nutxx: Some(SETTINGS),
            ..Nuts::default()
        },
        ..MintInfo::default()
    };
    let info_json = serde_json::to_value(info).unwrap();
    assert_eq!(
        info_json["nuts"]["xx"],
        json!({"supported":true,"max_pubkeys":2,"max_page_size":2})
    );
    assert_eq!(
        serde_json::from_value::<MintInfo>(info_json)
            .unwrap()
            .nuts
            .nutxx,
        Some(SETTINGS)
    );

    let page = PostMintQuotesByPubkeyResponse::<crate::nuts::MintQuoteBolt11Response<String>> {
        quotes: vec![],
        next_cursor: None,
    };
    assert_eq!(
        serde_json::to_value(page).unwrap(),
        json!({"quotes":[],"next_cursor":null})
    );
    assert!(
        serde_json::from_value::<PostMintQuotesByPubkeyResponse<Value>>(json!({"quotes":[]}))
            .is_err()
    );
    let response = json!({
        "quotes":[{
            "quote":"quote-id",
            "request":"invoice",
            "pubkey":KEY_A,
            "state":"PAID",
            "amount_paid":10,
            "amount_issued":4,
            "updated_at":NOW
        }],
        "next_cursor":"opaque"
    });
    let page: PostMintQuotesByPubkeyResponse<crate::nuts::MintQuoteBolt11Response<String>> =
        serde_json::from_value(response).unwrap();
    assert_eq!(page.quotes[0].quote, "quote-id");
    assert_eq!(
        page.quotes[0].pubkey,
        Some(PublicKey::from_hex(KEY_A).unwrap())
    );
    assert_eq!(page.next_cursor.as_deref(), Some("opaque"));
}
