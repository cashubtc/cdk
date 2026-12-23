//! Witness verification
//!
//! The key path is one BIP-340 signature by the secret's x-coordinate. The
//! script path recomputes the commitment from the revealed leaf, path and
//! internal key, then evaluates the leaf. Script-path signatures sign the
//! script digest, which binds the input digest to the revealed leaf:
//!
//! ```text
//! script_digest = tagged_hash("Cashu_NutrootScript", input_digest || leaf_hash)
//! ```

use bitcoin::hashes::sha256::Hash as Sha256Hash;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::schnorr::Signature;
use bitcoin::secp256k1::Message;

use super::leaf::{Leaf, LeafVersion};
use super::shrincs::{shrincs_verify, SHRINCS_SCRIPT_CTX};
use super::tree::root_from_path;
use super::tweak::{tweak, tweaked_key};
use super::witness::{NutrootWitness, WitnessSignature};
use super::Error;
use crate::nuts::nut01::{PublicKey, SecretKey};
use crate::util::tagged_hash::tagged_hash_parts;
use crate::SECP256K1;

/// Tag for the script digest
pub const SCRIPT_TAG: &str = "Cashu_NutrootScript";

/// `tagged_hash("Cashu_NutrootScript", input_digest || leaf_hash)`
///
/// The digest every signature of a script-path witness signs.
pub fn script_digest(input_digest: &[u8; 32], leaf_hash: &[u8; 32]) -> [u8; 32] {
    tagged_hash_parts(SCRIPT_TAG, &[input_digest, leaf_hash])
}

/// Verify a witness for `secret` over a 32-byte digest
///
/// `secret` is the proof's secret point, or a mint quote's lock key. `digest`
/// is the input digest: a key-path signature signs it directly, script-path
/// signatures sign its [`script_digest`] with the revealed leaf. `now` is the
/// verifier's clock in unix seconds, used by `after` leaves.
pub fn verify_witness(
    secret: &PublicKey,
    witness: &NutrootWitness,
    digest: &[u8; 32],
    now: u64,
) -> Result<(), Error> {
    verify_witness_with_supported(secret, witness, digest, now, |_| true)
}

/// Verify a witness for `secret` over a 32-byte digest, enforcing leaf-type support
///
/// `is_supported` receives the revealed leaf's NUT-06 signal (e.g. `"0001"` or `"0101"`).
/// When it returns `false`, the leaf is treated as unsatisfiable (NUT-10).
pub fn verify_witness_with_supported<F>(
    secret: &PublicKey,
    witness: &NutrootWitness,
    digest: &[u8; 32],
    now: u64,
    is_supported: F,
) -> Result<(), Error>
where
    F: Fn(&str) -> bool,
{
    let Some(leaf_bytes) = &witness.leaf else {
        if witness.control.is_some() || witness.preimage.is_some() {
            return Err(Error::MalformedWitness(
                "control and preimage need a revealed leaf",
            ));
        }
        let [signature] = witness.signatures.as_slice() else {
            return Err(Error::MalformedWitness(
                "a key-path witness has exactly one signature",
            ));
        };
        let schnorr = signature.as_schnorr()?;
        return verify_signature(secret, &schnorr, &Message::from_digest(*digest))
            .then_some(())
            .ok_or(Error::InvalidSignature);
    };

    let control = witness.control.as_ref().ok_or(Error::MalformedWitness(
        "a script-path witness needs control",
    ))?;

    // 1-2: path length, then the commitment to the secret.
    let leaf_hash = leaf_bytes.hash();
    let root = root_from_path(&leaf_hash, &control.path)?;
    let t = tweak(&control.internal_key, Some(&root));
    if tweaked_key(&control.internal_key, &t)? != *secret {
        return Err(Error::CommitmentMismatch);
    }

    // 3: parse, failing closed on unknown versions, types and fields.
    let leaf = leaf_bytes.parse_known()?;
    let signal = leaf.signal();
    if !is_supported(&signal) {
        return Err(Error::UnsupportedLeaf(signal));
    }

    // 4: evaluate.
    if witness.preimage.is_some()
        && !matches!(leaf, Leaf::Hashlock { .. } | Leaf::ShrincsHashlock { .. })
    {
        return Err(Error::MalformedWitness("preimage on a non-hashlock leaf"));
    }
    match &leaf {
        Leaf::Commit { .. } => return Err(Error::CommitLeafRevealed),
        Leaf::After { time, .. } | Leaf::ShrincsAfter { time, .. } if now < *time => {
            return Err(Error::LocktimeNotReached)
        }
        Leaf::Hashlock { hash, .. } | Leaf::ShrincsHashlock { hash, .. } => {
            let preimage = witness.preimage.as_ref().ok_or(Error::InvalidPreimage)?;
            if preimage.len() != 32 || Sha256Hash::hash(preimage).to_byte_array() != *hash {
                return Err(Error::InvalidPreimage);
            }
        }
        _ => (),
    }

    // 5: check the signatures. Every entry must verify against a distinct
    // listed key in leaf key order, with at least `n` entries.
    if witness.signatures.len() > leaf.key_count() {
        return Err(Error::MalformedWitness(
            "more signatures than the leaf lists keys",
        ));
    }
    let required = usize::from(leaf.threshold().unwrap_or_default());
    if witness.signatures.len() < required {
        return Err(Error::SignaturesNotMet {
            valid: witness.signatures.len(),
            required,
        });
    }
    let script_msg = script_digest(digest, &leaf_hash);
    let ok = match leaf.version() {
        LeafVersion::V0 => {
            let schnorr_sigs: Vec<Signature> = witness
                .signatures
                .iter()
                .map(WitnessSignature::as_schnorr)
                .collect::<Result<_, _>>()?;
            let message = Message::from_digest(script_msg);
            verify_ordered_signatures(leaf.keys(), &schnorr_sigs, |key, signature| {
                verify_signature(key, signature, &message)
            })
        }
        LeafVersion::V1 => verify_ordered_signatures(
            leaf.shrincs_keys(),
            &witness.signatures,
            |key, signature| {
                shrincs_verify(&script_msg, signature.as_bytes(), SHRINCS_SCRIPT_CTX, key)
            },
        ),
    };
    if !ok {
        return Err(Error::InvalidSignature);
    }
    Ok(())
}

