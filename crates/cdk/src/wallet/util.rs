//! Wallet Utility Functions

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use bitcoin::hashes::sha256::Hash as Sha256Hash;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::schnorr::Signature;
use bitcoin::XOnlyPublicKey;
use cdk_common::terminal::escape_control;

use crate::nuts::nut10::Kind;
use crate::nuts::{Conditions, Proof, Proofs, PublicKey, SecretKey};
use crate::util::hex;
use crate::wallet::Wallet;
use crate::Error;

/// Render a value without allowing terminal controls to reach a log sink.
pub(crate) fn escape_log_value<T>(value: &T) -> String
where
    T: fmt::Display + ?Sized,
{
    escape_control(&value.to_string())
}

/// Returns `true` if the proof has a P2PK (NUT-11) spending condition.
///
/// Checks `Kind::P2PK` specifically. HTLC proofs also carry a NUT-10 secret but require a
/// preimage to spend; they are intentionally excluded here because routing them through a swap
/// via signing keys alone would fail at the mint.
pub(crate) fn is_p2pk_locked(proof: &Proof) -> bool {
    match <crate::secret::Secret as TryInto<crate::nuts::nut10::Secret>>::try_into(
        proof.secret.clone(),
    ) {
        Ok(s) => s.kind() == Kind::P2PK,
        Err(_) => false,
    }
}

/// Collect all pubkeys that require a signature across a set of proofs.
///
/// For each proof with a recognised NUT-10 secret:
/// - P2PK: returns the data key (slot 0) and any condition/refund keys
/// - HTLC: returns condition/refund keys only (slot 0 is a hash, not a pubkey)
///
/// Proofs without a NUT-10 secret are skipped.
pub(crate) fn collect_p2pk_pubkeys(proofs: &Proofs) -> Result<Vec<PublicKey>, Error> {
    let mut result = Vec::new();

    for proof in proofs.iter() {
        let Ok(secret) = <crate::secret::Secret as TryInto<crate::nuts::nut10::Secret>>::try_into(
            proof.secret.clone(),
        ) else {
            continue;
        };

        let conditions: Result<Conditions, _> = secret
            .secret_data()
            .tags()
            .cloned()
            .unwrap_or_default()
            .try_into();

        let Ok(conditions) = conditions else {
            continue;
        };

        match secret.kind() {
            Kind::P2PK => {
                let data_key = PublicKey::from_str(secret.secret_data().data())?;
                result.push(data_key);
            }
            Kind::HTLC => {
                // HTLC slot 0 is a hash, not a pubkey.
            }
        }

        if let Some(cond_pubkeys) = conditions.pubkeys {
            result.extend(cond_pubkeys);
        }
        if let Some(refund_keys) = conditions.refund_keys {
            result.extend(refund_keys);
        }
    }

    Ok(result)
}

/// Sign P2PK-locked proofs using the provided signing keys.
///
/// For each proof with a recognised NUT-10 secret:
/// - P2PK: signs the data key (slot 0) and any condition keys (slots 1+)
/// - HTLC: signs condition keys (slots 1+) only; preimage injection is the caller's responsibility
///
/// Proofs without a NUT-10 secret, or with no matching signing key, are left unchanged.
/// Successfully signed P2BK proofs have their receiver-only ephemeral-key metadata removed.
pub(crate) fn sign_proofs(
    proofs: &mut Proofs,
    p2pk_signing_keys: &[SecretKey],
) -> Result<(), Error> {
    if p2pk_signing_keys.is_empty() {
        return Ok(());
    }

    let key_map: HashMap<XOnlyPublicKey, &SecretKey> = p2pk_signing_keys
        .iter()
        .map(|s| (s.x_only_public_key().0, s))
        .collect();

    for proof in proofs.iter_mut() {
        let Ok(secret) = <crate::secret::Secret as TryInto<crate::nuts::nut10::Secret>>::try_into(
            proof.secret.clone(),
        ) else {
            continue;
        };

        let conditions: Result<Conditions, _> = secret
            .secret_data()
            .tags()
            .cloned()
            .unwrap_or_default()
            .try_into();

        let Ok(conditions) = conditions else {
            continue;
        };

        let mut pubkeys = Vec::new();

        match secret.kind() {
            Kind::P2PK => {
                let data_key = PublicKey::from_str(secret.secret_data().data())?;
                pubkeys.push(data_key);
            }
            Kind::HTLC => {
                // HTLC slot 0 is a hash, not a pubkey.
                // Condition keys (slots 1+) may still need signing.
                // Preimage injection is handled separately by the caller.
            }
        }

        if let Some(mut cond_pubkeys) = conditions.pubkeys {
            pubkeys.append(&mut cond_pubkeys);
        }
        if let Some(mut refund_keys) = conditions.refund_keys {
            pubkeys.append(&mut refund_keys);
        }

        sign_proof_pubkeys(proof, secret.kind(), &pubkeys, &key_map)?;
    }

    Ok(())
}

