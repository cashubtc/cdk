//! NUT-11: P2PK spending conditions and pathway requirements

use std::collections::HashSet;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::tag::Tag;
use super::{Error, SigFlag};
use crate::nut01::PublicKey;
use crate::util::unix_time;
use crate::{ensure_cdk, Kind, Nut10Secret};

/// NUT-28 locking slots available across `data`, `pubkeys` and refund keys.
///
/// Slot indices are carried in a single `i_byte` (0x00..=0x0A), so eleven is a
/// hard ceiling rather than a policy choice.
pub const MAX_LOCKING_SLOTS: usize = 11;

/// Refund path requirements (available after locktime for P2PK and HTLC)
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RefundPath {
    /// Public keys that can provide valid signatures for refund
    pub pubkeys: Vec<PublicKey>,
    /// Minimum number of signatures required from the refund pubkeys
    pub required_sigs: u64,
}

/// Spending requirements for P2PK verification
///
/// Returned by [`get_p2pk_requirements`] to indicate what conditions must be
/// met to spend a P2PK-locked proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct P2PKRequirements {
    /// Public keys that can provide valid signatures (primary path)
    pub pubkeys: Vec<PublicKey>,
    /// Minimum number of signatures required from the primary pubkeys
    pub required_sigs: u64,
    /// Refund path (available after locktime)
    pub refund_path: Option<RefundPath>,
}

/// P2PK and HTLC spending conditions
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Conditions {
    /// Unix locktime after which refund keys can be used
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locktime: Option<u64>,
    /// Additional Public keys
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pubkeys: Option<Vec<PublicKey>>,
    /// Refund keys
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refund_keys: Option<Vec<PublicKey>>,
    /// Number of signatures required
    ///
    /// Default is 1
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_sigs: Option<u64>,
    /// Signature flag
    ///
    /// Default [`SigFlag::SigInputs`]
    pub sig_flag: SigFlag,
    /// Number of refund signatures required
    ///
    /// Default is 1
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_sigs_refund: Option<u64>,
}

impl Conditions {
    /// Validate signature threshold bounds for the given primary key count
    pub(crate) fn validate(&self, primary_key_count: u64) -> Result<(), Error> {
        if let Some(n) = self.num_sigs {
            if n == 0 {
                return Err(Error::ZeroSignaturesRequired);
            }

            let available_keys =
                primary_key_count + self.pubkeys.as_ref().map(Vec::len).unwrap_or(0) as u64;
            if n > available_keys {
                return Err(Error::ImpossibleMultisigConfiguration {
                    required: n,
                    available: available_keys,
                });
            }
        }

        match (&self.refund_keys, self.num_sigs_refund) {
            (Some(_), Some(0)) => {
                return Err(Error::ZeroSignaturesRequired);
            }
            (Some(refund_keys), Some(required)) if required > refund_keys.len() as u64 => {
                return Err(Error::ImpossibleRefundMultisigConfiguration {
                    required,
                    available: refund_keys.len() as u64,
                });
            }
            (None, Some(0)) => {
                return Err(Error::ZeroSignaturesRequired);
            }
            (None, Some(required)) => {
                return Err(Error::ImpossibleRefundMultisigConfiguration {
                    required,
                    available: 0,
                });
            }
            (Some(refund_keys), None) if refund_keys.is_empty() => {
                return Err(Error::ImpossibleRefundMultisigConfiguration {
                    required: 1,
                    available: 0,
                });
            }
            _ => {}
        }

        Ok(())
    }

