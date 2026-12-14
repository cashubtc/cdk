//! Published vectors from cashubtc/nuts PR 501, tests/501-tests.md.
use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::batch::{prove, verify, verify_inputs, Input, PqBatchProof};
use super::*;
use crate::nuts::nut00::transaction::{Transaction, TransactionInput, TransactionOutput};
use crate::nuts::nut13::derive_v4_output;

const ID: &str = "039fc1ebd5fefb46373a175112d48b6493d4427dc7e4546d0ae6722db88781d87a";
const HASH: &str = "cf66f49f1d9d2a3ed1218a0925ae568e11cb4cc1004f5140cbf9d722e2855e2c";
const ONE: &[u8] = include_bytes!("vectors/proof_1.bin");
const TWO: &[u8] = include_bytes!("vectors/proof_2.bin");

#[test]
fn published_hybrid_roundtrip() {
    let v: Value = serde_json::from_str(include_str!("vectors/issuance.json")).unwrap();
    let mint = PqSecretKey::from_seed(b"Cashu_NUT501_UOV_R3_TestSeed_v1!").unwrap();
    let pk = mint.public_key_bytes().unwrap();
    let id: KeysetId = serde_json::from_value(json!(ID)).unwrap();
    let keys: Keys = serde_json::from_value(v["keys"]["bls_public_keys_g2"].clone()).unwrap();
    let scalars: BTreeMap<Amount, String> =
        serde_json::from_value(v["keys"]["bls_private_scalars"].clone()).unwrap();
    let encoded = URL_SAFE_NO_PAD.encode(&pk);
    let hash = HASH.parse().unwrap();
    let ks = Keyset::load(
        id,
        keys.clone(),
        &CurrencyUnit::Sat,
        0,
        CIPHER_SUITE,
        &encoded,
        Some(hash),
    )
    .unwrap();
    assert!(Keyset::load(
        id,
        keys.clone(),
        &CurrencyUnit::Sat,
        1,
        CIPHER_SUITE,
        &encoded,
        None
    )
    .is_err());
    assert!(Keyset::load(id, keys, &CurrencyUnit::Sat, 0, "unknown", &encoded, None).is_err());
    let mut seed = [0; 64];
    seed[..18].copy_from_slice(b"nut13 v3 test seed");
    let pending = |i: usize, amount| {
        let expected = &v["outputs"][i];
        let (sk, r, r_pq) = derive_v4_output(&seed, id, i as u64).unwrap();
        assert_eq!(sk.to_secret_hex(), expected["secret_key"]);
        assert_eq!(hex::encode(r.to_bytes()), expected["blinding_factor"]);
        assert_eq!(hex::encode(r_pq), expected["r_pq"]);
        PendingOutput::new(id, Amount::from(amount), sk.public_key(), r, r_pq).unwrap()
    };
    let mut notes = Vec::new();
    for (i, amount) in [8u64, 4].into_iter().enumerate() {
        let expected = &v["outputs"][i];
        let p = pending(i, amount);
        let output = serde_json::to_value(p.output()).unwrap();
        assert_eq!(output["B_"], expected["B_"]);
        assert_eq!(output["B_pq"], expected["B_pq"]);
        let sk = BlsSecretKey::from_bytes(&hex::decode(&scalars[&Amount::from(amount)]).unwrap())
            .unwrap();
        let promise = sign_output(p.output(), amount.into(), &sk, &mint).unwrap();
        assert_eq!(
            serde_json::to_value(&promise).unwrap()["C_"],
            expected["C_"]
        );
        let canonical: wire::BlindSignature = serde_json::from_value(
            json!({"amount":amount,"id":ID,"C_":expected["C_"],"C_pq_":expected["C_pq_"]}),
        )
        .unwrap();
        let note = p.finalize(&ks, &canonical).unwrap();
        assert_eq!(hex::encode(note.note().c.to_bytes()), expected["C"]);
        pending(i, 0).finalize(&ks, &promise).unwrap();
        let mut invalid = promise.clone();
        invalid.c_pq[0] ^= 1;
        assert!(matches!(
            pending(i, amount).finalize(&ks, &invalid),
            Err(Error::PqSignature)
        ));
        invalid = promise;
        invalid.c = pending(i, amount).output().b;
        assert!(matches!(
            pending(i, amount).finalize(&ks, &invalid),
            Err(Error::ClassicalSignature)
        ));
        notes.push(note);
    }
    let n0 = notes[0].note();
    let n1 = notes[1].note();
    let single = verify_inputs(&[Input::Hybrid(&ks, &n0, Some(ONE))], None).unwrap();
    let batch = PqBatchProof {
        indices: vec![0, 1],
        proof: TWO.to_vec(),
    };
    let inputs = [Input::Hybrid(&ks, &n0, None), Input::Hybrid(&ks, &n1, None)];
    let both = verify_inputs(&inputs, Some(std::slice::from_ref(&batch))).unwrap();
    assert!(matches!(
        verify(&[(&ks, n1), (&ks, n0)], TWO),
        Err(Error::PqSignature)
    ));
    for bad in [vec![], vec![0, 0], vec![0, 2]] {
        let bad = PqBatchProof {
            indices: bad,
            proof: TWO.to_vec(),
        };
        assert!(matches!(
            verify_inputs(&inputs, Some(&[bad])),
            Err(Error::Structure)
        ));
    }
    assert!(matches!(
        verify_inputs(&inputs, None),
        Err(Error::Structure)
    ));
    assert!(matches!(
        verify_inputs(
            &[Input::Hybrid(&ks, &n0, Some(ONE)), Input::Earlier],
            Some(&[batch])
        ),
        Err(Error::Structure)
    ));
    for (coins, digests, amount, digest) in [
        (
            &notes[..1],
            single,
            8,
            "2817c92b730700bbead8f36e3e99f186785020d8bf7ced0eb81709399bad77e4",
        ),
        (
            &notes[..],
            both,
            12,
            "80fb6b3a7fe74b77284d5a9ec86817f563af942996bd9923c1f68e0f7f121388",
        ),
    ] {
        let inputs = coins
            .iter()
            .zip(digests)
            .map(|(n, d)| TransactionInput::from_hybrid_note(n.note(), d.unwrap()).unwrap())
            .collect();
        let out = TransactionOutput::from_hybrid_output(pending(2, amount).output()).unwrap();
        let tx = Transaction::new(inputs, vec![out]).unwrap();
        assert_eq!(hex::encode(tx.digest()), digest);
    }
    let fresh = prove(&[(&ks, &notes[0]), (&ks, &notes[1])]).unwrap();
    verify(&[(&ks, n0), (&ks, n1)], &fresh).unwrap();
}

