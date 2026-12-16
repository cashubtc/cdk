//! Size limits on the secret and witness of a swap input
//!
//! The mint signs outputs blind, so it can only apply these limits when a proof
//! is spent. Any valid NUT-11 or NUT-14 lock whose secret is accepted must
//! therefore also have room for the signatures it requires.

use std::sync::Arc;

use cdk_common::dhke::construct_proofs;
use cdk_common::nuts::nut02::KeySetVersion;
use cdk_common::nuts::{
    nut11, Conditions, CurrencyUnit, Proof, PublicKey, SecretKey, SpendingConditions, SwapRequest,
};
use cdk_common::Amount;

use crate::mint::Mint;
use crate::test_helpers::mint::create_test_blinded_messages;
use crate::test_helpers::nut10::{create_test_hash_and_preimage, TestMintHelper};
use crate::Error;

const AMOUNT: u64 = 8;

fn secret_keys(count: usize) -> Vec<SecretKey> {
    (0..count).map(|_| SecretKey::generate()).collect()
}

fn public_keys(keys: &[SecretKey]) -> Vec<PublicKey> {
    keys.iter().map(|key| key.public_key()).collect()
}

/// Conditions requiring `num_sigs` signatures from `pubkeys`
fn multisig(pubkeys: Vec<PublicKey>, num_sigs: u64) -> Conditions {
    Conditions {
        pubkeys: Some(pubkeys),
        num_sigs: Some(num_sigs),
        ..Default::default()
    }
}

/// P2PK lock requiring `num_sigs` signatures from `keys`
fn p2pk(keys: &[SecretKey], num_sigs: u64) -> SpendingConditions {
    let pubkeys = public_keys(keys);
    SpendingConditions::new_p2pk(pubkeys[0], Some(multisig(pubkeys[1..].to_vec(), num_sigs)))
}

/// Test mint whose active keyset has the given version
async fn test_mint(version: KeySetVersion) -> TestMintHelper {
    let mut test_mint = TestMintHelper::new().await.unwrap();

    if test_mint.active_sat_keyset_id.get_version() != version {
        let mint = test_mint.mint.clone();
        let id = mint
            .rotate_keyset(
                CurrencyUnit::Sat,
                test_mint.available_amounts_sorted.clone(),
                0,
                version == KeySetVersion::Version01,
                None,
            )
            .await
            .unwrap()
            .id;
        test_mint.active_sat_keyset_id = id;
        test_mint.public_keys_of_the_active_sat_keyset =
            mint.keyset_pubkeys(&id).unwrap().keysets[0].keys.clone();
    }

    assert_eq!(test_mint.active_sat_keyset_id.get_version(), version);
    test_mint
}

/// Swap fresh proofs for one proof locked to `conditions`
async fn locked_proof(test_mint: &TestMintHelper, conditions: &SpendingConditions) -> Proof {
    let amount = Amount::from(AMOUNT);
    let inputs = test_mint.mint_proofs(amount).await.unwrap();
    let (output, blinding_factor, secret) = test_mint.create_blinded_message(amount, conditions);

    let response = test_mint
        .mint()
        .process_swap_request(SwapRequest::new(inputs, vec![output]))
        .await
        .expect("the mint cannot see the lock, so it signs it");

    construct_proofs(
        response.signatures,
        vec![blinding_factor],
        vec![secret],
        &test_mint.public_keys_of_the_active_sat_keyset,
    )
    .unwrap()
    .remove(0)
}

fn sign(mut proof: Proof, keys: &[SecretKey]) -> Proof {
    for key in keys {
        proof.sign_p2pk(key.clone()).unwrap();
    }
    proof
}

fn witness_len(proof: &Proof) -> usize {
    serde_json::to_string(proof.witness.as_ref().unwrap())
        .unwrap()
        .len()
}

async fn spend(mint: &Arc<Mint>, proof: Proof) -> Result<(), Error> {
    let (outputs, _) = create_test_blinded_messages(mint, Amount::from(AMOUNT))
        .await
        .unwrap();
    mint.process_swap_request(SwapRequest::new(vec![proof], outputs))
        .await
        .map(|_| ())
}