/// Verify that every signature matches a distinct leaf key, in leaf key order
///
/// Advances a single cursor through `keys`, so each key is tried at most once
/// across the whole witness (`O(keys.len())` verifications). Stops early once
/// fewer keys remain than signatures left to match.
fn verify_ordered_signatures<K, S, F>(keys: &[K], signatures: &[S], mut verify: F) -> bool
where
    F: FnMut(&K, &S) -> bool,
{
    let mut key_index = 0;
    for (sig_index, signature) in signatures.iter().enumerate() {
        let remaining_sigs = signatures.len() - sig_index;
        let mut matched = false;
        while keys.len() - key_index >= remaining_sigs {
            let key = &keys[key_index];
            key_index += 1;
            if verify(key, signature) {
                matched = true;
                break;
            }
        }
        if !matched {
            return false;
        }
    }
    true
}

fn verify_signature(key: &PublicKey, signature: &Signature, message: &Message) -> bool {
    SECP256K1
        .verify_schnorr(signature, message, &key.x_only_public_key())
        .is_ok()
}

/// Sign a 32-byte digest with BIP-340 (fresh auxiliary randomness)
pub fn sign_digest(secret_key: &SecretKey, digest: &[u8; 32]) -> Signature {
    let keypair =
        bitcoin::secp256k1::Keypair::from_secret_key(&SECP256K1, secret_key.as_secp256k1());
    SECP256K1.sign_schnorr(&Message::from_digest(*digest), &keypair)
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;
    use crate::nuts::nut10::nutroot::leaf::LeafBytes;
    use crate::nuts::nut10::nutroot::tree::{merkle_path, merkle_root};
    use crate::nuts::nut10::nutroot::tweak::tweaked_secret_key;
    use crate::nuts::nut10::nutroot::witness::Control;
    use crate::nuts::nut10::nutroot::{nums_internal_key, Tweak};
    use crate::util::hex;

    const ILLUSTRATIVE_DIGEST: &str =
        "e1d7170b89a2b6eedec90453e32b6c320dfadd590e6a6454bddec95a0e3834cd";
    const AFTER_1OF1_KEY4: &str = "00020200010104002102e493dbf1c10d80f3581e4904930b1404cc6c13900ee0758474fa94abe8c4cd1306000468a3be80";
    const AFTER_TIME: u64 = 1_755_561_600;
    const THRESHOLD_1OF1_KEY3: &str =
        "00010200010104002102f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9";
    const HASHLOCK_1OF1_KEY3: &str = "00030200010104002102f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9080020a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";

    fn key(n: u8) -> SecretKey {
        SecretKey::from_slice(&[[0u8; 31].as_slice(), &[n]].concat()).unwrap()
    }

    fn digest(hex_digest: &str) -> [u8; 32] {
        hex::decode(hex_digest).unwrap().try_into().unwrap()
    }

    fn leaf(hex: &str) -> LeafBytes {
        LeafBytes::from_str(hex).unwrap()
    }

    fn witness(json: &str) -> NutrootWitness {
        NutrootWitness::from_str(json).unwrap()
    }

    /// Sign a digest with zero auxiliary randomness, as the vectors do
    fn sign_zero_aux(secret_key: &SecretKey, digest: &[u8; 32]) -> Signature {
        let keypair =
            bitcoin::secp256k1::Keypair::from_secret_key(&SECP256K1, secret_key.as_secp256k1());
        SECP256K1.sign_schnorr_with_aux_rand(&Message::from_digest(*digest), &keypair, &[0; 32])
    }

    /// Sign the script digest of `digest` and `leaf`
    fn sign_script(secret_key: &SecretKey, digest: &[u8; 32], leaf: &LeafBytes) -> Signature {
        sign_digest(secret_key, &script_digest(digest, &leaf.hash()))
    }

    /// tests/10-tests.md "Worked example: receiver-keyed proof with a refund leaf"
    mod worked_example {
        use super::*;

        const SECRET: &str = "02d310a4d661e3158e7d360617e739d6bacbf015431b24a43168db0ab99ef8f828";
        const INTERNAL_KEY: &str =
            "03a3e12cc077e5605f36441046f50c114fcc883b079a34028bed66732e3a419e51";
        const CAROL_SIG: &str = "619e0726595b5adff06cc3e6ea1c409f10f7b064cf8888f0eed0efbac854eabf4632642930bdc7c4d7d983379301a4f263991dbd19d96e5ebcfab9e8583bd510";
        const ALICE_SIG: &str = "8e78d060669184b2aad25d26dc7b332c3c75c4f669d3cfcb39c203e84ebaa8db61e8b28e161b2009b524c3bd8f554aaa498e7bf583b2870948b2c17bbca0dc7e";

        fn secret() -> PublicKey {
            PublicKey::from_hex(SECRET).unwrap()
        }

        fn script_path(signatures: &[&str]) -> NutrootWitness {
            witness(&format!(
                r#"{{"leaf":"{AFTER_1OF1_KEY4}","control":{{"K":"{INTERNAL_KEY}","path":[]}},"signatures":[{}]}}"#,
                signatures
                    .iter()
                    .map(|s| format!("\"{s}\""))
                    .collect::<Vec<_>>()
                    .join(",")
            ))
        }

        #[test]
        fn commitment() {
            let internal_key = PublicKey::from_hex(INTERNAL_KEY).unwrap();
            let root = merkle_root(&[leaf(AFTER_1OF1_KEY4)]).unwrap();
            assert_eq!(
                hex::encode(root),
                "9ed9c0b8907f7af4fce51cbeac218907bbf80ba40f3342df2406bce30616589a"
            );
            let t = tweak(&internal_key, Some(&root));
            assert_eq!(
                hex::encode(t.to_bytes()),
                "b3b7846b14be0650bb03272d179931221637744d1997df80bf27d2df5effe8a4"
            );
            assert_eq!(tweaked_key(&internal_key, &t).unwrap(), secret());
        }

        #[test]
        fn carol_key_path() {
            let keypath_priv = SecretKey::from_hex(
                "31b2e906239bae65b2d23718a037877b46a91b0b92f99fe8a899725f78d008e7",
            )
            .unwrap();
            assert_eq!(keypath_priv.public_key(), secret());
            let d = digest(ILLUSTRATIVE_DIGEST);
            assert_eq!(
                hex::encode(sign_zero_aux(&keypath_priv, &d).serialize()),
                CAROL_SIG
            );
            let carol = witness(&format!(r#"{{"signatures":["{CAROL_SIG}"]}}"#));
            verify_witness(&secret(), &carol, &d, 0).unwrap();
            // A fresh signature verifies too.
            verify_witness(
                &secret(),
                &NutrootWitness::key_path(sign_digest(&keypath_priv, &d)),
                &d,
                0,
            )
            .unwrap();

            // Listed twice: invalid.
            let twice = witness(&format!(
                r#"{{"signatures":["{CAROL_SIG}","{CAROL_SIG}"]}}"#
            ));
            assert!(matches!(
                verify_witness(&secret(), &twice, &d, 0),
                Err(Error::MalformedWitness(_))
            ));
            // Another digest: invalid.
            assert!(matches!(
                verify_witness(&secret(), &carol, &[0; 32], 0),
                Err(Error::InvalidSignature)
            ));
        }

        #[test]
        fn alice_script_path() {
            let d = digest(ILLUSTRATIVE_DIGEST);
            let script = script_digest(&d, &leaf(AFTER_1OF1_KEY4).hash());
            assert_eq!(
                hex::encode(script),
                "e3b48916cf9e794ad1242edf3120d354cdd252057e2f685f4afef082fe9b5545"
            );
            assert_eq!(
                hex::encode(sign_zero_aux(&key(4), &script).serialize()),
                ALICE_SIG
            );
            let alice = script_path(&[ALICE_SIG]);
            verify_witness(&secret(), &alice, &d, AFTER_TIME).unwrap();
            // A signature over the bare input digest does not satisfy the leaf.
            let bare = hex::encode(sign_zero_aux(&key(4), &d).serialize());
            assert!(matches!(
                verify_witness(&secret(), &script_path(&[&bare]), &d, AFTER_TIME),
                Err(Error::InvalidSignature)
            ));
            verify_witness(&secret(), &alice, &d, AFTER_TIME + 1).unwrap();
            assert!(matches!(
                verify_witness(&secret(), &alice, &d, AFTER_TIME - 1),
                Err(Error::LocktimeNotReached)
            ));
            // Listed twice, while the leaf lists one key: invalid.
            assert!(matches!(
                verify_witness(
                    &secret(),
                    &script_path(&[ALICE_SIG, ALICE_SIG]),
                    &d,
                    AFTER_TIME
                ),
                Err(Error::MalformedWitness(_))
            ));
            // Wrong secret: the commitment does not match.
            assert!(matches!(
                verify_witness(&key(9).public_key(), &alice, &d, AFTER_TIME),
                Err(Error::CommitmentMismatch)
            ));
            // A preimage on an after leaf: invalid.
            let mut with_preimage = alice.clone();
            with_preimage.preimage = Some(vec![0; 32]);
            assert!(matches!(
                verify_witness(&secret(), &with_preimage, &d, AFTER_TIME),
                Err(Error::MalformedWitness(_))
            ));
            // Carol's key-path signature does not satisfy the leaf.
            assert!(matches!(
                verify_witness(&secret(), &script_path(&[CAROL_SIG]), &d, AFTER_TIME),
                Err(Error::InvalidSignature)
            ));
        }
    }

    /// tests/10-tests.md three-leaf tree: internal key and secret
    #[test]
    fn three_leaf_secret_and_script_path() {
        let leaves = [
            leaf(THRESHOLD_1OF1_KEY3),
            leaf(AFTER_1OF1_KEY4),
            leaf(HASHLOCK_1OF1_KEY3),
        ];
        let internal_key = PublicKey::from_hex(
            "03a3e12cc077e5605f36441046f50c114fcc883b079a34028bed66732e3a419e51",
        )
        .unwrap();
        let root = merkle_root(&leaves).unwrap();
        let secret = tweaked_key(&internal_key, &tweak(&internal_key, Some(&root))).unwrap();
        assert_eq!(
            secret.to_hex(),
            "022d17fddb224e53e12b40c58ab3e8828d08931640105c52fc4eaf765ed51b9999"
        );

        // Spend the hashlock leaf (index 2) through its path.
        let d = [7u8; 32];
        let mut hashlock_witness = NutrootWitness {
            signatures: vec![sign_script(&key(3), &d, &leaves[2]).into()],
            leaf: Some(leaves[2].clone()),
            control: Some(Control {
                internal_key,
                path: merkle_path(&leaves, 2).unwrap(),
            }),
            preimage: None,
        };
        assert!(matches!(
            verify_witness(&secret, &hashlock_witness, &d, 0),
            Err(Error::InvalidPreimage)
        ));
        // The vector's hash is not the SHA256 of any known preimage; check
        // the length rule and the mismatch.
        hashlock_witness.preimage = Some(vec![0xa1; 31]);
        assert!(matches!(
            verify_witness(&secret, &hashlock_witness, &d, 0),
            Err(Error::InvalidPreimage)
        ));
        hashlock_witness.preimage = Some(vec![0xa1; 32]);
        assert!(matches!(
            verify_witness(&secret, &hashlock_witness, &d, 0),
            Err(Error::InvalidPreimage)
        ));

        // The threshold leaf spends with key 3; a 4-hash path is refused.
        let mut threshold_witness = NutrootWitness {
            signatures: vec![sign_script(&key(3), &d, &leaves[0]).into()],
            leaf: Some(leaves[0].clone()),
            control: Some(Control {
                internal_key,
                path: merkle_path(&leaves, 0).unwrap(),
            }),
            preimage: None,
        };
        verify_witness(&secret, &threshold_witness, &d, 0).unwrap();
        if let Some(control) = threshold_witness.control.as_mut() {
            control.path = vec![[0; 32]; 4];
        }
        assert!(matches!(
            verify_witness(&secret, &threshold_witness, &d, 0),
            Err(Error::PathTooLong(4))
        ));
    }

    #[test]
    fn hashlock_with_real_preimage() {
        let preimage = [0x42u8; 32];
        let hash = Sha256Hash::hash(&preimage).to_byte_array();
        let leaves = [Leaf::Hashlock {
            n: 1,
            keys: vec![key(3).public_key()],
            hash,
        }
        .to_leaf_bytes()
        .unwrap()];
        let internal_key = key(6).public_key();
        let root = merkle_root(&leaves).unwrap();
        let secret = tweaked_key(&internal_key, &tweak(&internal_key, Some(&root))).unwrap();
        let d = [9u8; 32];
        let mut w = NutrootWitness {
            signatures: vec![sign_script(&key(3), &d, &leaves[0]).into()],
            leaf: Some(leaves[0].clone()),
            control: Some(Control {
                internal_key,
                path: vec![],
            }),
            preimage: Some(preimage.to_vec()),
        };
        verify_witness(&secret, &w, &d, 0).unwrap();
        w.signatures = vec![];
        assert!(matches!(
            verify_witness(&secret, &w, &d, 0),
            Err(Error::SignaturesNotMet {
                valid: 0,
                required: 1
            })
        ));
    }

    /// tests/10-tests.md "Worked example: a commit leaf"
    #[test]
    fn commit_leaf_vector() {
        let u = key(7);
        let internal_key = nums_internal_key(&u).unwrap();
        let commit_hash = Sha256Hash::hash(b"external data").to_byte_array();
        assert_eq!(
            hex::encode(commit_hash),
            "64451ff981aa92887b070762e97302df00a0ab97a853c323394b0a9cfaf46fae"
        );
        let commit = Leaf::Commit { hash: commit_hash }.to_leaf_bytes().unwrap();
        let threshold = leaf(THRESHOLD_1OF1_KEY3);
        assert_eq!(
            hex::encode(commit.hash()),
            "20cccc22a45ddfdbec0647032487870dbeadb03471164eb6767b1234f9914f27"
        );
        let leaves = [threshold.clone(), commit.clone()];
        let root = merkle_root(&leaves).unwrap();
        assert_eq!(
            hex::encode(root),
            "a23cd934664be4637fd2d9a16febca5ed06e7e3d0adef2231eeb7bcacaa156cd"
        );
        let t = tweak(&internal_key, Some(&root));
        assert_eq!(
            hex::encode(t.to_bytes()),
            "26992654d7ef6a6422bc84867ce87e7c641a59dacf86e2b339e434a92af374cf"
        );
        let secret = tweaked_key(&internal_key, &t).unwrap();
        assert_eq!(
            secret.to_hex(),
            "028f86ae14b1a813b7093473faf7b1024979dd6da4db0790126daa2922331afce0"
        );

        let d = [1u8; 32];
        let spend = |leaf: &LeafBytes, path: Vec<[u8; 32]>| NutrootWitness {
            signatures: vec![sign_script(&key(3), &d, leaf).into()],
            leaf: Some(leaf.clone()),
            control: Some(Control { internal_key, path }),
            preimage: None,
        };
        // Key 3 spends through the threshold leaf with path [leaf_hash_commit].
        assert_eq!(merkle_path(&leaves, 0).unwrap(), vec![commit.hash()]);
        verify_witness(&secret, &spend(&threshold, vec![commit.hash()]), &d, 0).unwrap();
        // Revealing the commit leaf is rejected.
        assert!(matches!(
            verify_witness(&secret, &spend(&commit, vec![threshold.hash()]), &d, 0),
            Err(Error::CommitLeafRevealed)
        ));
    }

    /// tests/10-tests.md: a tree with an unknown leaf type still commits,
    /// but revealing that leaf is rejected
    #[test]
    fn unknown_leaf_commits_but_cannot_spend() {
        let unknown = leaf(
            "00ff0200010104002102f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9",
        );
        let threshold = leaf(THRESHOLD_1OF1_KEY3);
        let leaves = [threshold.clone(), unknown.clone()];
        let internal_key = key(6).public_key();
        let root = merkle_root(&leaves).unwrap();
        let secret = tweaked_key(&internal_key, &tweak(&internal_key, Some(&root))).unwrap();
        let d = [2u8; 32];
        let spend = |leaf: &LeafBytes, path| NutrootWitness {
            signatures: vec![sign_script(&key(3), &d, leaf).into()],
            leaf: Some(leaf.clone()),
            control: Some(Control { internal_key, path }),
            preimage: None,
        };
        verify_witness(&secret, &spend(&threshold, vec![unknown.hash()]), &d, 0).unwrap();
        assert!(matches!(
            verify_witness(&secret, &spend(&unknown, vec![threshold.hash()]), &d, 0),
            Err(Error::UnknownLeaf { .. })
        ));
    }

    /// Thresholds require distinct listed keys in leaf key order, and every
    /// signature entry must verify
    #[test]
    fn threshold_requires_ordered_valid_signatures() {
        let keys = vec![
            key(3).public_key(),
            key(4).public_key(),
            key(5).public_key(),
        ];
        let leaves = [Leaf::Threshold { n: 2, keys }.to_leaf_bytes().unwrap()];
        let internal_key = key(6).public_key();
        let root = merkle_root(&leaves).unwrap();
        let secret = tweaked_key(&internal_key, &tweak(&internal_key, Some(&root))).unwrap();
        let d = [3u8; 32];
        let with = |signers: &[u8]| NutrootWitness {
            signatures: signers
                .iter()
                .map(|n| sign_script(&key(*n), &d, &leaves[0]).into())
                .collect(),
            leaf: Some(leaves[0].clone()),
            control: Some(Control {
                internal_key,
                path: vec![],
            }),
            preimage: None,
        };
        verify_witness(&secret, &with(&[3, 5]), &d, 0).unwrap();
        verify_witness(&secret, &with(&[3, 4, 5]), &d, 0).unwrap();
        // Fewer than n signatures.
        assert!(matches!(
            verify_witness(&secret, &with(&[3]), &d, 0),
            Err(Error::SignaturesNotMet {
                valid: 1,
                required: 2
            })
        ));
        // Out of leaf key order.
        assert!(matches!(
            verify_witness(&secret, &with(&[5, 3]), &d, 0),
            Err(Error::InvalidSignature)
        ));
        // The same key twice is invalid.
        assert!(matches!(
            verify_witness(&secret, &with(&[3, 3]), &d, 0),
            Err(Error::InvalidSignature)
        ));
        // An unlisted key is invalid, even when n other keys signed.
        assert!(matches!(
            verify_witness(&secret, &with(&[3, 9]), &d, 0),
            Err(Error::InvalidSignature)
        ));
        assert!(matches!(
            verify_witness(&secret, &with(&[3, 4, 9]), &d, 0),
            Err(Error::InvalidSignature)
        ));
    }

    /// tests/10-tests.md: script-path signatures follow leaf key order and
    /// every entry must verify
    #[test]
    fn script_path_signature_order_vectors() {
        let d = digest(ILLUSTRATIVE_DIGEST);
        let internal_key = key(6).public_key();
        let parse_sig =
            |hex_sig: &str| Signature::from_slice(&hex::decode(hex_sig).unwrap()).unwrap();
        let witness_for = |leaf_bytes: &LeafBytes, sigs: &[&str]| NutrootWitness {
            signatures: sigs.iter().map(|s| parse_sig(s).into()).collect(),
            leaf: Some(leaf_bytes.clone()),
            control: Some(Control {
                internal_key,
                path: vec![],
            }),
            preimage: None,
        };

        // threshold_2of2_keys3_4
        let leaf_2of2 = Leaf::Threshold {
            n: 2,
            keys: vec![key(3).public_key(), key(4).public_key()],
        }
        .to_leaf_bytes()
        .unwrap();
        let script_2of2 = script_digest(&d, &leaf_2of2.hash());
        assert_eq!(
            hex::encode(script_2of2),
            "607bf71498a28e7dcfbb70972288fd91a993a156e854184330dbb9f3df64d5c5"
        );
        let sig3_2of2 = "828e384961cb05a019d18a9b0512e7ca83aa2c243d42f91ed674073a3712433c6c5a2c2a3618a24f6d819b81ce3a78403a21fd0f0f8664487ef06cf98ef45275";
        let sig4_2of2 = "f1c05e1cebb17b327f4905626a2226831346c2e1d18150c6d561e2f11f34112fcc4c880e39c545e36408c60fc0a792d6ff2dacfd7ea52bd14b805e459cb835de";
        assert_eq!(
            hex::encode(sign_zero_aux(&key(3), &script_2of2).serialize()),
            sig3_2of2
        );
        assert_eq!(
            hex::encode(sign_zero_aux(&key(4), &script_2of2).serialize()),
            sig4_2of2
        );
        let root_2of2 = merkle_root(std::slice::from_ref(&leaf_2of2)).unwrap();
        let secret_2of2 =
            tweaked_key(&internal_key, &tweak(&internal_key, Some(&root_2of2))).unwrap();
        verify_witness(
            &secret_2of2,
            &witness_for(&leaf_2of2, &[sig3_2of2, sig4_2of2]),
            &d,
            0,
        )
        .unwrap();
        assert!(matches!(
            verify_witness(
                &secret_2of2,
                &witness_for(&leaf_2of2, &[sig4_2of2, sig3_2of2]),
                &d,
                0,
            ),
            Err(Error::InvalidSignature)
        ));
        assert!(matches!(
            verify_witness(
                &secret_2of2,
                &witness_for(&leaf_2of2, &[sig3_2of2, sig3_2of2]),
                &d,
                0,
            ),
            Err(Error::InvalidSignature)
        ));

        // Same leaf with n = 1
        let leaf_1of2 = leaf(
            "00010200010104004202f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f902e493dbf1c10d80f3581e4904930b1404cc6c13900ee0758474fa94abe8c4cd13",
        );
        let script_1of2 = script_digest(&d, &leaf_1of2.hash());
        assert_eq!(
            hex::encode(script_1of2),
            "beb3672bc48b171417205e80e9729d961a5a26d32972a4b0f5c4ad82bde6db9c"
        );
        let sig3_1of2 = "5c8e2a2f05a0bb83ac4e5b0e1843c075be39796ef923728905e60616b48905c0364da419e21264de404280cfed6c384988471e31455fa69a81deef7259454708";
        let sig4_1of2 = "275ccc36ed6153101160d0f6d647020af531268d4911bb46a11b9ee7d45d11f2090840fd206b78476b7f82a757372fef6d4e764cf69b63e261f8c9031e176e4b";
        assert_eq!(
            hex::encode(sign_zero_aux(&key(3), &script_1of2).serialize()),
            sig3_1of2
        );
        assert_eq!(
            hex::encode(sign_zero_aux(&key(4), &script_1of2).serialize()),
            sig4_1of2
        );
        let root_1of2 = merkle_root(std::slice::from_ref(&leaf_1of2)).unwrap();
        let secret_1of2 =
            tweaked_key(&internal_key, &tweak(&internal_key, Some(&root_1of2))).unwrap();
        verify_witness(&secret_1of2, &witness_for(&leaf_1of2, &[sig3_1of2]), &d, 0).unwrap();
        verify_witness(&secret_1of2, &witness_for(&leaf_1of2, &[sig4_1of2]), &d, 0).unwrap();
        assert!(matches!(
            verify_witness(
                &secret_1of2,
                &witness_for(&leaf_1of2, &[sig3_1of2, sig4_2of2]),
                &d,
                0,
            ),
            Err(Error::InvalidSignature)
        ));
    }

    /// Key-path spends work for a parity-odd tweaked key, and `02 || x` and
    /// `03 || x` are distinct secrets that one scalar spends
    #[test]
    fn key_path_parity() {
        let d = [4u8; 32];
        let internal = key(3);
        let t: Tweak = tweak(&internal.public_key(), None);
        let p = tweaked_secret_key(&internal, &t).unwrap();
        // Empty-tweak vector secret starts with 03.
        assert!(p.public_key().to_hex().starts_with("03"));
        let w = NutrootWitness::key_path(sign_digest(&p, &d));
        verify_witness(&p.public_key(), &w, &d, 0).unwrap();
        let mut even = p.public_key().to_bytes();
        even[0] = 0x02;
        verify_witness(&PublicKey::from_slice(&even).unwrap(), &w, &d, 0).unwrap();
    }

    #[test]
    fn key_path_rejects_control_without_leaf() {
        let d = [5u8; 32];
        let mut w = NutrootWitness::key_path(sign_digest(&key(3), &d));
        w.control = Some(Control {
            internal_key: key(3).public_key(),
            path: vec![],
        });
        assert!(matches!(
            verify_witness(&key(3).public_key(), &w, &d, 0),
            Err(Error::MalformedWitness(_))
        ));
    }

    /// Ordered verification is a single linear pass over `keys` (at most
    /// `keys.len()` Schnorr checks) and rejects out-of-order, duplicate, or
    /// non-verifying entries
    #[test]
    fn ordered_signature_verification_is_linear() {
        let d = [6u8; 32];
        let message = Message::from_digest(d);
        let keys: Vec<PublicKey> = (1..=15).map(|n| key(n).public_key()).collect();
        let sign = |n: u8| sign_digest(&key(n), &d);

        let check = |signatures: &[Signature]| {
            let mut calls = 0;
            let ok = verify_ordered_signatures(&keys, signatures, |key, signature| {
                calls += 1;
                verify_signature(key, signature, &message)
            });
            (ok, calls)
        };

        // 15 signatures in key order: one check per key.
        let all: Vec<Signature> = (1..=15).map(sign).collect();
        assert_eq!(check(&all), (true, 15));

        // Sparse subset in order: single forward scan, at most 15 checks.
        assert_eq!(check(&[sign(2), sign(10), sign(15)]), (true, 15));

        // Reversed order for all 15 keys fails on the very first key.
        let reversed: Vec<Signature> = (1..=15).rev().map(sign).collect();
        assert_eq!(check(&reversed), (false, 1));

        // Out-of-order subset is rejected in at most 15 checks.
        let (ok, calls) = check(&[sign(10), sign(2)]);
        assert!(!ok);
        assert!(calls <= 15, "{calls}");

        // The same key twice is rejected in at most 15 checks.
        let (ok, calls) = check(&[sign(4), sign(4)]);
        assert!(!ok);
        assert!(calls <= 15, "{calls}");

        // A valid entry followed by an unlisted key is rejected in at most 15 checks.
        assert_eq!(check(&[sign(1), sign(16)]), (false, 15));

        // A signature by an unlisted key is rejected in 15 checks.
        assert_eq!(check(&[sign(16)]), (false, 15));
    }

    #[test]
    fn shrincs_v1_script_path_verification() {
        use crate::nuts::nut10::nutroot::shrincs::{
            shrincs_keygen, SHRINCS_NUT13_SF_STRUCTURE, SHRINCS_SCRIPT_CTX,
        };

        let (sk1, pk1) = shrincs_keygen(&[0x01; 48], SHRINCS_NUT13_SF_STRUCTURE).unwrap();
        let (_sk2, pk2) = shrincs_keygen(&[0x02; 48], SHRINCS_NUT13_SF_STRUCTURE).unwrap();
        let (sk3, pk3) = shrincs_keygen(&[0x03; 48], SHRINCS_NUT13_SF_STRUCTURE).unwrap();

        let preimage = [0x55u8; 32];
        let hash = Sha256Hash::hash(&preimage).to_byte_array();
        let leaves = [
            Leaf::ShrincsThreshold {
                n: 2,
                keys: vec![pk1, pk2, pk3],
            }
            .to_leaf_bytes()
            .unwrap(),
            Leaf::ShrincsHashlock {
                n: 1,
                keys: vec![pk1],
                hash,
            }
            .to_leaf_bytes()
            .unwrap(),
        ];

        let internal_key = key(6).public_key();
        let root = merkle_root(&leaves).unwrap();
        let secret = tweaked_key(&internal_key, &tweak(&internal_key, Some(&root))).unwrap();
        let d = [0x42u8; 32];

        // 2-of-3 threshold: sk1 stateful (ctr=0) + sk3 stateless, in key order
        let sd0 = script_digest(&d, &leaves[0].hash());
        let sig1 = sk1
            .sign_stateful(&sd0, SHRINCS_SCRIPT_CTX, 0, None)
            .unwrap();
        let sig3 = sk3.sign_stateless(&sd0, SHRINCS_SCRIPT_CTX, None).unwrap();
        let w = NutrootWitness {
            signatures: vec![sig1.clone().into(), sig3.clone().into()],
            leaf: Some(leaves[0].clone()),
            control: Some(Control {
                internal_key,
                path: merkle_path(&leaves, 0).unwrap(),
            }),
            preimage: None,
        };
        // Round-trip through JSON
        let json = w.to_string();
        assert!(json.len() > 4096);
        assert!(json.len() <= super::super::MAX_V1_WITNESS_LEN);
        let parsed = NutrootWitness::from_str(&json).unwrap();
        assert_eq!(parsed, w);
        verify_witness(&secret, &parsed, &d, 0).unwrap();

        // Out of leaf key order must fail
        let out_of_order = NutrootWitness {
            signatures: vec![sig3.into(), sig1.into()],
            ..w.clone()
        };
        assert!(matches!(
            verify_witness(&secret, &out_of_order, &d, 0),
            Err(Error::InvalidSignature)
        ));

        // Uppercase hex in v1 signatures must be rejected on parse
        let upper_json = json.replace(
            &hex::encode(w.signatures[0].as_bytes()),
            &hex::encode(w.signatures[0].as_bytes()).to_uppercase(),
        );
        assert!(NutrootWitness::from_str(&upper_json).is_err());

        // Unsupported leaf signal must fail closed
        assert!(matches!(
            verify_witness_with_supported(&secret, &parsed, &d, 0, |s| s != "0101"),
            Err(Error::UnsupportedLeaf(ref s)) if s == "0101"
        ));

        // Hashlock v1 leaf with preimage
        let sd1 = script_digest(&d, &leaves[1].hash());
        let sig_h = sk1
            .sign_stateful(&sd1, SHRINCS_SCRIPT_CTX, 1, None)
            .unwrap();
        let wh = NutrootWitness {
            signatures: vec![sig_h.into()],
            leaf: Some(leaves[1].clone()),
            control: Some(Control {
                internal_key,
                path: merkle_path(&leaves, 1).unwrap(),
            }),
            preimage: Some(preimage.to_vec()),
        };
        verify_witness(&secret, &wh, &d, 0).unwrap();
    }
}
