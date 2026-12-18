#![allow(missing_docs)]
#![allow(clippy::unwrap_used)]

use std::hint::black_box;
use std::str::FromStr;

use bip39::Mnemonic;
use cdk::amount::{FeeAndAmounts, SplitTarget};
use cdk::nuts::nut01::{DhkePoint, MintSecretKey, PublicKey, SecretKey};
use cdk::nuts::nut10::SpendingConditionVerification;
use cdk::nuts::{BlindSignature, CurrencyUnit, Id, PreMintSecrets, Proof, SwapRequest};
use cdk::secret::Secret;
use cdk::util::hex;
use cdk::{dhke, Amount};
use criterion::{criterion_group, criterion_main, Criterion};

fn bench_dhke(c: &mut Criterion) {
    // counter = 0 (1 loop iteration)
    let single_iter_msg =
        hex::decode("0000000000000000000000000000000000000000000000000000000000000000").unwrap();
    // counter = 3 (4 loop iterations)
    let multi_iter_msg =
        hex::decode("0000000000000000000000000000000000000000000000000000000000000002").unwrap();

    c.bench_function("dhke/hash_to_curve_1_iter", |b| {
        b.iter(|| dhke::hash_to_curve(black_box(&single_iter_msg)).unwrap())
    });

    c.bench_function("dhke/hash_to_curve_4_iters", |b| {
        b.iter(|| dhke::hash_to_curve(black_box(&multi_iter_msg)).unwrap())
    });

    let pk_c =
        PublicKey::from_str("02a9acc1e48c25eeeb9289b5031cc57da9fe72f3fe2861d264bdc074209b107ba2")
            .unwrap();
    let pk_g =
        PublicKey::from_str("020000000000000000000000000000000000000000000000000000000000000001")
            .unwrap();
    let keys = [pk_g, pk_g, pk_g, pk_c];

    c.bench_function("dhke/hash_e_4_pubkeys", |b| {
        b.iter(|| dhke::hash_e(black_box(keys)))
    });
}

fn bench_nut01(c: &mut Criterion) {
    c.bench_function("nut01/secret_key_generate", |b| {
        b.iter(|| black_box(SecretKey::generate()))
    });
}

fn bench_nut10(c: &mut Criterion) {
    let keyset_id = Id::from_str("009a1f293253e41e").unwrap();
    let c_pubkey =
        PublicKey::from_str("02a9acc1e48c25eeeb9289b5031cc57da9fe72f3fe2861d264bdc074209b107ba2")
            .unwrap();

    for count in [4usize, 16] {
        let inputs: Vec<Proof> = (0..count)
            .map(|_| Proof::new(Amount::from(1), keyset_id, Secret::generate(), c_pubkey))
            .collect();
        let swap_request = SwapRequest::new(inputs, vec![]);

        c.bench_function(
            &format!("nut10/verify_spending_conditions_plain_{count}"),
            |b| {
                b.iter(|| {
                    black_box(&swap_request)
                        .verify_spending_conditions()
                        .unwrap()
                })
            },
        );
    }
}

fn bench_nut12(c: &mut Criterion) {
    let mint_secret_key =
        MintSecretKey::from_hex("0000000000000000000000000000000000000000000000000000000000000002")
            .unwrap();
    let blinded_message = DhkePoint::from(
        PublicKey::from_str("02a9acc1e48c25eeeb9289b5031cc57da9fe72f3fe2861d264bdc074209b107ba2")
            .unwrap(),
    );
    let blinded_signature = DhkePoint::from(
        PublicKey::from_str("0244eccfc7a348274458bb38044c7f3c389b3c2086c7ec18b5812d2877ab937787")
            .unwrap(),
    );
    let keyset_id = Id::from_str("00882760bfa2eb41").unwrap();

    c.bench_function("nut12/blind_signature_new", |b| {
        b.iter(|| {
            BlindSignature::new(
                Amount::from(1),
                black_box(blinded_signature),
                keyset_id,
                black_box(&blinded_message),
                black_box(&mint_secret_key),
            )
            .unwrap()
        })
    });
}

fn bench_nut13(c: &mut Criterion) {
    let mnemonic = Mnemonic::from_str(
        "half depart obvious quality work element tank gorilla view sugar picture humble",
    )
    .unwrap();
    let seed: [u8; 64] = mnemonic.to_seed("");
    let fee_and_amounts: FeeAndAmounts = (0, (0..32).map(|x| 2u64.pow(x)).collect()).into();
    let split_target = SplitTarget::default();
    // 255 = 1 + 2 + 4 + 8 + 16 + 32 + 64 + 128 (8 outputs)
    let amount = Amount::from(255u64);

    let keyset_v00 = Id::from_str("009a1f293253e41e").unwrap();
    let keyset_v01 =
        Id::from_str("012e23479a0029432eaad0d2040c09be53bab592d5cbf1d55e0dd26c9495951b30").unwrap();

    c.bench_function("nut13/pre_mint_secrets_from_seed_v00_8", |b| {
        b.iter(|| {
            PreMintSecrets::from_seed(
                black_box(keyset_v00),
                0,
                black_box(&seed),
                amount,
                &split_target,
                &fee_and_amounts,
            )
            .unwrap()
        })
    });

    c.bench_function("nut13/pre_mint_secrets_from_seed_v01_8", |b| {
        b.iter(|| {
            PreMintSecrets::from_seed(
                black_box(keyset_v01),
                0,
                black_box(&seed),
                amount,
                &split_target,
                &fee_and_amounts,
            )
            .unwrap()
        })
    });
}

fn bench_currency_unit(c: &mut Criterion) {
    let unit = CurrencyUnit::Sat;

    c.bench_function("nut00/currency_unit_to_string_sat", |b| {
        b.iter(|| black_box(&unit).to_string())
    });

    c.bench_function("nut00/currency_unit_from_str_sat", |b| {
        b.iter(|| CurrencyUnit::from_str(black_box("sat")).unwrap())
    });

    c.bench_function("nut00/currency_unit_serialize_sat", |b| {
        b.iter(|| serde_json::to_string(black_box(&unit)).unwrap())
    });
}

fn bench_id(c: &mut Criterion) {
    let id_v00_str = "009a1f293253e41e";
    let id_v00 = Id::from_str(id_v00_str).unwrap();
    let id_v01_str = "012e23479a0029432eaad0d2040c09be53bab592d5cbf1d55e0dd26c9495951b30";
    let id_v01 = Id::from_str(id_v01_str).unwrap();

    c.bench_function("nut02/id_to_bytes_v00", |b| {
        b.iter(|| black_box(&id_v00).to_bytes())
    });

    c.bench_function("nut02/id_to_string_v00", |b| {
        b.iter(|| black_box(&id_v00).to_string())
    });

    c.bench_function("nut02/id_from_str_v00", |b| {
        b.iter(|| Id::from_str(black_box(id_v00_str)).unwrap())
    });

    c.bench_function("nut02/id_to_string_v01", |b| {
        b.iter(|| black_box(&id_v01).to_string())
    });

    c.bench_function("nut02/id_from_str_v01", |b| {
        b.iter(|| Id::from_str(black_box(id_v01_str)).unwrap())
    });
}

criterion_group!(
    benches,
    bench_dhke,
    bench_nut01,
    bench_nut10,
    bench_nut12,
    bench_nut13,
    bench_currency_unit,
    bench_id
);
criterion_main!(benches);
