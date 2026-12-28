//! NUT-10: Spending Conditions
//!
//! <https://github.com/cashubtc/nuts/blob/main/10.md>

use std::str::FromStr;

use bitcoin::hashes::sha256::Hash as Sha256Hash;
use serde::{Deserialize, Serialize};

use crate::nut10::Error;
pub use crate::nuts::nut11::Conditions;
use crate::secret::Secret;
use crate::{nut14, Kind, Nut10Secret, PublicKey};

/// Spending Conditions
///
/// Defined in [NUT10](https://github.com/cashubtc/nuts/blob/main/10.md)
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SpendingConditions {
    /// NUT11 Spending conditions
    ///
    /// Defined in [NUT11](https://github.com/cashubtc/nuts/blob/main/11.md)
    P2PKConditions {
        /// The public key of the recipient of the locked ecash
        data: PublicKey,
        /// Additional Optional Spending [`Conditions`]
        conditions: Option<Conditions>,
    },
    /// NUT14 Spending conditions
    ///
    /// Dedined in [NUT14](https://github.com/cashubtc/nuts/blob/main/14.md)
    HTLCConditions {
        /// Hash Lock of ecash
        data: Sha256Hash,
        /// Additional Optional Spending [`Conditions`]
        conditions: Option<Conditions>,
    },
}

impl SpendingConditions {
    /// Kind of [SpendingConditions]
    pub fn kind(&self) -> Kind {
        match self {
            Self::P2PKConditions { .. } => Kind::P2PK,
            Self::HTLCConditions { .. } => Kind::HTLC,
        }
    }

    /// Number if signatures required to unlock
    pub fn num_sigs(&self) -> Option<u64> {
        match self {
            Self::P2PKConditions { conditions, .. } => conditions.as_ref().and_then(|c| c.num_sigs),
            Self::HTLCConditions { conditions, .. } => conditions.as_ref().and_then(|c| c.num_sigs),
        }
    }

    /// Public keys of locked
    pub fn pubkeys(&self) -> Option<Vec<PublicKey>> {
        match self {
            Self::P2PKConditions { data, conditions } => {
                let mut pubkeys = vec![*data];
                if let Some(conditions) = conditions {
                    pubkeys.extend(conditions.pubkeys.clone().unwrap_or_default());
                }
                Some(pubkeys)
            }
            Self::HTLCConditions { conditions, .. } => conditions.clone().and_then(|c| c.pubkeys),
        }
    }

    /// Locktime of Spending Conditions
    pub fn locktime(&self) -> Option<u64> {
        match self {
            Self::P2PKConditions { conditions, .. } => conditions.as_ref().and_then(|c| c.locktime),
            Self::HTLCConditions { conditions, .. } => conditions.as_ref().and_then(|c| c.locktime),
        }
    }

    /// Refund keys
    pub fn refund_keys(&self) -> Option<Vec<PublicKey>> {
        match self {
            Self::P2PKConditions { conditions, .. } => {
                conditions.clone().and_then(|c| c.refund_keys)
            }
            Self::HTLCConditions { conditions, .. } => {
                conditions.clone().and_then(|c| c.refund_keys)
            }
        }
    }
}

impl TryFrom<&Secret> for SpendingConditions {
    type Error = Error;
    fn try_from(secret: &Secret) -> Result<SpendingConditions, Error> {
        let nut10_secret: Nut10Secret = secret.try_into()?;

        nut10_secret.try_into()
    }
}

impl TryFrom<Nut10Secret> for SpendingConditions {
    type Error = Error;
    fn try_from(secret: Nut10Secret) -> Result<SpendingConditions, Error> {
        match secret.kind() {
            Kind::P2PK => Ok(SpendingConditions::P2PKConditions {
                data: PublicKey::from_str(secret.secret_data().data())?,
                conditions: secret
                    .secret_data()
                    .tags()
                    .cloned()
                    .map(Conditions::try_from)
                    .transpose()?,
            }),
            Kind::HTLC => Ok(Self::HTLCConditions {
                data: Sha256Hash::from_str(secret.secret_data().data())
                    .map_err(|_| Error::NUT14(nut14::Error::InvalidHash))?,
                conditions: secret
                    .secret_data()
                    .tags()
                    .cloned()
                    .map(Conditions::try_from)
                    .transpose()?,
            }),
        }
    }
}