/// Returns `true` if `proof` already carries a valid Schnorr signature for `pubkey`.
pub(crate) fn has_valid_signature(proof: &Proof, pubkey: &PublicKey) -> bool {
    proof
        .witness
        .as_ref()
        .and_then(|witness| witness.signatures())
        .unwrap_or_default()
        .iter()
        .filter_map(|signature| Signature::from_str(signature).ok())
        .any(|signature| pubkey.verify(proof.secret.as_bytes(), &signature).is_ok())
}

/// Sign the listed `pubkeys` slots on `proof` using `key_map`, skipping any key
/// that already has a valid signature on the proof.
///
/// `pubkeys` must preserve canonical NUT-28 slot order:
/// - P2PK: `[data, pubkeys..., refund_keys...]` (slots `0..`)
/// - HTLC: `[pubkeys..., refund_keys...]` (slots `1..`)
///
/// Successfully signed P2BK proofs have their receiver-only ephemeral-key metadata removed.
pub(crate) fn sign_proof_pubkeys<S>(
    proof: &mut Proof,
    kind: Kind,
    pubkeys: &[PublicKey],
    key_map: &HashMap<XOnlyPublicKey, S>,
) -> Result<(), Error>
where
    S: Borrow<SecretKey>,
{
    let ephemeral_key = proof.p2pk_e;
    if ephemeral_key.is_some() {
        if let Some(last_index) = pubkeys.len().checked_sub(1) {
            p2bk_slot(kind, last_index)?;
        }
    }

    let mut signed_with_ephemeral_key = false;
    for (i, pubkey) in pubkeys.iter().enumerate() {
        if has_valid_signature(proof, pubkey) {
            signed_with_ephemeral_key |= ephemeral_key.is_some();
            continue;
        }

        match ephemeral_key {
            Some(ephemeral_key) => {
                let slot = p2bk_slot(kind, i)?;
                for signing_key in key_map.values() {
                    let signing_key = signing_key.borrow();
                    if let Ok(r) = crate::nuts::nut28::ecdh_kdf(signing_key, &ephemeral_key, slot) {
                        if let Ok(derived_key) =
                            crate::nuts::nut28::derive_signing_key_bip340(signing_key, &r, pubkey)
                        {
                            proof.sign_p2pk(derived_key)?;
                            signed_with_ephemeral_key = true;
                            break;
                        }
                    }
                }
            }
            None => {
                if let Some(signing) = key_map.get(&pubkey.x_only_public_key()) {
                    proof.sign_p2pk(signing.borrow().clone())?;
                }
            }
        }
    }

    if signed_with_ephemeral_key {
        proof.p2pk_e = None;
    }

    Ok(())
}

/// Convert a key's position to a valid NUT-28 slot.
pub(crate) fn p2bk_slot(kind: Kind, index: usize) -> Result<u8, Error> {
    let slot = match kind {
        Kind::P2PK => index,
        Kind::HTLC => index.saturating_add(1),
    };
    let invalid_slot = || {
        Error::NUT11(crate::nuts::nut11::Error::TooManyPubkeys {
            slots: slot.saturating_add(1),
        })
    };
    if slot >= crate::nuts::nut10::MAX_LOCKING_SLOTS {
        return Err(invalid_slot());
    }
    u8::try_from(slot).map_err(|_| invalid_slot())
}

/// Verify the spending witness on every P2PK/HTLC-locked proof.
pub(crate) fn verify_locked_proofs(proofs: &Proofs) -> Result<(), Error> {
    for proof in proofs {
        let Ok(secret) = <crate::secret::Secret as TryInto<crate::nuts::nut10::Secret>>::try_into(
            proof.secret.clone(),
        ) else {
            continue;
        };

        match secret.kind() {
            Kind::P2PK => proof.verify_p2pk()?,
            Kind::HTLC => proof.verify_htlc()?,
        }
    }

    Ok(())
}