    /// Create new Spending [`Conditions`]
    ///
    /// A key repeated within either list is rejected: verification counts keys
    /// by x-coordinate, so the repetition can never add a signer. On top of the
    /// protocol rules this constructor applies authoring policy, refusing a
    /// locktime already in the past and refund keys with no locktime, since
    /// both describe a branch the author cannot have meant to leave dead.
    pub fn new(
        locktime: Option<u64>,
        pubkeys: Option<Vec<PublicKey>>,
        refund_keys: Option<Vec<PublicKey>>,
        num_sigs: Option<u64>,
        sig_flag: Option<SigFlag>,
        num_sigs_refund: Option<u64>,
    ) -> Result<Self, Error> {
        if let Some(locktime) = locktime {
            ensure_cdk!(locktime.ge(&unix_time()), Error::LocktimeInPast);
        }

        if let Some(pubkeys) = pubkeys.as_deref() {
            check_duplicate_pubkeys(pubkeys)?;
        }
        if let Some(refund_keys) = refund_keys.as_deref() {
            check_duplicate_pubkeys(refund_keys)?;
        }

        let conditions = Self {
            locktime,
            pubkeys,
            refund_keys,
            num_sigs,
            sig_flag: sig_flag.unwrap_or_default(),
            num_sigs_refund,
        };
        conditions.validate(1)?;

        if conditions
            .refund_keys
            .as_ref()
            .is_some_and(|keys| !keys.is_empty())
            && conditions.locktime.is_none()
        {
            return Err(Error::RefundKeysRequireLocktime);
        }

        Ok(conditions)
    }
}

/// Reject a key repeated within one signing pathway, comparing x-coordinates.
///
/// NUT-11 counts two keys sharing an x-coordinate as one, so a repetition can
/// never add a signer. Construction and verification both run this, so a lock
/// that is built is a lock that can be spent.
pub(crate) fn check_duplicate_pubkeys(pubkeys: &[PublicKey]) -> Result<(), Error> {
    let mut x_coords = HashSet::with_capacity(pubkeys.len());
    for pk in pubkeys {
        if !x_coords.insert(pk.x_only_public_key().serialize()) {
            return Err(Error::DuplicatePubkey);
        }
    }
    Ok(())
}

/// Reject a key set that P2BK cannot blind.
///
/// Only NUT-28 assigns slot indices, and it carries them in a single byte, so
/// the blinded `data` key plus the `pubkeys` and refund tags cannot occupy more
/// than [`MAX_LOCKING_SLOTS`] entries. Plain NUT-11 and NUT-14 locks have no
/// such limit, and verification never counts slots.
#[cfg(feature = "wallet")]
pub(crate) fn check_locking_slots(
    pubkeys: usize,
    refund_keys: Option<&[PublicKey]>,
) -> Result<(), Error> {
    let slots = 1 + pubkeys + refund_keys.map(<[PublicKey]>::len).unwrap_or(0);
    if slots > MAX_LOCKING_SLOTS {
        return Err(Error::TooManyPubkeys { slots });
    }
    Ok(())
}

/// Enforce the P2PK construction rules over a key set.
///
/// `data` and the `pubkeys` tag are one signing pathway, so a key repeated
/// across the two is a duplicate; the refund tag is checked as its own set.
/// Shared with the P2BK path, which has to reject before blinding: each key is
/// blinded under its own slot index, so a repeated key would blind into two
/// different keys and hide the duplicate.
pub(crate) fn validate_p2pk(data: PublicKey, conditions: Option<&Conditions>) -> Result<(), Error> {
    let Some(conditions) = conditions else {
        return Ok(());
    };

    let mut primary = vec![data];
    primary.extend(conditions.pubkeys.clone().unwrap_or_default());
    check_duplicate_pubkeys(&primary)?;

    if let Some(refund_keys) = conditions.refund_keys.as_deref() {
        check_duplicate_pubkeys(refund_keys)?;
    }

    conditions.validate(1)
}

