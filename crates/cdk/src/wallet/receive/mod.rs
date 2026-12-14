//! Receive module for the wallet.
//!
//! This module provides functionality for receiving ecash tokens and proofs.

use core::fmt;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use cdk_common::wallet::KeysetLoadPolicy;
use serde::de::{IgnoredAny, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::value::RawValue;
use tracing::instrument;

use crate::mint_url::MintUrl;
use crate::nuts::nut00::{self, ProofsMethods};
use crate::nuts::{
    verify_proof_signatures, CurrencyUnit, Id, Keys, LegacyDleq, PaymentRequestPayload, Proofs,
    Token,
};
use crate::{ensure_cdk, Amount, Error, Wallet};

pub(crate) mod saga;

pub use cdk_common::wallet::ReceiveOptions;
use saga::ReceiveSaga;

/// Wallet ceiling for proofs in a single receipt, matching the default CDK mint input limit.
pub const MAX_RECEIVE_PROOFS: usize = 1000;

// A binary token or payment payload is bounded before cloning or decoding, including
// fields outside the proof arrays. The text limit allows Base64 expansion and its prefix.
const MAX_RECEIVE_BYTES: usize = 1_048_576;
const MAX_ENCODED_TOKEN_BYTES: usize = 6 + 4 * MAX_RECEIVE_BYTES.div_ceil(3);

pub(super) fn check_proof_count(actual: usize, max: usize) -> Result<(), Error> {
    ensure_cdk!(actual <= max, Error::MaxInputsExceeded { actual, max });
    Ok(())
}

fn check_size(actual: usize, max: usize) -> Result<(), Error> {
    ensure_cdk!(
        actual <= max,
        Error::RequestFieldTooLarge {
            field: "token".to_owned(),
            actual,
            max,
        }
    );
    Ok(())
}

fn token_error(error: nut00::Error) -> Error {
    match error {
        nut00::Error::TooManyProofs { actual, max } => Error::MaxInputsExceeded { actual, max },
        error => error.into(),
    }
}

/// Bound simultaneous CPU-heavy wallet work across wallets, including after
/// cancellation of a caller while its blocking job is still running.
pub(super) async fn proof_work<T, F>(work: F) -> Result<T, Error>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, Error> + Send + 'static,
{
    #[cfg(not(target_arch = "wasm32"))]
    {
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let slot = SLOTS.acquire().await.map_err(|_| Error::Internal)?;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            work()
        })
        .await
        .map_err(|_| Error::Internal)?
    }
    #[cfg(target_arch = "wasm32")]
    work()
}

/// Decode an incoming token with wallet receipt limits, before inspecting its mint or proofs.
pub async fn decode_received_token(encoded_token: &str) -> Result<Token, Error> {
    check_size(encoded_token.len(), MAX_ENCODED_TOKEN_BYTES)?;
    let encoded_token = encoded_token.to_owned();
    proof_work(move || {
        Token::from_str_with_proof_limit(&encoded_token, MAX_RECEIVE_PROOFS).map_err(token_error)
    })
    .await
}

enum BoundedRawProofs<'a> {
    WithinLimit(Vec<&'a RawValue>),
    Exceeded(usize),
}

fn deserialize_bounded_raw_proofs<'de, D>(
    deserializer: D,
) -> Result<BoundedRawProofs<'de>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct BoundedProofsVisitor;

    impl<'de> Visitor<'de> for BoundedProofsVisitor {
        type Value = BoundedRawProofs<'de>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a sequence of proofs")
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let capacity = seq.size_hint().unwrap_or(0).min(MAX_RECEIVE_PROOFS);
            let mut raw_proofs = Vec::with_capacity(capacity);
            let mut count = 0usize;

            while count < MAX_RECEIVE_PROOFS {
                match seq.next_element::<&'de RawValue>()? {
                    Some(raw) => {
                        raw_proofs.push(raw);
                        count += 1;
                    }
                    None => return Ok(BoundedRawProofs::WithinLimit(raw_proofs)),
                }
            }

            if seq.next_element::<IgnoredAny>()?.is_some() {
                drop(raw_proofs);
                count += 1;
                while seq.next_element::<IgnoredAny>()?.is_some() {
                    count += 1;
                }
                return Ok(BoundedRawProofs::Exceeded(count));
            }

            Ok(BoundedRawProofs::WithinLimit(raw_proofs))
        }
    }

    deserializer.deserialize_seq(BoundedProofsVisitor)
}