/// Build the signing key list for the given proofs by merging explicitly-provided keys with
/// any matching keys found in the wallet keyring.
///
/// Explicit keys take precedence; the keyring is only consulted for pubkeys not already
/// covered by the explicit set.
pub(crate) async fn merge_keyring_keys(
    wallet: &Wallet,
    proofs: &Proofs,
    explicit_keys: &[SecretKey],
) -> Result<Vec<SecretKey>, Error> {
    let mut keys = explicit_keys.to_vec();
    let covered: HashSet<XOnlyPublicKey> = keys.iter().map(|k| k.x_only_public_key().0).collect();

    let pubkeys = collect_p2pk_pubkeys(proofs)?;
    for pubkey in pubkeys {
        let x_only = pubkey.x_only_public_key();
        if !covered.contains(&x_only) {
            if let Some(secret_key) = wallet.get_signing_key(&pubkey).await? {
                keys.push(secret_key);
            }
        }
    }

    Ok(keys)
}

/// Attach HTLC preimages to matching HTLC-locked proofs.
///
/// Each preimage is hex-decoded and hashed; proofs whose HTLC hash matches a provided
/// preimage have it added to their witness. Proofs without a matching preimage are left
/// unchanged (e.g. refund-path spends after locktime need only a refund key signature).
pub(crate) fn add_htlc_preimages(proofs: &mut Proofs, preimages: &[String]) -> Result<(), Error> {
    if preimages.is_empty() {
        return Ok(());
    }

    let hashed_to_preimage: HashMap<String, &String> = preimages
        .iter()
        .map(|p| {
            let hex_bytes = hex::decode(p)?;
            Ok::<(String, &String), Error>((Sha256Hash::hash(&hex_bytes).to_string(), p))
        })
        .collect::<Result<HashMap<String, &String>, _>>()?;

    for proof in proofs.iter_mut() {
        let Ok(secret) = <crate::secret::Secret as TryInto<crate::nuts::nut10::Secret>>::try_into(
            proof.secret.clone(),
        ) else {
            continue;
        };

        if secret.kind() == Kind::HTLC {
            if let Some(preimage) = hashed_to_preimage.get(secret.secret_data().data()) {
                proof.add_preimage(preimage.to_string());
            }
        }
    }

    Ok(())
}

