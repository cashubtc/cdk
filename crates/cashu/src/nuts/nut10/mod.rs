//! NUT-10: Spending conditions
//!
//! <https://github.com/cashubtc/nuts/blob/main/10.md>

use std::fmt;

use serde::{Deserialize, Serialize};

use super::Proofs;
use crate::{nut11, nut14};

pub mod error;
pub mod secret;
pub mod spending_conditions;

pub use self::error::Error;
pub use self::secret::Secret;
pub use self::spending_conditions::SpendingConditions;
pub use crate::nuts::nut11::{tag, Conditions, Tag, TagKind, MAX_LOCKING_SLOTS};

///  NUT10 Secret Kind
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Kind {
    /// NUT-11 P2PK
    P2PK,
    /// NUT-14 HTLC
    HTLC,
}

/// Secret Date
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SecretData {
    /// Unique random string
    nonce: String,
    /// Expresses the spending condition specific to each kind
    data: String,
    /// Additional data committed to and can be used for feature extensions
    #[serde(skip_serializing_if = "Option::is_none")]
    tags: Option<Vec<Vec<String>>>,
}

impl fmt::Debug for SecretData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretData")
            .field("nonce", &"[REDACTED]")
            .field("data", &"[REDACTED]")
            .field("tags", &self.tags.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl SecretData {
    /// Create new [`SecretData`]
    pub fn new<S, V>(data: S, tags: Option<V>) -> Self
    where
        S: Into<String>,
        V: Into<Vec<Vec<String>>>,
    {
        let nonce = crate::secret::Secret::generate().to_string();

        Self {
            nonce,
            data: data.into(),
            tags: tags.map(Into::into),
        }
    }

    /// Get the nonce
    pub fn nonce(&self) -> &str {
        &self.nonce
    }

    /// Get the data
    pub fn data(&self) -> &str {
        &self.data
    }

    /// Get the tags
    pub fn tags(&self) -> Option<&Vec<Vec<String>>> {
        self.tags.as_ref()
    }
}

/// Trait for requests that spend proofs (SwapRequest, MeltRequest)
pub trait SpendingConditionVerification {
    /// Get the input proofs
    fn inputs(&self) -> &Proofs;

    /// Construct the message to sign for SIG_ALL verification
    ///
    /// This concatenates all relevant transaction data that must be signed.
    /// For swap: input secrets + output blinded messages
    /// For melt: input secrets + quote/payment request
    fn sig_all_msg_to_sign(&self) -> String;

    /// Check if at least one proof in the set has SIG_ALL flag set
    ///
    /// SIG_ALL requires all proofs in the transaction to be signed.
    /// If any proof has this flag, we need to verify signatures on all proofs.
    fn has_at_least_one_sig_all(&self) -> Result<bool, Error> {
        for proof in self.inputs() {
            if !proof.secret.looks_like_nut10() {
                if proof.witness.is_some() {
                    return Err(Error::NUT11(nut11::Error::IncorrectWitnessKind));
                }
                continue;
            }
            // Try to extract spending conditions from the proof's secret
            if let Ok(spending_conditions) = super::SpendingConditions::try_from(&proof.secret) {
                // Check for SIG_ALL flag in either P2PK or HTLC conditions
                let has_sig_all = match spending_conditions {
                    super::SpendingConditions::P2PKConditions { conditions, .. } => conditions
                        .map(|c| c.sig_flag == super::SigFlag::SigAll)
                        .unwrap_or(false),
                    super::SpendingConditions::HTLCConditions { conditions, .. } => conditions
                        .map(|c| c.sig_flag == super::SigFlag::SigAll)
                        .unwrap_or(false),
                };

                if has_sig_all {
                    return Ok(true);
                }
            } else if proof.witness.is_some() {
                return Err(Error::NUT11(nut11::Error::IncorrectWitnessKind));
            }
        }

        Ok(false)
    }

    /// Verify all inputs meet SIG_ALL requirements per NUT-11
    ///
    /// When any input has SIG_ALL, all inputs must have:
    /// 1. Same kind (P2PK or HTLC)
    /// 2. SIG_ALL flag set
    /// 3. Same Secret.data
    /// 4. Same Secret.tags
    fn verify_all_inputs_match_for_sig_all(&self) -> Result<(), Error> {
        let inputs = self.inputs();

        // Get first input's properties
        let first_input = inputs.first().ok_or(Error::SpendConditionsNotMet)?;
        let first_secret = Secret::try_from(&first_input.secret)?;
        let first_kind = first_secret.kind();
        let first_data = first_secret.secret_data().data();
        let first_tags = first_secret.secret_data().tags();

        // Get first input's conditions to check SIG_ALL flag
        let first_conditions =
            super::Conditions::try_from(first_tags.cloned().unwrap_or_default())?;

        // Verify first input has SIG_ALL (it should, since we only call this function when SIG_ALL is detected)
        if first_conditions.sig_flag != super::SigFlag::SigAll {
            return Err(Error::SpendConditionsNotMet);
        }

        // Verify all remaining inputs match
        for proof in inputs.iter().skip(1) {
            let secret = Secret::try_from(&proof.secret)?;

            // Check kind matches
            if secret.kind() != first_kind {
                return Err(Error::SpendConditionsNotMet);
            }

            // Check data matches
            if secret.secret_data().data() != first_data {
                return Err(Error::SpendConditionsNotMet);
            }

            // Check tags match (this also ensures SIG_ALL flag matches, since sig_flag is part of tags)
            if secret.secret_data().tags() != first_tags {
                return Err(Error::SpendConditionsNotMet);
            }
        }

        Ok(())
    }

    /// Verify spending conditions for this transaction
    ///
    /// This is the main entry point for spending condition verification.
    /// It checks if any input has SIG_ALL and dispatches to the appropriate verification path.
    fn verify_spending_conditions(&self) -> Result<(), Error> {
        // Check if any input has SIG_ALL flag
        if self.has_at_least_one_sig_all()? {
            // at least one input has SIG_ALL
            self.verify_full_sig_all_check()
        } else {
            // none of the inputs are SIG_ALL, so we can simply check
            // each independently and verify any spending conditions
            // that may - or may not - be there.
            self.verify_inputs_individually()
        }
    }

    /// Verify spending conditions when SIG_ALL is present
    ///
    /// When SIG_ALL is set, all proofs in the transaction must be signed together.
    fn verify_full_sig_all_check(&self) -> Result<(), Error> {
        debug_assert!(
            self.has_at_least_one_sig_all()?,
            "verify_full_sig_all_check() called on proofs without SIG_ALL. This shouldn't happen"
        );
        // Verify all inputs meet SIG_ALL requirements per NUT-11:
        // All inputs must have: (1) same kind, (2) SIG_ALL flag, (3) same data, (4) same tags
        self.verify_all_inputs_match_for_sig_all()?;

        // Get the first input to determine the kind
        let first_input = self.inputs().first().ok_or(Error::SpendConditionsNotMet)?;
        let first_secret =
            Secret::try_from(&first_input.secret).map_err(|_| Error::IncorrectSecretKind)?;

        // Dispatch based on secret kind
        match first_secret.kind() {
            Kind::P2PK => {
                nut11::verify_sig_all_p2pk(first_input, self.sig_all_msg_to_sign())?;
            }
            Kind::HTLC => {
                nut14::verify_sig_all_htlc(first_input, self.sig_all_msg_to_sign())?;
            }
        }

        Ok(())
    }

    /// Verify spending conditions for each input individually
    ///
    /// Handles SIG_INPUTS mode, non-NUT-10 secrets, and any other case where inputs
    /// are verified independently rather than as a group.
    /// This function will NOT be called if any input has SIG_ALL.
    fn verify_inputs_individually(&self) -> Result<(), Error> {
        debug_assert!(
            !(self.has_at_least_one_sig_all()?),
            "verify_inputs_individually() called on SIG_ALL. This shouldn't happen"
        );
        for proof in self.inputs() {
            if !proof.secret.looks_like_nut10() {
                continue;
            }
            // Check if secret is a nut10 secret with conditions
            if let Ok(secret) = Secret::try_from(&proof.secret) {
                // Verify this function isn't being called with SIG_ALL proofs (development check)
                if let Ok(conditions) = super::Conditions::try_from(
                    secret.secret_data().tags().cloned().unwrap_or_default(),
                ) {
                    debug_assert!(
                        conditions.sig_flag != super::SigFlag::SigAll,
                        "verify_inputs_individually called with SIG_ALL proof - this is a bug"
                    );
                }

                match secret.kind() {
                    Kind::P2PK => {
                        proof.verify_p2pk()?;
                    }
                    Kind::HTLC => {
                        proof.verify_htlc()?;
                    }
                }
            }
            // If not a nut10 secret, skip verification (plain secret)
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::assert_eq;
    use std::str::FromStr;

    use super::*;
    use crate::nuts::{Id, Proof, SecretKey, SigFlag};
    use crate::{Amount, Proofs};

    struct TestSpendRequest {
        inputs: Proofs,
    }

    impl SpendingConditionVerification for TestSpendRequest {
        fn inputs(&self) -> &Proofs {
            &self.inputs
        }

        fn sig_all_msg_to_sign(&self) -> String {
            "test message".to_string()
        }
    }

    fn p2pk_proof_with_sig_flag(sig_flag: SigFlag) -> Proof {
        let secret_key = SecretKey::generate();
        let pubkey = secret_key.public_key();
        let secret: crate::secret::Secret = SpendingConditions::new_p2pk(
            pubkey,
            Some(Conditions {
                sig_flag,
                ..Default::default()
            }),
        )
        .try_into()
        .unwrap();

        Proof {
            amount: Amount::ONE,
            keyset_id: Id::from_str("009a1f293253e41e").unwrap(),
            secret,
            c: pubkey,
            witness: None,
            dleq: None,
            p2pk_e: None,
        }
    }

    #[test]
    fn test_duplicate_tag_proof_is_rejected() {
        // With the first locktime read alone, this lock would be expired and open.
        let secret = Secret::new(
            Kind::P2PK,
            SecretData::new(
                SecretKey::generate().public_key().to_string(),
                Some(vec![
                    vec!["locktime".to_string(), "1".to_string()],
                    vec!["locktime".to_string(), "2".to_string()],
                ]),
            ),
        );
        let mut proof = p2pk_proof_with_sig_flag(SigFlag::SigInputs);
        proof.secret = secret.try_into().unwrap();

        let request = TestSpendRequest {
            inputs: vec![proof],
        };

        assert!(request.verify_spending_conditions().is_err());
    }

    #[test]
    fn test_secret_serialize() {
        let secret_data = SecretData::new(
            "026562efcfadc8e86d44da6a8adf80633d974302e62c850774db1fb36ff4cc7198".to_string(),
            Some(vec![vec![
                "key".to_string(),
                "value1".to_string(),
                "value2".to_string(),
            ]]),
        );

        let secret = Secret::new(Kind::P2PK, secret_data.clone());

        let secret_str = format!(
            r#"["P2PK",{{"nonce":"{}","data":"026562efcfadc8e86d44da6a8adf80633d974302e62c850774db1fb36ff4cc7198","tags":[["key","value1","value2"]]}}]"#,
            secret_data.nonce(),
        );

        assert_eq!(serde_json::to_string(&secret).unwrap(), secret_str);
    }

    #[allow(clippy::use_debug)]
    #[test]
    fn secret_debug_redacts_canonical_secret_data() {
        let secret = Secret::new(
            Kind::P2PK,
            SecretData {
                nonce: "known-secret-nonce".to_string(),
                data: "known-secret-data".to_string(),
                tags: Some(vec![vec!["known-secret-tag".to_string()]]),
            },
        );

        let debug = format!("{secret:?}");
        let secret_data_debug = format!("{:?}", secret.secret_data());

        for secret_value in [
            "known-secret-nonce",
            "known-secret-data",
            "known-secret-tag",
        ] {
            assert!(!debug.contains(secret_value));
            assert!(!secret_data_debug.contains(secret_value));
        }
        assert!(debug.contains("kind: P2PK"));
        assert!(debug.contains("secret_data: SecretData"));
        assert!(secret_data_debug.contains("nonce: \"[REDACTED]\""));
        assert!(secret_data_debug.contains("data: \"[REDACTED]\""));
        assert!(secret_data_debug.contains("tags: Some(\"[REDACTED]\")"));
    }

    #[test]
    fn test_secret_round_trip_serialization() {
        // Create a Secret instance
        let original_secret = Secret::new(
            Kind::P2PK,
            SecretData::new(
                "026562efcfadc8e86d44da6a8adf80633d974302e62c850774db1fb36ff4cc7198".to_string(),
                None::<Vec<Vec<String>>>,
            ),
        );

        // Serialize the Secret to JSON string
        let serialized = serde_json::to_string(&original_secret).unwrap();

        // Deserialize directly back to Secret using serde
        let deserialized_secret: Secret = serde_json::from_str(&serialized).unwrap();

        // Verify the direct serde serialization/deserialization round trip works
        assert_eq!(original_secret, deserialized_secret);

        // Also verify that the conversion to crate::secret::Secret works
        let cashu_secret = crate::secret::Secret::from_str(&serialized).unwrap();
        let deserialized_from_cashu: Secret = TryFrom::try_from(&cashu_secret).unwrap();
        assert_eq!(original_secret, deserialized_from_cashu);
    }

    #[test]
    fn test_htlc_secret_round_trip() {
        // The reference BOLT11 invoice is:
        // lnbc100n1p5z3a63pp56854ytysg7e5z9fl3w5mgvrlqjfcytnjv8ff5hm5qt6gl6alxesqdqqcqzzsxqyz5vqsp5p0x0dlhn27s63j4emxnk26p7f94u0lyarnfp5yqmac9gzy4ngdss9qxpqysgqne3v0hnzt2lp0hc69xpzckk0cdcar7glvjhq60lsrfe8gejdm8c564prrnsft6ctxxyrewp4jtezrq3gxxqnfjj0f9tw2qs9y0lslmqpfu7et9

        // Payment hash (typical 32 byte hash in hex format)
        let payment_hash = "5c23fc3aec9d985bd5fc88ca8bceaccc52cf892715dd94b42b84f1b43350751e";

        // Create a Secret instance with HTLC kind
        let secret_data = SecretData::new(payment_hash.to_string(), None::<Vec<Vec<String>>>);

        let original_secret = Secret::new(Kind::HTLC, secret_data.clone());

        // Serialize the Secret to JSON string
        let serialized = serde_json::to_string(&original_secret).unwrap();

        // Validate serialized format
        let expected_json = format!(
            r#"["HTLC",{{"nonce":"{}","data":"{}"}}]"#,
            secret_data.nonce(),
            payment_hash
        );
        assert_eq!(serialized, expected_json);

        // Deserialize directly back to Secret using serde
        let deserialized_secret: Secret = serde_json::from_str(&serialized).unwrap();

        // Verify the direct serde serialization/deserialization round trip works
        assert_eq!(original_secret, deserialized_secret);
        assert_eq!(deserialized_secret.kind(), Kind::HTLC);
        assert_eq!(deserialized_secret.secret_data().data, payment_hash);
    }

    #[test]
    fn test_has_at_least_one_sig_all_is_false_for_sig_inputs_only() {
        let request = TestSpendRequest {
            inputs: vec![p2pk_proof_with_sig_flag(SigFlag::SigInputs)]
                .into_iter()
                .collect(),
        };

        assert!(!request.has_at_least_one_sig_all().unwrap());
    }
}