/// Compute the NUT-11 refund path for expired locks.
///
/// Reused by NUT-14 (HTLC) so both P2PK and HTLC apply identical locktime and
/// refund multisig rules.
pub(crate) fn refund_path_from_conditions(
    conditions: &Conditions,
    current_time: u64,
) -> Result<Option<RefundPath>, Error> {
    let locktime_passed = conditions
        .locktime
        .map(|locktime| locktime < current_time)
        .unwrap_or(false);

    if !locktime_passed {
        return Ok(None);
    }

    if let Some(refund_keys) = &conditions.refund_keys {
        check_duplicate_pubkeys(refund_keys)?;
        Ok(Some(RefundPath {
            pubkeys: refund_keys.clone(),
            required_sigs: conditions.num_sigs_refund.unwrap_or(1),
        }))
    } else {
        // Locktime passed, no refund keys: anyone can spend via refund path
        Ok(Some(RefundPath {
            pubkeys: vec![],
            required_sigs: 0,
        }))
    }
}

/// Get the relevant public keys and required signature count for P2PK verification.
///
/// Per NUT-11:
/// - Primary path (`data` + `pubkeys`): ALWAYS available
/// - After locktime with refund keys: refund path available
/// - After locktime without refund keys: anyone can spend
pub(crate) fn get_p2pk_requirements(
    secret: &Nut10Secret,
    current_time: u64,
) -> Result<P2PKRequirements, Error> {
    debug_assert!(
        secret.kind() == Kind::P2PK,
        "get_p2pk_requirements called with invalid kind - this is a bug"
    );

    let conditions: Conditions = secret
        .secret_data()
        .tags()
        .cloned()
        .unwrap_or_default()
        .try_into()?;

    // Build primary pubkeys (data + pubkeys tag)
    let mut primary_keys = vec![];

    // Add the pubkey from secret.data
    let data_pubkey = PublicKey::from_str(secret.secret_data().data())?;
    primary_keys.push(data_pubkey);

    // Add any additional pubkeys from conditions
    if let Some(additional_keys) = &conditions.pubkeys {
        primary_keys.extend(additional_keys.clone());
    }

    check_duplicate_pubkeys(&primary_keys)?;

    let required_sigs = conditions.num_sigs.unwrap_or(1);
    let refund_path = refund_path_from_conditions(&conditions, current_time)?;

    Ok(P2PKRequirements {
        pubkeys: primary_keys,
        required_sigs,
        refund_path,
    })
}

impl From<Conditions> for Vec<Vec<String>> {
    fn from(conditions: Conditions) -> Vec<Vec<String>> {
        let Conditions {
            locktime,
            pubkeys,
            refund_keys,
            num_sigs,
            sig_flag,
            num_sigs_refund,
        } = conditions;

        let mut tags = Vec::new();

        if let Some(pubkeys) = pubkeys.filter(|keys| !keys.is_empty()) {
            tags.push(Tag::PubKeys(pubkeys).as_vec());
        }

        if let Some(locktime) = locktime {
            tags.push(Tag::LockTime(locktime).as_vec());
        }

        if let Some(num_sigs) = num_sigs {
            tags.push(Tag::NSigs(num_sigs).as_vec());
        }

        if let Some(refund_keys) = refund_keys.filter(|keys| !keys.is_empty()) {
            tags.push(Tag::Refund(refund_keys).as_vec())
        }

        if let Some(num_sigs_refund) = num_sigs_refund {
            tags.push(Tag::NSigsRefund(num_sigs_refund).as_vec())
        }

        tags.push(Tag::SigFlag(sig_flag).as_vec());
        tags
    }
}

