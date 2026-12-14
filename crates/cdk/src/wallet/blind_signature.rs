use std::sync::Arc;

use crate::nuts::{verify_blind_signatures, BlindSignature, BlindedMessage, Id, Keys, LegacyDleq};
use crate::wallet::Wallet;
use crate::{Amount, Error};

/// How strictly returned signature amounts must match requested output amounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SignatureAmountValidation {
    /// Returned signature amounts must exactly match the requested output amounts.
    Exact,
    /// A zero-amount requested output is a placeholder and may receive any amount.
    AllowZeroAmountPlaceholder,
}

/// Validate mint-returned blind signatures against the wallet's requested outputs.
///
/// The mint controls the `amount` and `keyset_id` fields in each returned
/// [`BlindSignature`], so callers must verify those fields against the
/// corresponding premint blinded message before constructing wallet proofs.
///
/// Use [`SignatureAmountValidation::Exact`] for mint/swap responses where the
/// wallet requested a specific denomination. Use
/// [`SignatureAmountValidation::AllowZeroAmountPlaceholder`] for NUT-08/NUT-09
/// style outputs where the wallet sends amount `0` and the mint fills in the
/// actual change or restored amount. DLEQ proofs are optional for v0/v1
/// compatibility, but when present they are verified after the signature
/// metadata has been cross-checked. V3/BLS signatures must not include DLEQ
/// proof data and are verified together with one batched BLS pairing check.
pub(crate) async fn validate_mint_response_signatures<'a>(
    wallet: &Wallet,
    signatures: &[BlindSignature],
    blinded_messages: impl IntoIterator<Item = &'a BlindedMessage>,
    amount_validation: SignatureAmountValidation,
) -> Result<(), Error> {
    let blinded_messages = blinded_messages.into_iter().collect::<Vec<_>>();

    if signatures.len() != blinded_messages.len() {
        return Err(Error::InvalidMintResponse(format!(
            "mint signatures ({}) does not match secrets sent ({})",
            signatures.len(),
            blinded_messages.len()
        )));
    }

    let mut cached_keys: Option<(Id, Arc<Keys>)> = None;

    #[cfg(feature = "nut501")]
    let mut hybrid = Vec::new();
    let mut checks = Vec::with_capacity(signatures.len());
    for (sig, blinded_message) in signatures.iter().zip(blinded_messages) {
        let amount_matches = match amount_validation {
            SignatureAmountValidation::Exact => sig.amount == blinded_message.amount,
            SignatureAmountValidation::AllowZeroAmountPlaceholder => {
                blinded_message.amount == Amount::ZERO || sig.amount == blinded_message.amount
            }
        };

        if !amount_matches {
            return Err(Error::InvalidMintResponse(format!(
                "mint signature amount ({}) does not match requested amount ({})",
                sig.amount, blinded_message.amount
            )));
        }

        if sig.keyset_id != blinded_message.keyset_id {
            return Err(Error::InvalidMintResponse(format!(
                "mint signature keyset ({}) does not match requested keyset ({})",
                sig.keyset_id, blinded_message.keyset_id
            )));
        }

        let keys = match &cached_keys {
            Some((id, keys)) if *id == sig.keyset_id => keys,
            _ => {
                let loaded = wallet
                    .keyset_keys_with_policy(sig.keyset_id, Default::default())
                    .await?;
                &cached_keys.insert((sig.keyset_id, loaded)).1
            }
        };
        #[cfg(feature = "nut501")]
        if sig.keyset_id.get_version() == crate::nuts::KeySetVersion::Version03 {
            hybrid.push((keys.clone(), sig.clone(), blinded_message.clone()));
            continue;
        }
        let key = keys.amount_key(sig.amount).ok_or(Error::AmountKey)?;

        checks.push((sig.clone(), key, blinded_message.blinded_secret));
    }

    super::receive::proof_work(move || {
        #[cfg(feature = "nut501")]
        for (keys, sig, output) in hybrid {
            keys.verify_hybrid_promise(&sig, &output)?;
        }
        verify_blind_signatures(
            checks
                .iter()
                .map(|(sig, key, blinded_message)| (sig, *key, *blinded_message)),
            LegacyDleq::Optional,
        )
        .map_err(|_| Error::CouldNotVerifyDleq)
    })
    .await
}