/// The only door from an author-supplied lock to wire bytes, so the
/// construction rules are enforced here instead of at each caller.
impl TryFrom<SpendingConditions> for super::Secret {
    type Error = Error;
    fn try_from(conditions: SpendingConditions) -> Result<super::Secret, Self::Error> {
        conditions.validate()?;

        Ok(match conditions {
            SpendingConditions::P2PKConditions { data, conditions } => super::Secret::new(
                Kind::P2PK,
                super::SecretData::new(data.to_hex(), conditions),
            ),
            SpendingConditions::HTLCConditions { data, conditions } => super::Secret::new(
                Kind::HTLC,
                super::SecretData::new(data.to_string(), conditions),
            ),
        })
    }
}

impl TryFrom<SpendingConditions> for Secret {
    type Error = Error;
    fn try_from(conditions: SpendingConditions) -> Result<Secret, Self::Error> {
        Secret::try_from(Nut10Secret::try_from(conditions)?)
    }
}

impl SpendingConditions {
    /// Enforce the NUT-10/11/14 construction rules, rejecting duplicate keys.
    ///
    /// Keys are compared by x-coordinate within a signing pathway, the way
    /// verification compares them, so a lock that validates here is one the
    /// mint will accept. The duplicate check runs before the signature
    /// thresholds so a repeated key always reports the repetition. Only
    /// protocol rules are enforced; the authoring policy in
    /// [`Conditions::new`] is not applied here.
    pub fn validate(&self) -> Result<(), Error> {
        match self {
            Self::P2PKConditions { data, conditions } => {
                crate::nuts::nut11::conditions::validate_p2pk(*data, conditions.as_ref())?;
                Ok(())
            }
            Self::HTLCConditions { conditions, .. } => {
                crate::nuts::nut14::validate_htlc(conditions.as_ref())?;
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;
    use crate::nut01::PublicKey;

    #[test]
    fn test_spending_conditions_try_from_propagates_invalid_tags() {
        let pubkey = PublicKey::from_str(
            "026562efcfadc8e86d44da6a8adf80633d974302e62c850774db1fb36ff4cc7198",
        )
        .unwrap();
        let nut10_secret = Nut10Secret::new(
            Kind::P2PK,
            crate::nuts::nut10::SecretData::new(
                pubkey.to_string(),
                Some(vec![vec!["n_sigs".to_string(), "0".to_string()]]),
            ),
        );

        let result = SpendingConditions::try_from(nut10_secret);

        assert!(matches!(
            result,
            Err(Error::NUT11(crate::nut11::Error::ZeroSignaturesRequired))
        ));
    }

    #[test]
    fn test_num_sigs_accessor_preserves_configured_value() {
        let conditions = SpendingConditions::P2PKConditions {
            data: PublicKey::from_str(
                "026562efcfadc8e86d44da6a8adf80633d974302e62c850774db1fb36ff4cc7198",
            )
            .unwrap(),
            conditions: Some(Conditions {
                num_sigs: Some(3),
                ..Default::default()
            }),
        };

        assert_eq!(conditions.num_sigs(), Some(3));
    }

    /// Without a locktime the refund branch never opens, but the primary
    /// pathway stays spendable, so NUT-11 still accepts the lock. Only
    /// `Conditions::new` refuses it.
    #[test]
    fn test_refund_keys_without_locktime_build_a_secret() {
        let key = PublicKey::from_str(
            "033281c37677ea273eb7183b783067f5244933ef78d8c3f15b1a77cb246099c26e",
        )
        .unwrap();
        let data = PublicKey::from_str(
            "026562efcfadc8e86d44da6a8adf80633d974302e62c850774db1fb36ff4cc7198",
        )
        .unwrap();

        let conditions = SpendingConditions::P2PKConditions {
            data,
            conditions: Some(Conditions {
                refund_keys: Some(vec![key]),
                locktime: None,
                ..Default::default()
            }),
        };

        let result: Result<Secret, _> = conditions.try_into();

        assert!(
            result.is_ok(),
            "refund keys without a locktime should build: {:?}",
            result.err()
        );
    }

    /// Wire bytes are only reachable through this conversion, so a lock
    /// verification would refuse can never be serialized.
    #[test]
    fn test_nut10_secret_rejects_duplicate_p2pk_key() {
        let key = PublicKey::from_str(
            "026562efcfadc8e86d44da6a8adf80633d974302e62c850774db1fb36ff4cc7198",
        )
        .unwrap();

        let result = Nut10Secret::try_from(SpendingConditions::P2PKConditions {
            data: key,
            conditions: Some(Conditions {
                pubkeys: Some(vec![key]),
                ..Default::default()
            }),
        });

        assert!(matches!(
            result,
            Err(Error::NUT11(crate::nut11::Error::DuplicatePubkey))
        ));
    }
}