/// Decode incoming payment request JSON under the wallet's receipt limits.
pub async fn decode_payment_request_payload(json: String) -> Result<PaymentRequestPayload, Error> {
    check_size(json.len(), MAX_RECEIVE_BYTES)?;
    proof_work(move || {
        #[derive(Deserialize)]
        struct BoundedPayload<'a> {
            id: Option<String>,
            memo: Option<String>,
            mint: MintUrl,
            unit: CurrencyUnit,
            #[serde(borrow, deserialize_with = "deserialize_bounded_raw_proofs")]
            proofs: BoundedRawProofs<'a>,
            #[serde(default, deserialize_with = "cashu_pq_batches")]
            pq_proofs: Option<Vec<cdk_common::nut00::pq::PqBatchProof>>,
        }

        fn cashu_pq_batches<'de, D: serde::Deserializer<'de>>(
            d: D,
        ) -> Result<Option<Vec<cdk_common::nut00::pq::PqBatchProof>>, D::Error> {
            Vec::deserialize(d).map(Some)
        }
        let payload: BoundedPayload<'_> = serde_json::from_str(&json)?;
        let raw_proofs = match payload.proofs {
            BoundedRawProofs::WithinLimit(raw_proofs) => raw_proofs,
            BoundedRawProofs::Exceeded(actual) => {
                return Err(Error::MaxInputsExceeded {
                    actual,
                    max: MAX_RECEIVE_PROOFS,
                });
            }
        };
        let mut proofs = raw_proofs
            .into_iter()
            .map(|raw| serde_json::from_str(raw.get()))
            .collect::<Result<Proofs, _>>()?;
        cdk_common::nut00::pq::attach(&mut proofs, payload.pq_proofs)
            .map_err(|e| Error::Custom(e.to_owned()))?;
        Ok(PaymentRequestPayload {
            id: payload.id,
            memo: payload.memo,
            mint: payload.mint,
            unit: payload.unit,
            proofs,
        })
    })
    .await
}