/// Extract token from text
pub fn token_from_text(text: &str) -> Option<&str> {
    let text = text.trim();
    if let Some(start) = text.find("cashu") {
        match text[start..].find(' ') {
            Some(end) => return Some(&text[start..(end + start)]),
            None => return Some(&text[start..]),
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;
    use crate::mint_url::MintUrl;
    use crate::nuts::nut28::{blind_public_key, ecdh_kdf};
    use crate::nuts::{CurrencyUnit, Id, Proof, SpendingConditions, Token};
    use crate::Amount;

    #[test]
    fn escape_log_value_neutralizes_terminal_and_bidi_controls() {
        let error = Error::HttpError(
            Some(500),
            "safe\u{1b}]52;c;clipboard\u{07}\r\u{85}\u{202e}".to_string(),
        );
        let escaped = escape_log_value(&error);

        assert_eq!(
            escaped,
            "Http transport error Some(500): safe\\e]52;c;clipboard\\a\\r\\u{85}\\u{202e}"
        );
        assert!(!escaped
            .chars()
            .any(|ch| { ch.is_control() || cdk_common::terminal::is_bidi_control_character(ch) }));
    }

    fn make_p2pk_proof(pubkey: PublicKey) -> Proof {
        let spending_conditions = SpendingConditions::new_p2pk(pubkey, None);
        let nut10_secret: crate::nuts::nut10::Secret = spending_conditions.try_into().unwrap();
        let secret: crate::secret::Secret = nut10_secret.try_into().unwrap();
        Proof::new(
            Amount::from(1),
            Id::from_str("00916bbf7ef91a36").unwrap(),
            secret,
            SecretKey::generate().public_key(),
        )
    }

    fn make_plain_proof() -> Proof {
        Proof::new(
            Amount::from(1),
            Id::from_str("00916bbf7ef91a36").unwrap(),
            crate::secret::Secret::generate(),
            SecretKey::generate().public_key(),
        )
    }

    #[test]
    fn sign_proofs_with_correct_key_adds_witness() {
        let secret_key = SecretKey::generate();
        let pubkey = secret_key.public_key();

        let mut proofs = vec![make_p2pk_proof(pubkey)];
        assert!(proofs[0].witness.is_none());

        sign_proofs(&mut proofs, &[secret_key]).unwrap();

        assert!(proofs[0].witness.is_some());
    }

    #[test]
    fn sign_proofs_does_not_duplicate_existing_signature() {
        let secret_key = SecretKey::generate();
        let pubkey = secret_key.public_key();
        let mut proofs = vec![make_p2pk_proof(pubkey)];

        sign_proofs(&mut proofs, std::slice::from_ref(&secret_key)).unwrap();
        let first_witness = proofs[0].witness.clone();

        sign_proofs(&mut proofs, &[secret_key]).unwrap();

        assert_eq!(proofs[0].witness, first_witness);
        assert!(proofs[0].verify_p2pk().is_ok());
    }

    #[test]
    fn sign_proofs_strips_p2bk_metadata_before_v4_token_round_trip() {
        let receiver_key = SecretKey::generate();
        let receiver_pubkey = receiver_key.public_key();
        let ephemeral_key = SecretKey::generate();
        let blinding = ecdh_kdf(&ephemeral_key, &receiver_pubkey, 0).unwrap();
        let blinded_pubkey = blind_public_key(&receiver_pubkey, &blinding).unwrap();
        let mut proof = make_p2pk_proof(blinded_pubkey);
        proof.p2pk_e = Some(ephemeral_key.public_key());
        let mut proofs = vec![proof];

        sign_proofs(&mut proofs, &[receiver_key]).unwrap();

        assert!(proofs[0].witness.is_some());
        assert!(proofs[0].p2pk_e.is_none());
        assert!(proofs[0].verify_p2pk().is_ok());

        let token = Token::new(
            MintUrl::from_str("https://mint.example.com").unwrap(),
            proofs,
            None,
            CurrencyUnit::Sat,
        );
        let Token::TokenV4(round_tripped) = Token::from_str(&token.to_string()).unwrap() else {
            panic!("Token::new must produce a V4 token");
        };
        let round_tripped_proof = &round_tripped.token[0].proofs[0];

        assert!(round_tripped_proof.witness.is_some());
        assert!(round_tripped_proof.p2pk_e.is_none());
    }

    #[test]
    fn p2bk_slot_checks_boundaries() {
        assert_eq!(p2bk_slot(Kind::P2PK, 0).unwrap(), 0);
        assert_eq!(p2bk_slot(Kind::P2PK, 10).unwrap(), 10);
        assert_eq!(p2bk_slot(Kind::HTLC, 0).unwrap(), 1);
        assert_eq!(p2bk_slot(Kind::HTLC, 9).unwrap(), 10);
        for index in [11, 255, 256, usize::MAX] {
            assert!(p2bk_slot(Kind::P2PK, index).is_err());
        }
        for index in [10, 254, 255, usize::MAX] {
            assert!(p2bk_slot(Kind::HTLC, index).is_err());
        }
    }

    #[test]
    fn sign_proofs_rejects_excess_p2bk_slots_only() {
        let signing_key = SecretKey::generate();
        let pubkey = SecretKey::generate().public_key();
        for kind in [Kind::P2PK, Kind::HTLC] {
            for key_count in [11, 256] {
                let mut tag = vec!["pubkeys".to_string()];
                tag.extend((0..key_count).map(|_| pubkey.to_string()));
                let data = match kind {
                    Kind::P2PK => pubkey.to_string(),
                    Kind::HTLC => "00".repeat(32),
                };
                let secret = serde_json::json!([kind, {
                    "nonce": "test",
                    "data": data,
                    "tags": [tag]
                }]);
                let mut proof = make_plain_proof();
                proof.secret = crate::secret::Secret::new(secret.to_string());
                let mut proofs = vec![proof];
                sign_proofs(&mut proofs, std::slice::from_ref(&signing_key)).unwrap();

                proofs[0].p2pk_e = Some(SecretKey::generate().public_key());
                assert!(matches!(
                    sign_proofs(&mut proofs, std::slice::from_ref(&signing_key)),
                    Err(Error::NUT11(
                        crate::nuts::nut11::Error::TooManyPubkeys { .. }
                    ))
                ));
                assert!(proofs[0].witness.is_none());
                assert!(proofs[0].p2pk_e.is_some());
            }
        }
    }

    #[test]
    fn sign_proofs_with_wrong_key_leaves_proof_unchanged() {
        let pubkey = SecretKey::generate().public_key();
        let wrong_key = SecretKey::generate();

        let mut proofs = vec![make_p2pk_proof(pubkey)];
        sign_proofs(&mut proofs, &[wrong_key]).unwrap();

        assert!(proofs[0].witness.is_none());
    }

    #[test]
    fn sign_proofs_with_plain_proof_is_noop() {
        let signing_key = SecretKey::generate();
        let mut proofs = vec![make_plain_proof()];

        sign_proofs(&mut proofs, &[signing_key]).unwrap();

        assert!(proofs[0].witness.is_none());
    }

    #[test]
    fn sign_proofs_with_empty_keys_is_noop() {
        let pubkey = SecretKey::generate().public_key();
        let mut proofs = vec![make_p2pk_proof(pubkey)];

        sign_proofs(&mut proofs, &[]).unwrap();

        assert!(proofs[0].witness.is_none());
    }

    #[test]
    fn test_token_from_text() {
        let text = " Here is some ecash: cashuAeyJ0b2tlbiI6W3sicHJvb2ZzIjpbeyJhbW91bnQiOjIsInNlY3JldCI6ImI2Zjk1ODIxYmZlNjUyYjYwZGQ2ZjYwMDU4N2UyZjNhOTk4MzVhMGMyNWI4MTQzODNlYWIwY2QzOWFiNDFjNzUiLCJDIjoiMDI1YWU4ZGEyOTY2Y2E5OGVmYjA5ZDcwOGMxM2FiZmEwZDkxNGUwYTk3OTE4MmFjMzQ4MDllMjYxODY5YTBhNDJlIiwicmVzZXJ2ZWQiOmZhbHNlLCJpZCI6IjAwOWExZjI5MzI1M2U0MWUifSx7ImFtb3VudCI6Miwic2VjcmV0IjoiZjU0Y2JjNmNhZWZmYTY5MTUyOTgyM2M1MjU1MDkwYjRhMDZjNGQ3ZDRjNzNhNDFlZTFkNDBlM2ExY2EzZGZhNyIsIkMiOiIwMjMyMTIzN2JlYjcyMWU3NGI1NzcwNWE5MjJjNjUxMGQwOTYyYzAzNzlhZDM0OTJhMDYwMDliZTAyNjA5ZjA3NTAiLCJyZXNlcnZlZCI6ZmFsc2UsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSJ9LHsiYW1vdW50IjoxLCJzZWNyZXQiOiJhNzdhM2NjODY4YWM4ZGU3YmNiOWMxMzJmZWI3YzEzMDY4Nzg3ODk5Yzk3YTk2NWE2ZThkZTFiMzliMmQ2NmQ3IiwiQyI6IjAzMTY0YTMxNWVhNjM0NGE5NWI2NzM1NzBkYzg0YmZlMTQ2NDhmMTQwM2EwMDJiZmJlMDhlNWFhMWE0NDQ0YWE0MCIsInJlc2VydmVkIjpmYWxzZSwiaWQiOiIwMDlhMWYyOTMyNTNlNDFlIn1dLCJtaW50IjoiaHR0cHM6Ly90ZXN0bnV0LmNhc2h1LnNwYWNlIn1dLCJ1bml0Ijoic2F0In0= fdfdfg
        sdfs";
        let token = token_from_text(text).unwrap();

        let token_str = "cashuAeyJ0b2tlbiI6W3sicHJvb2ZzIjpbeyJhbW91bnQiOjIsInNlY3JldCI6ImI2Zjk1ODIxYmZlNjUyYjYwZGQ2ZjYwMDU4N2UyZjNhOTk4MzVhMGMyNWI4MTQzODNlYWIwY2QzOWFiNDFjNzUiLCJDIjoiMDI1YWU4ZGEyOTY2Y2E5OGVmYjA5ZDcwOGMxM2FiZmEwZDkxNGUwYTk3OTE4MmFjMzQ4MDllMjYxODY5YTBhNDJlIiwicmVzZXJ2ZWQiOmZhbHNlLCJpZCI6IjAwOWExZjI5MzI1M2U0MWUifSx7ImFtb3VudCI6Miwic2VjcmV0IjoiZjU0Y2JjNmNhZWZmYTY5MTUyOTgyM2M1MjU1MDkwYjRhMDZjNGQ3ZDRjNzNhNDFlZTFkNDBlM2ExY2EzZGZhNyIsIkMiOiIwMjMyMTIzN2JlYjcyMWU3NGI1NzcwNWE5MjJjNjUxMGQwOTYyYzAzNzlhZDM0OTJhMDYwMDliZTAyNjA5ZjA3NTAiLCJyZXNlcnZlZCI6ZmFsc2UsImlkIjoiMDA5YTFmMjkzMjUzZTQxZSJ9LHsiYW1vdW50IjoxLCJzZWNyZXQiOiJhNzdhM2NjODY4YWM4ZGU3YmNiOWMxMzJmZWI3YzEzMDY4Nzg3ODk5Yzk3YTk2NWE2ZThkZTFiMzliMmQ2NmQ3IiwiQyI6IjAzMTY0YTMxNWVhNjM0NGE5NWI2NzM1NzBkYzg0YmZlMTQ2NDhmMTQwM2EwMDJiZmJlMDhlNWFhMWE0NDQ0YWE0MCIsInJlc2VydmVkIjpmYWxzZSwiaWQiOiIwMDlhMWYyOTMyNTNlNDFlIn1dLCJtaW50IjoiaHR0cHM6Ly90ZXN0bnV0LmNhc2h1LnNwYWNlIn1dLCJ1bml0Ijoic2F0In0=";

        assert_eq!(token, token_str)
    }

    #[test]
    fn sign_proofs_derives_htlc_example_proof_keys_from_slots_1_and_2() {
        // NUT-28 HTLC example proof (cashubtc/nuts#402): the hash lock
        // occupies slot 0 unblinded, the `pubkeys` key blinds at slot 1 and
        // the `refund` key at slot 2. A regression that numbers HTLC keys
        // from slot 0 fails to derive either key, so the proof is left
        // unsigned.
        let receiver_key = crate::nuts::SecretKey::from_hex(
            "ad37e8abd800be3e8272b14045873f4353327eedeb702b72ddcc5c5adff5129c",
        )
        .unwrap();
        let ephemeral_key = crate::nuts::SecretKey::from_hex(
            "1cedb9df0c6872188b560ace9e35fd55c2532d53e19ae65b46159073886482ca",
        )
        .unwrap();

        let secret = crate::secret::Secret::from_str(
            "[\"HTLC\",{\"nonce\":\"8b1f18aa85a2787903cfdc776fde0b8555bdb126eea02b05cd84de06a4f4b551\",\"data\":\"ec4916dd28fc4c10d78e287ca5d9cc51ee1ae73cbfde08c6b37324cbfaac8bc5\",\"tags\":[[\"pubkeys\",\"0352fb6d93360b7c2538eedf3c861f32ea5883fceec9f3e573d9d84377420da838\"],[\"locktime\",\"1689418329\"],[\"refund\",\"03667361ca925065dcafea0a705ba49e75bdd7975751fcc933e05953463c79fff1\"]]}]",
        )
        .unwrap();
        let mut proof = Proof::new(
            Amount::from(64),
            Id::from_str("009a1f293253e41e").unwrap(),
            secret,
            PublicKey::from_hex(
                "0270aba098c920adafa1ce75acefb06d8cc541ef80270f70cc7b66375b789ed9be",
            )
            .unwrap(),
        );
        proof.p2pk_e = Some(ephemeral_key.public_key());
        let mut proofs = vec![proof];

        sign_proofs(&mut proofs, &[receiver_key]).unwrap();

        // The receiver-only ephemeral-key metadata is stripped.
        assert!(proofs[0].witness.is_some());
        assert!(proofs[0].p2pk_e.is_none());

        // Without a preimage, the expired locktime requires the slot 2
        // refund signature produced by sign_proofs.
        assert!(proofs[0].verify_htlc().is_ok());

        // With the valid preimage, verification requires the slot 1
        // receiver signature instead.
        proofs[0].add_preimage(
            "0000000000000000000000000000000000000000000000000000000000000001".to_string(),
        );
        assert!(proofs[0].verify_htlc().is_ok());
    }
}