#[test]
fn published_tokens_through_wallet_and_spend_encodings() {
    use crate::nuts::{KeySetInfo, SwapRequest, Token};
    let templates: Vec<String> =
        serde_json::from_str(include_str!("vectors/token-templates.json")).unwrap();
    let vectors: Value = serde_json::from_str(include_str!("vectors/issuance.json")).unwrap();
    let keys: Keys = serde_json::from_value(vectors["keys"]["bls_public_keys_g2"].clone()).unwrap();
    let pk = PqSecretKey::from_seed(b"Cashu_NUT501_UOV_R3_TestSeed_v1!")
        .unwrap()
        .public_key_bytes()
        .unwrap();
    let keys = keys
        .with_hybrid_key(CIPHER_SUITE, &URL_SAFE_NO_PAD.encode(pk))
        .unwrap();
    let info:KeySetInfo=serde_json::from_value(json!({"id":ID,"unit":"sat","active":true,"input_fee_ppk":0,"cipher_suite":CIPHER_SUITE,"pq_key_hash":HASH})).unwrap();
    for (template, (proof, marker, digest)) in templates.into_iter().zip([
        (
            ONE,
            0xab,
            "da53b24d3ae65be13709f13c2155c443cfa055a3b65a025fbe13b5bef7ab5cc5",
        ),
        (
            TWO,
            0xcd,
            "27c946420173a596e3faa04306ff0dfe9c8f99bc831ad0ef668dda9e31544466",
        ),
    ]) {
        // Expand the placeholder byte string in the exact CBOR order of the vector.
        let mut cbor = hex::decode(template).unwrap();
        let offset = cbor.windows(32).position(|s| s == [marker; 32]).unwrap();
        assert_eq!(cbor[offset - 2..offset], [0x58, 32]);
        let size = (proof.len() as u16).to_be_bytes();
        cbor.splice(
            offset - 2..offset + 32,
            [0x59, size[0], size[1]]
                .into_iter()
                .chain(proof.iter().copied()),
        );
        let encoded = format!("cashuB{}", URL_SAFE_NO_PAD.encode(cbor));
        assert_eq!(sha256::Hash::hash(encoded.as_bytes()).to_string(), digest);
        let token: Token = encoded.parse().unwrap();
        assert!(token.to_v3_string().is_err());
        let mut inputs = token.proofs(std::slice::from_ref(&info)).unwrap();
        batch::verify_transfer_inputs(&inputs, |_| Some(keys.clone())).unwrap();
        assert!(crate::nuts::verify_proof_signatures(
            [(&inputs[0], keys.amount_key(inputs[0].amount).unwrap())],
            crate::LegacyDleq::Optional
        )
        .is_err());
        inputs.reverse();
        let rebuilt = Token::try_new(
            "https://mint.test".parse().unwrap(),
            inputs.clone(),
            None,
            CurrencyUnit::Sat,
        )
        .unwrap()
        .to_string();
        let reparsed = rebuilt
            .parse::<Token>()
            .unwrap()
            .proofs(std::slice::from_ref(&info))
            .unwrap();
        batch::verify_transfer_inputs(&reparsed, |_| Some(keys.clone())).unwrap();
        let request = SwapRequest::new(inputs, vec![]);
        let mut json = serde_json::to_value(&request).unwrap();
        let parsed: SwapRequest = serde_json::from_value(json.clone()).unwrap();
        batch::verify_transfer_inputs(parsed.inputs(), |_| Some(keys.clone())).unwrap();
        if proof == TWO {
            assert!(json["inputs"][0].get("C_pq").is_none());
            assert_eq!(json["pq_proofs"][0]["indices"], json!([1, 0]));
            json["pq_proofs"][0]["indices"] = json!([0, 1]);
            let wrong: SwapRequest = serde_json::from_value(json.clone()).unwrap();
            assert!(batch::verify_transfer_inputs(wrong.inputs(), |_| Some(keys.clone())).is_err());
            json["pq_proofs"][0]["indices"] = json!([0, 0]);
            assert!(serde_json::from_value::<SwapRequest>(json.clone()).is_err());
            json["pq_proofs"] = Value::Null;
            assert!(serde_json::from_value::<SwapRequest>(json).is_err());
        }
    }
}