impl Wallet {
    pub(super) async fn verify_received_signatures(
        &self,
        proofs: Proofs,
        policy: KeysetLoadPolicy,
        dleq: LegacyDleq,
    ) -> Result<Proofs, Error> {
        let mut keysets: HashMap<Id, Arc<Keys>> = HashMap::new();
        let mut signed = Vec::new();

        for (index, proof) in proofs.iter().enumerate() {
            if proof.requires_signature_verification(dleq) {
                let keys = match keysets.entry(proof.keyset_id) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => entry.insert(
                        self.keyset_keys_with_policy(proof.keyset_id, policy)
                            .await?,
                    ),
                };
                #[cfg(feature = "nut501")]
                if proof.keyset_id.get_version() == crate::nuts::KeySetVersion::Version03 {
                    continue;
                }
                signed.push((
                    index,
                    keys.amount_key(proof.amount).ok_or(Error::AmountKey)?,
                ));
            }
        }
        if keysets.is_empty() {
            return Ok(proofs);
        }
        proof_work(move || {
            #[cfg(feature = "nut501")]
            cdk_common::nuts::nut501::batch::verify_transfer_inputs(&proofs, |id| {
                keysets.get(&id).map(|k| k.as_ref().clone())
            })?;
            verify_proof_signatures(signed.into_iter().map(|(i, k)| (&proofs[i], k)), dleq)
                .map_err(|_| Error::CouldNotVerifyDleq)?;
            Ok(proofs)
        })
        .await
    }

    /// Receive proofs using the saga pattern
    ///
    /// This is the internal implementation that uses the saga pattern
    /// for proper crash recovery and compensation. Duplicate proof identifiers
    /// are rejected before any mint requests or database writes. Wallets accept at most
    /// [`MAX_RECEIVE_PROOFS`] per receipt, subject to the mint's advertised array limit.
    #[instrument(skip_all)]
    pub async fn receive_proofs(
        &self,
        proofs: Proofs,
        opts: ReceiveOptions,
        memo: Option<String>,
        token: Option<String>,
    ) -> Result<Amount, Error> {
        check_proof_count(proofs.len(), MAX_RECEIVE_PROOFS)?;
        let proofs = proof_work(move || {
            // NUT-00 receive-time verification counts each secret at most once,
            // even across keyset versions with different hash-to-curve functions.
            let mut seen_secrets = HashSet::with_capacity(proofs.len());
            for proof in &proofs {
                ensure_cdk!(
                    seen_secrets.insert(&proof.secret),
                    nut00::Error::DuplicateProofs.into()
                );
            }
            let ys = proofs.ys()?;
            ensure_cdk!(
                ys.iter().collect::<HashSet<_>>().len() == ys.len(),
                nut00::Error::DuplicateProofs.into()
            );
            Ok(proofs)
        })
        .await?;

        self.retry_on_inactive_keyset(|| async {
            let saga = ReceiveSaga::new(self);
            let saga = saga
                .prepare(proofs.clone(), opts.clone(), memo.clone(), token.clone())
                .await?;
            let saga = saga.execute().await?;
            Ok(saga.into_amount())
        })
        .await
    }

    /// Receive
    ///
    /// For a requested payment, set `ReceiveOptions::payment_request_lock`
    /// to check each proof against the request's lock, including the exact
    /// nutroot tree. Script-only payments use the supplied
    /// signing keys and hashlock preimages to sweep a satisfiable leaf.
    /// # Synopsis
    /// ```rust, no_run
    ///  use std::sync::Arc;
    ///
    ///  use cdk::amount::SplitTarget;
    ///  use cdk_sqlite::wallet::memory;
    ///  use cdk::nuts::CurrencyUnit;
    ///  use cdk::wallet::{ReceiveOptions, Wallet};
    ///  use rand::random;
    ///
    /// #[tokio::main]
    /// async fn main() -> anyhow::Result<()> {
    ///  let seed = random::<[u8; 64]>();
    ///  let mint_url = "https://testnut.cashudevkit.org";
    ///  let unit = CurrencyUnit::Sat;
    ///
    ///  let localstore = memory::empty().await?;
    ///  let wallet = Wallet::new(mint_url, unit, Arc::new(localstore), seed, None).unwrap();
    ///  let token = "cashuAeyJ0b2tlbiI6W3sicHJvb2ZzIjpbeyJhbW91bnQiOjEsInNlY3JldCI6ImI0ZjVlNDAxMDJhMzhiYjg3NDNiOTkwMzU5MTU1MGYyZGEzZTQxNWEzMzU0OTUyN2M2MmM5ZDc5MGVmYjM3MDUiLCJDIjoiMDIzYmU1M2U4YzYwNTMwZWVhOWIzOTQzZmRhMWEyY2U3MWM3YjNmMGNmMGRjNmQ4NDZmYTc2NWFhZjc3OWZhODFkIiwiaWQiOiIwMDlhMWYyOTMyNTNlNDFlIn1dLCJtaW50IjoiaHR0cHM6Ly90ZXN0bnV0LmNhc2h1LnNwYWNlIn1dLCJ1bml0Ijoic2F0In0=";
    ///  let amount_receive = wallet.receive(token, ReceiveOptions::default()).await?;
    ///  Ok(())
    /// }
    /// ```
    #[instrument(skip_all)]
    pub async fn receive(
        &self,
        encoded_token: &str,
        opts: ReceiveOptions,
    ) -> Result<Amount, Error> {
        let token = decode_received_token(encoded_token).await?;
        self.receive_token(token, opts, encoded_token.to_owned())
            .await
    }

    async fn receive_token(
        &self,
        token: Token,
        opts: ReceiveOptions,
        encoded_token: String,
    ) -> Result<Amount, Error> {
        let unit = token.unit().unwrap_or_default();

        ensure_cdk!(unit == self.unit, Error::UnsupportedUnit);

        let proofs = self.token_proofs(&token).await?;

        if let Token::TokenV3(token) = &token {
            ensure_cdk!(!token.is_multi_mint(), Error::MultiMintTokenNotSupported);
        }

        ensure_cdk!(self.mint_url == token.mint_url()?, Error::IncorrectMint);

        let amount = self
            .receive_proofs(proofs, opts, token.memo().clone(), Some(encoded_token))
            .await?;

        Ok(amount)
    }

    /// Receive
    /// # Synopsis
    /// ```rust, no_run
    ///  use std::sync::Arc;
    ///
    ///  use cdk::amount::SplitTarget;
    ///  use cdk_sqlite::wallet::memory;
    ///  use cdk::nuts::CurrencyUnit;
    ///  use cdk::wallet::{ReceiveOptions, Wallet};
    ///  use cdk::util::hex;
    ///  use rand::random;
    ///
    /// #[tokio::main]
    /// async fn main() -> anyhow::Result<()> {
    ///  let seed = random::<[u8; 64]>();
    ///  let mint_url = "https://testnut.cashudevkit.org";
    ///  let unit = CurrencyUnit::Sat;
    ///
    ///  let localstore = memory::empty().await?;
    ///  let wallet = Wallet::new(mint_url, unit, Arc::new(localstore), seed, None).unwrap();
    ///  let token_raw = hex::decode("6372617742a4617481a261694800ad268c4d1f5826617081a3616101617378403961366462623834376264323332626137366462306466313937323136623239643362386363313435353363643237383237666331636339343266656462346561635821038618543ffb6b8695df4ad4babcde92a34a96bdcd97dcee0d7ccf98d4721267926164695468616e6b20796f75616d75687474703a2f2f6c6f63616c686f73743a33333338617563736174").unwrap();
    ///  let amount_receive = wallet.receive_raw(&token_raw, ReceiveOptions::default()).await?;
    ///  Ok(())
    /// }
    /// ```
    #[instrument(skip_all)]
    pub async fn receive_raw(
        &self,
        binary_token: &[u8],
        opts: ReceiveOptions,
    ) -> Result<Amount, Error> {
        check_size(binary_token.len(), MAX_RECEIVE_BYTES + 5)?;
        let bytes = binary_token.to_vec();
        let (token, encoded) = proof_work(move || {
            let token = Token::from_raw_with_proof_limit(&bytes, MAX_RECEIVE_PROOFS)
                .map_err(token_error)?;
            let encoded = token.to_string();
            Ok((token, encoded))
        })
        .await?;
        self.receive_token(token, opts, encoded).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn payment_payload_rejects_excess_proofs_before_point_decoding() {
        let limit = MAX_RECEIVE_PROOFS;
        let payload = serde_json::json!({
            "mint": "https://mint.test",
            "unit": "sat",
            "proofs": vec![serde_json::Value::Null; limit + 1],
        });
        let result = decode_payment_request_payload(payload.to_string()).await;
        assert!(
            matches!(result, Err(Error::MaxInputsExceeded { actual, max }) if actual == limit + 1 && max == limit)
        );
    }

    #[tokio::test]
    async fn payment_payload_decodes_within_limit() {
        let expected = PaymentRequestPayload {
            id: Some("req-1".to_owned()),
            memo: Some("thanks".to_owned()),
            mint: "https://mint.test".parse().unwrap(),
            unit: CurrencyUnit::Sat,
            proofs: vec![],
        };
        let encoded = serde_json::to_string(&expected).unwrap();
        let decoded = decode_payment_request_payload(encoded).await.unwrap();
        assert_eq!(decoded, expected);

        let minimal = serde_json::json!({
            "mint": "https://mint.test",
            "unit": "sat",
            "proofs": [],
        });
        let decoded = decode_payment_request_payload(minimal.to_string())
            .await
            .unwrap();
        assert_eq!(decoded.id, None);
        assert_eq!(decoded.memo, None);
        assert!(decoded.proofs.is_empty());
    }

    #[tokio::test]
    async fn receive_rejects_duplicate_secret_across_keyset_versions() {
        use std::sync::Arc;

        use crate::dhke::hash_secret_to_curve;
        use crate::nuts::{Id, KeySetInfo, Proof};
        use crate::secret::Secret;
        use crate::wallet::test_utils::{
            create_test_db, create_test_wallet_with_mock, test_mint_info, test_mint_url,
            MockMintConnector,
        };

        let db = create_test_db().await;
        let mint_url = test_mint_url();
        let legacy_id: Id = "009a1f293253e41e".parse().unwrap();
        let v3_id: Id = format!("02{}", "ab".repeat(32)).parse().unwrap();
        let keysets = vec![
            KeySetInfo {
                id: legacy_id,
                unit: CurrencyUnit::Sat,
                active: true,
                input_fee_ppk: 0,
                final_expiry: None,
                hybrid: None,
            },
            KeySetInfo {
                id: v3_id,
                unit: CurrencyUnit::Sat,
                active: true,
                input_fee_ppk: 0,
                final_expiry: None,
                hybrid: None,
            },
        ];
        db.add_mint(mint_url.clone(), Some(test_mint_info()))
            .await
            .unwrap();
        db.add_mint_keysets(mint_url.clone(), keysets.clone())
            .await
            .unwrap();

        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_mint_info_response(Ok(test_mint_info()));
        mock_client.set_mint_keysets_response(Ok(crate::nuts::KeysetResponse { keysets }));

        let wallet = create_test_wallet_with_mock(db, mock_client).await;
        let (secret, _) = Secret::generate_v3();
        let legacy_proof = Proof::new(
            Amount::from(1),
            legacy_id,
            secret.clone(),
            hash_secret_to_curve(&secret, legacy_id.get_version()).unwrap(),
        );
        let v3_proof = Proof::new(
            Amount::from(1),
            v3_id,
            secret.clone(),
            hash_secret_to_curve(&secret, v3_id.get_version()).unwrap(),
        );
        let proofs = vec![legacy_proof, v3_proof];

        let direct = wallet
            .receive_proofs(proofs.clone(), ReceiveOptions::default(), None, None)
            .await;
        assert!(
            matches!(direct, Err(Error::NUT00(nut00::Error::DuplicateProofs))),
            "expected DuplicateProofs, got {direct:?}"
        );

        let token = Token::new(mint_url, proofs, None, CurrencyUnit::Sat).to_string();
        let from_token = wallet.receive(&token, ReceiveOptions::default()).await;
        assert!(
            matches!(from_token, Err(Error::NUT00(nut00::Error::DuplicateProofs))),
            "expected DuplicateProofs, got {from_token:?}"
        );
    }
}