/// The largest P2PK lock NUT-28 allows (11 slots) is spendable on every
/// supported keyset version, and only with all of its signatures.
#[tokio::test]
async fn test_p2pk_11_of_11_is_spendable() {
    for version in [KeySetVersion::Version00, KeySetVersion::Version01] {
        let test_mint = test_mint(version).await;
        let mint = test_mint.mint();
        let keys = secret_keys(11);
        let proof = locked_proof(&test_mint, &p2pk(&keys, 11)).await;

        let missing_one = sign(proof.clone(), &keys[..10]);
        let result = spend(mint, missing_one.clone()).await;
        assert!(
            matches!(
                result,
                Err(Error::NUT11(nut11::Error::SpendConditionsNotMet))
            ),
            "{version:?}: {result:?}"
        );

        let wrong_signer = sign(missing_one, &secret_keys(1));
        let result = spend(mint, wrong_signer).await;
        assert!(
            matches!(
                result,
                Err(Error::NUT11(nut11::Error::SpendConditionsNotMet))
            ),
            "{version:?}: {result:?}"
        );

        let signed = sign(proof, &keys);
        assert_eq!(witness_len(&signed), 1483);
        spend(mint, signed)
            .await
            .unwrap_or_else(|err| panic!("{version:?}: {err}"));
    }
}

/// The largest HTLC lock NUT-28 allows (10 keys and the hash) is spendable, and
/// only with the right preimage.
#[tokio::test]
async fn test_htlc_10_of_10_is_spendable() {
    let test_mint = test_mint(KeySetVersion::Version01).await;
    let mint = test_mint.mint();
    let keys = secret_keys(10);
    let (hash, preimage) = create_test_hash_and_preimage();
    let conditions =
        SpendingConditions::new_htlc_hash(&hash, Some(multisig(public_keys(&keys), 10))).unwrap();
    let proof = locked_proof(&test_mint, &conditions).await;

    let mut wrong_preimage = proof.clone();
    wrong_preimage.add_preimage("00".repeat(32));
    let result = spend(mint, sign(wrong_preimage, &keys)).await;
    assert!(
        matches!(result, Err(Error::NUT14(_))),
        "expected a preimage error, got {result:?}"
    );

    let mut signed = proof;
    signed.add_preimage(preimage);
    let signed = sign(signed, &keys);
    assert_eq!(witness_len(&signed), 1432);
    spend(mint, signed).await.unwrap();
}

/// A signature takes 133 bytes, so 15 and 16 signatures are the P2PK witnesses
/// closest to the limit on either side.
#[tokio::test]
async fn test_witness_over_limit_is_rejected() {
    let test_mint = test_mint(KeySetVersion::Version01).await;
    let mint = test_mint.mint();
    let keys = secret_keys(1);
    let proof = locked_proof(
        &test_mint,
        &SpendingConditions::new_p2pk(keys[0].public_key(), None),
    )
    .await;

    let within = sign(sign(proof, &keys), &secret_keys(14));
    assert_eq!(witness_len(&within), 2015);

    let over = sign(within.clone(), &secret_keys(1));
    let result = spend(mint, over).await;
    assert!(
        matches!(
            result,
            Err(Error::ProofContentTooLarge {
                actual: 2148,
                max: 2048
            })
        ),
        "{result:?}"
    );

    spend(mint, within).await.unwrap();
}

/// The secret keeps its own, smaller limit: 12 keys fit and 13 do not.
#[tokio::test]
async fn test_secret_over_limit_is_rejected() {
    let test_mint = test_mint(KeySetVersion::Version01).await;
    let mint = test_mint.mint();

    let keys = secret_keys(12);
    let proof = locked_proof(&test_mint, &p2pk(&keys, 1)).await;
    assert!(proof.secret.len() <= 1024);
    spend(mint, sign(proof, &keys[..1])).await.unwrap();

    let keys = secret_keys(13);
    let proof = locked_proof(&test_mint, &p2pk(&keys, 1)).await;
    let secret_len = proof.secret.len();
    assert!(secret_len > 1024);
    let result = spend(mint, sign(proof, &keys[..1])).await;
    assert!(
        matches!(
            result,
            Err(Error::ProofContentTooLarge { actual, max: 1024 }) if actual == secret_len
        ),
        "{result:?}"
    );
}