impl TryFrom<Vec<Vec<String>>> for Conditions {
    type Error = Error;
    fn try_from(tags: Vec<Vec<String>>) -> Result<Self, Self::Error> {
        let mut locktime = None;
        let mut pubkeys = None;
        let mut refund_keys = None;
        let mut sig_flag = None;
        let mut num_sigs = None;
        let mut num_sigs_refund = None;

        // NUT-11: a spending condition tag that repeats makes the secret malformed.
        for tag_vec in tags {
            let tag = Tag::try_from(tag_vec)?;
            match tag {
                Tag::LockTime(lt) => {
                    if locktime.replace(lt).is_some() {
                        return Err(Error::DuplicateTag);
                    }
                }
                Tag::PubKeys(pks) => {
                    if pubkeys.replace(pks).is_some() {
                        return Err(Error::DuplicateTag);
                    }
                }
                Tag::Refund(keys) => {
                    if refund_keys.replace(keys).is_some() {
                        return Err(Error::DuplicateTag);
                    }
                }
                Tag::SigFlag(sf) => {
                    if sig_flag.replace(sf).is_some() {
                        return Err(Error::DuplicateTag);
                    }
                }
                Tag::NSigs(sigs) => {
                    if num_sigs.replace(sigs).is_some() {
                        return Err(Error::DuplicateTag);
                    }
                }
                Tag::NSigsRefund(sigs) => {
                    if num_sigs_refund.replace(sigs).is_some() {
                        return Err(Error::DuplicateTag);
                    }
                }
                Tag::Custom(_, _) => {}
            }
        }

        if let Some(0) = num_sigs {
            return Err(Error::ZeroSignaturesRequired);
        }
        if let Some(0) = num_sigs_refund {
            return Err(Error::ZeroSignaturesRequired);
        }

        if let Some(refund_keys) = &refund_keys {
            let required = num_sigs_refund.unwrap_or(1);
            if required > refund_keys.len() as u64 {
                return Err(Error::ImpossibleRefundMultisigConfiguration {
                    required,
                    available: refund_keys.len() as u64,
                });
            }
        } else if let Some(required) = num_sigs_refund {
            return Err(Error::ImpossibleRefundMultisigConfiguration {
                required,
                available: 0,
            });
        }

        Ok(Self {
            locktime,
            pubkeys,
            refund_keys,
            num_sigs,
            sig_flag: sig_flag.unwrap_or_default(),
            num_sigs_refund,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;
    use crate::nut01::{PublicKey, SecretKey};
    use crate::SpendingConditions;

    #[test]
    fn test_duplicate_tags_are_rejected() {
        let pk1 = "026562efcfadc8e86d44da6a8adf80633d974302e62c850774db1fb36ff4cc7198";
        let pk2 = "02a4ed09e9b22c0563f2043593902973d040054ff03be93c990264177d65123982";

        for (key, first, second) in [
            ("locktime", "100", "1"),
            ("n_sigs", "2", "1"),
            ("sigflag", "SIG_ALL", "SIG_INPUTS"),
            ("pubkeys", pk1, pk2),
            ("refund", pk1, pk2),
            ("n_sigs_refund", "1", "1"),
        ] {
            let tags = vec![
                vec![key.to_string(), first.to_string()],
                vec![key.to_string(), second.to_string()],
            ];

            assert!(matches!(
                Conditions::try_from(tags),
                Err(Error::DuplicateTag)
            ));
        }

        // Only spending condition tags are covered.
        let other = vec![
            vec!["memo".to_string(), "a".to_string()],
            vec!["memo".to_string(), "b".to_string()],
        ];
        assert!(Conditions::try_from(other).is_ok());
    }

    #[test]
    fn test_empty_refund_tag_is_rejected() {
        let tags = vec![
            vec!["refund".to_string()],
            vec!["sigflag".to_string(), "SIG_INPUTS".to_string()],
        ];

        let result = Conditions::try_from(tags);

        assert!(matches!(result, Err(Error::TagValueNotFound)));
    }

    #[test]
    fn test_empty_refund_keys_are_not_serialized() {
        let conditions = Conditions {
            locktime: Some(1),
            pubkeys: None,
            refund_keys: Some(vec![]),
            num_sigs: None,
            sig_flag: SigFlag::default(),
            num_sigs_refund: None,
        };

        let tags = Vec::<Vec<String>>::from(conditions);

        assert!(!tags
            .iter()
            .any(|tag| tag.first() == Some(&"refund".to_string())));
    }

    /// NUT-11: a key-only spending condition tag makes the secret malformed
    #[test]
    fn test_key_only_spending_condition_tags_are_rejected() {
        for key in [
            "pubkeys",
            "refund",
            "locktime",
            "n_sigs",
            "n_sigs_refund",
            "sigflag",
        ] {
            let tags = vec![vec![key.to_string()]];

            assert!(
                matches!(Conditions::try_from(tags), Err(Error::TagValueNotFound)),
                "{key}"
            );
        }

        // Other NUT-10 tags are not spending conditions and are ignored.
        let other = vec![vec!["memo".to_string()]];
        assert!(Conditions::try_from(other).is_ok());
    }

    #[test]
    fn test_empty_pubkeys_are_not_serialized() {
        let conditions = Conditions {
            locktime: None,
            pubkeys: Some(vec![]),
            refund_keys: None,
            num_sigs: None,
            sig_flag: SigFlag::default(),
            num_sigs_refund: None,
        };

        let tags = Vec::<Vec<String>>::from(conditions);

        assert!(!tags
            .iter()
            .any(|tag| tag.first() == Some(&"pubkeys".to_string())));
    }

    #[test]
    fn test_n_sigs_refund_without_refund_keys_is_rejected() {
        let tags = vec![
            vec!["n_sigs_refund".to_string(), "1".to_string()],
            vec!["sigflag".to_string(), "SIG_INPUTS".to_string()],
        ];

        let result = Conditions::try_from(tags);

        assert!(matches!(
            result,
            Err(Error::ImpossibleRefundMultisigConfiguration {
                required: 1,
                available: 0
            })
        ));
    }

    #[test]
    fn test_conditions_reject_zero_signature_thresholds() {
        let pubkey = PublicKey::from_str(
            "026562efcfadc8e86d44da6a8adf80633d974302e62c850774db1fb36ff4cc7198",
        )
        .unwrap();

        let result = Conditions {
            pubkeys: Some(vec![pubkey]),
            num_sigs: Some(0),
            ..Default::default()
        }
        .validate(1);

        assert!(matches!(result, Err(Error::ZeroSignaturesRequired)));

        let result = Conditions {
            refund_keys: Some(vec![pubkey]),
            num_sigs_refund: Some(0),
            ..Default::default()
        }
        .validate(1);

        assert!(matches!(result, Err(Error::ZeroSignaturesRequired)));

        let result = Conditions {
            num_sigs_refund: Some(0),
            ..Default::default()
        }
        .validate(1);

        assert!(matches!(result, Err(Error::ZeroSignaturesRequired)));
    }

    #[test]
    fn test_conditions_reject_empty_refund_keys_with_locktime() {
        let result = Conditions {
            locktime: Some(100),
            refund_keys: Some(vec![]),
            ..Default::default()
        }
        .validate(1);

        assert!(matches!(
            result,
            Err(Error::ImpossibleRefundMultisigConfiguration {
                required: 1,
                available: 0
            })
        ));
    }

    #[test]
    fn test_locktime_refund_path_starts_after_not_at_locktime() {
        let recipient = SecretKey::generate().public_key();
        let refund_key = SecretKey::generate().public_key();
        let secret: Nut10Secret = SpendingConditions::new_p2pk(
            recipient,
            Some(Conditions {
                locktime: Some(100),
                refund_keys: Some(vec![refund_key]),
                ..Default::default()
            }),
        )
        .try_into()
        .unwrap();

        assert_eq!(
            get_p2pk_requirements(&secret, 100).unwrap().refund_path,
            None
        );

        let requirements = get_p2pk_requirements(&secret, 101).unwrap();
        assert_eq!(
            requirements.refund_path.unwrap(),
            RefundPath {
                pubkeys: vec![refund_key],
                required_sigs: 1,
            }
        );
    }
}
