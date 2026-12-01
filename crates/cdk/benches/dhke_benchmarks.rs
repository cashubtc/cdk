#![allow(missing_docs)]
#![allow(clippy::unwrap_used)]
use cdk::dhke;
use cdk::nuts::nut01::{BlindingFactor, DhkePoint, MintPublicKey, MintSecretKey};
use cdk::nuts::nut02::KeySetVersion;
use cdk::secret::Secret;
use cdk::util::hex;
use criterion::{criterion_group, criterion_main, Criterion};

fn bench_dhke(c: &mut Criterion) {
    // *************************************************************
    // * PREPARE DATA FOR BENCHMARKS                           *
    // *************************************************************
    let message =
        hex::decode("d341ee4871f1f889041e63cf0d3823c713eea6aff01e80f1719f08f9e5be98f6").unwrap();
    let alice_sec = BlindingFactor::from_hex(
        "99fce58439fc37412ab3468b73db0569322588f62fb3a49182d67e23d877824a",
    )
    .unwrap();

    let blinded_key = DhkePoint::from_hex_for_version(
        "02a9acc1e48c25eeeb9289b5031cc57da9fe72f3fe2861d264bdc074209b107ba2",
        KeySetVersion::Version00,
    )
    .unwrap();

    let r = BlindingFactor::from_hex(
        "0000000000000000000000000000000000000000000000000000000000000001",
    )
    .unwrap();
    let a = MintPublicKey::from_hex(
        "020000000000000000000000000000000000000000000000000000000000000001",
    )
    .unwrap();
    let bob_sec =
        MintSecretKey::from_hex("0000000000000000000000000000000000000000000000000000000000000001")
            .unwrap();
    let bob_blinding = BlindingFactor::from_hex(
        "0000000000000000000000000000000000000000000000000000000000000001",
    )
    .unwrap();
    let (blinded_message, bob_blinding) =
        dhke::blind_message("test_message".as_bytes(), Some(bob_blinding)).unwrap();

    // *************************************************************
    // * RUN INDIVIDUAL STEPS                                  *
    // *************************************************************
    c.bench_function("hash_to_curve", |b| {
        b.iter(|| {
            dhke::hash_to_curve(&message.clone()).unwrap();
        })
    });

    c.bench_function("blind_message", |b| {
        b.iter(|| {
            dhke::blind_message(&message, Some(alice_sec.clone())).unwrap();
        })
    });

    c.bench_function("unblind_message", |b| {
        b.iter(|| {
            dhke::unblind_message(&blinded_key, &r, &a).unwrap();
        })
    });

    c.bench_function("sign_message", |b| {
        b.iter(|| {
            dhke::sign_message(&bob_sec.clone(), &blinded_message).unwrap();
        })
    });

    // `bob_sec` acts as the mint key; `bob_blinding` is the blinding factor
    // that was passed to `blind_message` above.
    let signed_message = dhke::sign_message(&bob_sec, &blinded_message).unwrap();
    let unblinded_message =
        dhke::unblind_message(&signed_message, &bob_blinding, &bob_sec.public_key()).unwrap();

    c.bench_function("verify_message", |b| {
        b.iter(|| {
            dhke::verify_message(&bob_sec, unblinded_message, "test_message".as_bytes()).unwrap();
        })
    });

    // *************************************************************
    // * RUN END TO END BDHKE                                 *
    // *************************************************************
    c.bench_function("End-to-End BDHKE", |b| {
        b.iter(|| {
            let (b, r) = dhke::blind_message(&message, Some(alice_sec.clone())).unwrap();

            // C_
            let signed = dhke::sign_message(&bob_sec, &b).unwrap();

            let unblinded = dhke::unblind_message(&signed, &r, &bob_sec.public_key()).unwrap();

            assert!(dhke::verify_message(&bob_sec, unblinded, &message).is_ok());
        })
    });
}

/// Compare per-signature and batched checks of v3 blind signatures.
///
/// `same key` is one denomination repeated, as in blind auth minting;
/// `distinct keys` gives every signature its own key, as in a mint or swap
/// whose outputs are all different amounts.
fn bench_bls_blind_signature_verification(c: &mut Criterion) {
    let mut group = c.benchmark_group("verify v3 blind signatures");
    for count in [1usize, 8, 64] {
        for distinct_keys in [false, true] {
            let shared_key = MintSecretKey::generate_bls().unwrap();
            let mut pubkeys = Vec::with_capacity(count);
            let mut signatures = Vec::with_capacity(count);
            let mut blinded_messages = Vec::with_capacity(count);
            for _ in 0..count {
                let key = match distinct_keys {
                    true => MintSecretKey::generate_bls().unwrap(),
                    false => shared_key.clone(),
                };
                let (secret, _) = Secret::generate_v3();
                let (blinded, _) =
                    dhke::blind_secret(&secret, None, KeySetVersion::Version02).unwrap();
                signatures.push(dhke::sign_message(&key, &blinded).unwrap());
                blinded_messages.push(blinded);
                pubkeys.push(key.public_key());
            }
            let keys = match distinct_keys {
                true => "distinct keys",
                false => "same key",
            };

            group.bench_function(format!("individual/{count}/{keys}"), |b| {
                b.iter(|| {
                    for ((pubkey, signature), blinded) in
                        pubkeys.iter().zip(&signatures).zip(&blinded_messages)
                    {
                        dhke::batch_verify_bls_blind_signatures(
                            &[*pubkey],
                            &[*signature],
                            &[*blinded],
                        )
                        .unwrap();
                    }
                })
            });
            group.bench_function(format!("batched/{count}/{keys}"), |b| {
                b.iter(|| {
                    dhke::batch_verify_bls_blind_signatures(
                        &pubkeys,
                        &signatures,
                        &blinded_messages,
                    )
                    .unwrap();
                })
            });
        }
    }
    group.finish();
}

criterion_group!(benches, bench_dhke, bench_bls_blind_signature_verification);
criterion_main!(benches);
