//! The `nutroot` payment request option (NUT-18, v3 keysets)
//!
//! ```json
//! { "k": "<receiver key>", "l": ["<leaf>", ...], "b": ["<blind-me key>", ...] }
//! ```
//!
//! Every output's secret derives from `k` per NUT-28: the payer blinds `k`
//! at slot 0 into the internal key (or offsets the NUMS point by a fresh
//! `u`), reproduces the requested leaves byte for byte with the `b` keys
//! slot-blinded, and tweaks the internal key by the tree root.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::Error;
use crate::nuts::nut00::spend_info::{KeySource, Reconstruction, SpendInfo};
use crate::nuts::nut01::{PublicKey, SecretKey};
use crate::nuts::nut10::nutroot::internal_key::nums_h;
use crate::nuts::nut10::nutroot::{
    merkle_root, nums_internal_key, tweak, tweaked_key, Leaf, LeafBytes, MAX_LEAVES,
};
use crate::nuts::nut28::slot_map::{blind_slot, slot_index, slot_scalar, MAX_SLOTS};

/// The `nutroot` option of a payment request
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NutrootOption {
    /// The payee's static receiver key, or the NUMS point for script-only
    /// payments
    pub k: PublicKey,
    /// The requested condition tree, in slot order
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub l: Option<Vec<LeafBytes>>,
    /// Keys of `l` their owners tag blind-me
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub b: Option<Vec<PublicKey>>,
}

/// One output's lock, built by the payer
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NutrootPayment {
    /// The output's secret point
    pub secret: PublicKey,
    /// The spend info to send with the proof
    pub spend_info: SpendInfo,
}

impl NutrootOption {
    /// Whether `k` is the NUMS point: payments are script-only
    pub fn is_nums(&self) -> bool {
        self.k == nums_h()
    }

    fn blind_me(&self) -> &[PublicKey] {
        self.b.as_deref().unwrap_or_default()
    }

    fn requested_leaves(&self) -> Result<Vec<Leaf>, Error> {
        let requested = self.l.as_deref().unwrap_or_default();
        // No tree holds more than `MAX_LEAVES` leaves (NUT-10): a longer `l`
        // is refused before any of it is parsed.
        if requested.len() > MAX_LEAVES {
            return Err(Error::NutrootTooManyLeaves {
                actual: requested.len(),
                max: MAX_LEAVES,
            });
        }
        requested
            .iter()
            .map(|bytes| {
                let leaf = bytes.parse_known().map_err(|_| Error::NutrootLeaf)?;
                // A leaf the payer cannot reproduce byte for byte is refused.
                if leaf.to_leaf_bytes().ok().as_ref() != Some(bytes) {
                    return Err(Error::NutrootLeaf);
                }
                Ok(leaf)
            })
            .collect()
    }

    /// Refuse a request whose outputs nobody could spend
    ///
    /// A NUMS `k` has no key path, so `l` must hold at least one spendable
    /// leaf (NUT-18). Every spendable leaf names a key; a `commit` leaf
    /// names none and adds no spend path (NUT-10).
    pub fn check_spend_path(&self) -> Result<(), Error> {
        self.ensure_spend_path(&self.requested_leaves()?)
    }

    /// Validate the request before paying it or checking a payment for it
    ///
    /// `l` must hold no more leaves than a tree can, every leaf of `l` must
    /// be reproducible byte for byte, every key in `b` must occur in `l`
    /// (NUT-18), and a NUMS request must list a spendable leaf.
    pub fn validate(&self) -> Result<(), Error> {
        let requested = self.requested_leaves()?;
        self.ensure_blind_me_in_tree(&requested)?;
        self.ensure_spend_path(&requested)
    }

    /// `b` is a subset of the keys of `l`
    fn ensure_blind_me_in_tree(&self, requested: &[Leaf]) -> Result<(), Error> {
        let listed = self
            .blind_me()
            .iter()
            .all(|key| requested.iter().any(|leaf| leaf.keys().contains(key)));
        match listed {
            true => Ok(()),
            false => Err(Error::NutrootBlindKeyNotInTree),
        }
    }

    fn ensure_spend_path(&self, requested: &[Leaf]) -> Result<(), Error> {
        match self.is_nums() && requested.iter().all(|leaf| leaf.key_count() == 0) {
            true => Err(Error::NutrootNoSpendableLeaf),
            false => Ok(()),
        }
    }

    /// Build one output's lock
    ///
    /// `ephemeral` is a fresh keypair for this output and `u` a fresh NUMS
    /// offset, used only for a NUMS `k`. The ephemeral travels only if it
    /// blinded something.
    pub fn pay(&self, ephemeral: &SecretKey, u: &SecretKey) -> Result<NutrootPayment, Error> {
        let nums = self.is_nums();
        let requested = self.requested_leaves()?;
        self.ensure_blind_me_in_tree(&requested)?;
        self.ensure_spend_path(&requested)?;

        let internal_key = match nums {
            true => nums_internal_key(u).map_err(|_| Error::NutrootLeaf)?,
            false => blind_slot(ephemeral, &self.k, 0)?,
        };

        let mut slot = 0usize;
        let mut blinded_any = !nums;
        let mut tree = Vec::with_capacity(requested.len());
        for leaf in requested {
            let keys = leaf
                .keys()
                .iter()
                .map(|key| {
                    slot += 1;
                    if slot >= MAX_SLOTS {
                        return Err(Error::Nut28(crate::nuts::nut28::Error::TooManySlots(
                            slot + 1,
                        )));
                    }
                    match self.blind_me().contains(key) {
                        true => {
                            blinded_any = true;
                            Ok(blind_slot(ephemeral, key, slot_index(slot)?)?)
                        }
                        false => Ok(*key),
                    }
                })
                .collect::<Result<Vec<_>, Error>>()?;
            tree.push(
                with_keys(&leaf, keys)
                    .to_leaf_bytes()
                    .map_err(|_| Error::NutrootLeaf)?,
            );
        }

        let secret = match tree.is_empty() {
            true => internal_key,
            false => {
                let root = merkle_root(&tree).map_err(|_| Error::NutrootLeaf)?;
                tweaked_key(&internal_key, &tweak(&internal_key, Some(&root)))
                    .map_err(|_| Error::NutrootLeaf)?
            }
        };

        let mut spend_info = SpendInfo::default();
        spend_info.e = blinded_any.then(|| ephemeral.public_key());
        spend_info.internal_key = (!tree.is_empty()).then_some(internal_key);
        spend_info.u = nums.then(|| u.clone());
        spend_info.tree = (!tree.is_empty()).then_some(tree);
        Ok(NutrootPayment { secret, spend_info })
    }

    /// The payee's check of a received proof against this request
    ///
    /// Runs receive check 1, then requires `E` exactly when the request
    /// blinds something, `u` exactly for a NUMS `k`, and the disclosed tree
    /// to match `l` one-to-one in any order, each `b` key replaced in place
    /// by a point.
    ///
    /// For a receiver-keyed request, `receiver_key` must be the secret key of
    /// the request's `k`; any other key is refused.
    ///
    /// `owned_keys` are the payee's own keys. The point replacing a `b` key
    /// one of them owns must be that key's NUT-28 blinding at a leaf slot,
    /// matched by value as a permuted tree is the same tree; a `b` key owned
    /// by another party is for that party to check.
    pub fn verify_payment(
        &self,
        secret: &PublicKey,
        spend_info: &SpendInfo,
        receiver_key: Option<&SecretKey>,
        owned_keys: &[SecretKey],
    ) -> Result<Reconstruction, Error> {
        let requested = self.requested_leaves()?;
        self.ensure_blind_me_in_tree(&requested)?;
        let nums = self.is_nums();
        if !nums && receiver_key.is_some_and(|key| key.public_key() != self.k) {
            return Err(Error::NutrootMismatch("receiver key"));
        }
        let expects_e = !nums || !self.blind_me().is_empty();
        if spend_info.e.is_some() != expects_e {
            return Err(Error::NutrootMismatch("E presence"));
        }
        if spend_info.u.is_some() != nums {
            return Err(Error::NutrootMismatch("u presence"));
        }
        if spend_info.k.is_some() {
            return Err(Error::NutrootMismatch("bearer key"));
        }

        let reconstruction = spend_info.reconstruct(secret, receiver_key)?;
        if !nums && reconstruction.source != KeySource::ReceiverKeyed {
            return Err(Error::NutrootMismatch("receiver key"));
        }

        let slots: usize = reconstruction
            .leaves
            .iter()
            .map(|leaf| leaf.keys().len())
            .sum();
        let blinding = Blinding {
            blind_me: self.blind_me(),
            owned: owned_blindings(
                self.blind_me(),
                owned_keys.iter().chain(receiver_key),
                spend_info.e.as_ref(),
                slots,
            )?,
        };
        if !exact_tree(&requested, &reconstruction.leaves, &blinding) {
            return Err(Error::NutrootMismatch("tree"));
        }
        Ok(reconstruction)
    }
}

fn with_keys(leaf: &Leaf, keys: Vec<PublicKey>) -> Leaf {
    match leaf.clone() {
        Leaf::Threshold { n, .. } => Leaf::Threshold { n, keys },
        Leaf::After { n, time, .. } => Leaf::After { n, keys, time },
        Leaf::Hashlock { n, hash, .. } => Leaf::Hashlock { n, keys, hash },
        unchanged @ (Leaf::Commit { .. }
        | Leaf::ShrincsThreshold { .. }
        | Leaf::ShrincsAfter { .. }
        | Leaf::ShrincsHashlock { .. }) => unchanged,
    }
}

/// The blindings of each `b` key the payee owns, over leaf slots `1..=slots`
///
/// A key maps to no blinding when the payment carries no `E`.
fn owned_blindings<'a, I>(
    blind_me: &[PublicKey],
    owned: I,
    ephemeral: Option<&PublicKey>,
    slots: usize,
) -> Result<HashMap<PublicKey, HashSet<PublicKey>>, Error>
where
    I: Iterator<Item = &'a SecretKey>,
{
    let mut blindings: HashMap<PublicKey, HashSet<PublicKey>> = HashMap::new();
    for owner in owned {
        let owner_x = owner.public_key().x_only_public_key();
        for key in blind_me
            .iter()
            .filter(|key| key.x_only_public_key() == owner_x)
        {
            let blinded = blindings.entry(*key).or_default();
            let Some(ephemeral) = ephemeral else {
                continue;
            };
            for slot in 1..=slots.min(MAX_SLOTS - 1) {
                let r = slot_scalar(owner, ephemeral, slot_index(slot)?)?;
                // `P + rG` at infinity is no blinding.
                if let Ok(point) = key.combine(&r.public_key()) {
                    blinded.insert(point);
                }
            }
        }
    }
    Ok(blindings)
}

/// What the payee checks a substituted blind-me key against
struct Blinding<'a> {
    /// The request's `b`
    blind_me: &'a [PublicKey],
    /// The blindings of each `b` key the payee owns
    owned: HashMap<PublicKey, HashSet<PublicKey>>,
}

impl Blinding<'_> {
    /// Whether `disclosed` stands for `requested`
    ///
    /// A key outside `b` comes back verbatim. A `b` key the payee owns comes
    /// back as one of its blindings; any other `b` key as any point.
    fn key_matches(&self, requested: &PublicKey, disclosed: &PublicKey) -> bool {
        match (self.blind_me.contains(requested), self.owned.get(requested)) {
            (false, _) => requested == disclosed,
            (true, Some(blinded)) => blinded.contains(disclosed),
            (true, None) => true,
        }
    }

    /// Whether `disclosed` matches `requested` with each blind-me key replaced
    fn leaf_matches(&self, requested: &Leaf, disclosed: &Leaf) -> bool {
        requested.keys().len() == disclosed.keys().len()
            && with_keys(requested, disclosed.keys().to_vec()) == *disclosed
            && requested
                .keys()
                .iter()
                .zip(disclosed.keys())
                .all(|(requested, disclosed)| self.key_matches(requested, disclosed))
    }
}

/// One-to-one, order-insensitive match of the disclosed tree to the request
///
/// A perfect matching of requested to disclosed leaves, grown one requested
/// leaf at a time along augmenting paths: the work is polynomial in the leaf
/// count however many leaves stand for one another.
fn exact_tree(requested: &[Leaf], disclosed: &[Leaf], blinding: &Blinding<'_>) -> bool {
    /// Give `leaf` a disclosed leaf, moving earlier holders to another of
    /// theirs where that frees one
    fn augment(
        leaf: usize,
        candidates: &[Vec<usize>],
        visited: &mut [bool],
        holders: &mut [Option<usize>],
    ) -> bool {
        for &candidate in &candidates[leaf] {
            if visited[candidate] {
                continue;
            }
            visited[candidate] = true;
            let free = match holders[candidate] {
                Some(holder) => augment(holder, candidates, visited, holders),
                None => true,
            };
            if free {
                holders[candidate] = Some(leaf);
                return true;
            }
        }
        false
    }

    if requested.len() != disclosed.len() {
        return false;
    }
    // The disclosed leaves each requested leaf may stand for.
    let candidates: Vec<Vec<usize>> = requested
        .iter()
        .map(|requested| {
            disclosed
                .iter()
                .enumerate()
                .filter(|(_, disclosed)| blinding.leaf_matches(requested, disclosed))
                .map(|(index, _)| index)
                .collect()
        })
        .collect();
    // The requested leaf holding each disclosed leaf.
    let mut holders = vec![None; disclosed.len()];
    (0..requested.len()).all(|leaf| {
        augment(
            leaf,
            &candidates,
            &mut vec![false; disclosed.len()],
            &mut holders,
        )
    })
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    const AFTER_LEAF: &str = "00020200010104002102e493dbf1c10d80f3581e4904930b1404cc6c13900ee0758474fa94abe8c4cd1306000468a3be80";
    const BLINDED_LEAF: &str = "000202000101040021039ca57991c48db95252bff61e02c31cf9b1e9ec2ef27d9dee33db6f0324e6ca8106000468a3be80";
    const KEY4: &str = "02e493dbf1c10d80f3581e4904930b1404cc6c13900ee0758474fa94abe8c4cd13";

    fn key(n: u8) -> SecretKey {
        SecretKey::from_slice(&[[0u8; 31].as_slice(), &[n]].concat()).unwrap()
    }

    fn request(k: PublicKey, blind: bool) -> NutrootOption {
        NutrootOption {
            k,
            l: Some(vec![LeafBytes::from_str(AFTER_LEAF).unwrap()]),
            b: blind.then(|| vec![PublicKey::from_hex(KEY4).unwrap()]),
        }
    }

    /// tests/18-tests.md "Nutroot Locking"
    #[test]
    fn receiver_keyed_request() {
        let option = request(key(3).public_key(), true);
        let payment = option.pay(&key(5), &key(1)).unwrap();
        // The vector pins K and the blinded leaf (the NUT-28 slot-map vectors).
        assert_eq!(
            payment.spend_info.internal_key.unwrap().to_hex(),
            "03a3e12cc077e5605f36441046f50c114fcc883b079a34028bed66732e3a419e51"
        );
        assert_eq!(
            payment.spend_info.tree.as_ref().unwrap()[0].to_string(),
            BLINDED_LEAF
        );
        assert_eq!(payment.spend_info.e, Some(key(5).public_key()));
        assert!(payment.spend_info.u.is_none());

        let reconstruction = option
            .verify_payment(&payment.secret, &payment.spend_info, Some(&key(3)), &[])
            .unwrap();
        assert!(reconstruction.key_path_key.is_some());
    }

    /// tests/18-tests.md NUMS request without `b`: no ephemeral travels
    #[test]
    fn nums_request_without_blinding() {
        let option = request(nums_h(), false);
        let payment = option.pay(&key(5), &key(9)).unwrap();
        assert_eq!(
            payment.secret.to_hex(),
            "030b5dc180dd2ef76be0f0319fc5c254511fede8c8563a823d3b0fcd6f9012a0b2"
        );
        assert_eq!(
            payment.spend_info.internal_key.unwrap().to_hex(),
            "03b948fab26606a34380c4515ece4c27d25fcf53eb95d1041630ab44f2be4f7331"
        );
        assert!(payment.spend_info.e.is_none());
        assert_eq!(
            payment.spend_info.tree.as_ref().unwrap()[0].to_string(),
            AFTER_LEAF
        );
        option
            .verify_payment(&payment.secret, &payment.spend_info, None, &[])
            .unwrap();

        // An ephemeral that blinded nothing is rejected.
        let mut with_e = payment.spend_info.clone();
        with_e.e = Some(key(5).public_key());
        assert!(option
            .verify_payment(&payment.secret, &with_e, None, &[])
            .is_err());
    }

    #[test]
    fn nums_without_leaves_is_refused() {
        let option = NutrootOption {
            k: nums_h(),
            l: None,
            b: None,
        };
        assert!(matches!(
            option.check_spend_path(),
            Err(Error::NutrootNoSpendableLeaf)
        ));
        assert!(matches!(
            option.pay(&key(5), &key(9)),
            Err(Error::NutrootNoSpendableLeaf)
        ));
    }

    /// tests/18-tests.md: a NUMS request whose leaves are all `commit` has
    /// no spend path, and the payer refuses it
    #[test]
    fn nums_with_only_commit_leaves_is_refused() {
        let option: NutrootOption = serde_json::from_str(
            r#"{
                "k": "0250929b74c1a04954b78b4b6035e97a5e078a5a0f28ec96d547bfee9ace803ac0",
                "l": [
                    "000408002064451ff981aa92887b070762e97302df00a0ab97a853c323394b0a9cfaf46fae"
                ]
            }"#,
        )
        .unwrap();
        assert!(option.is_nums());
        assert!(matches!(
            option.check_spend_path(),
            Err(Error::NutrootNoSpendableLeaf)
        ));
        assert!(matches!(
            option.pay(&key(5), &key(9)),
            Err(Error::NutrootNoSpendableLeaf)
        ));

        // A spendable leaf beside the commit leaf gives a spend path.
        let mut with_spend_path = option.clone();
        with_spend_path
            .l
            .get_or_insert_with(Vec::new)
            .push(LeafBytes::from_str(AFTER_LEAF).unwrap());
        with_spend_path.check_spend_path().unwrap();
        with_spend_path.pay(&key(5), &key(9)).unwrap();

        // A receiver-keyed `k` keeps its key path, so commit leaves alone are
        // fine.
        let receiver_keyed = NutrootOption {
            k: key(3).public_key(),
            ..option
        };
        receiver_keyed.check_spend_path().unwrap();
        receiver_keyed.pay(&key(5), &key(9)).unwrap();
    }

    /// NUT-18: `b` is a subset of the keys of `l`
    #[test]
    fn blind_key_outside_tree_is_refused() {
        for k in [key(3).public_key(), nums_h()] {
            let mut option = request(k, true);
            let payment = option.pay(&key(5), &key(1)).unwrap();
            option
                .b
                .get_or_insert_with(Vec::new)
                .push(key(9).public_key());
            assert!(matches!(
                option.validate(),
                Err(Error::NutrootBlindKeyNotInTree)
            ));
            assert!(matches!(
                option.pay(&key(5), &key(1)),
                Err(Error::NutrootBlindKeyNotInTree)
            ));
            assert!(matches!(
                option.verify_payment(&payment.secret, &payment.spend_info, Some(&key(3)), &[]),
                Err(Error::NutrootBlindKeyNotInTree)
            ));
        }
        request(key(3).public_key(), true).validate().unwrap();
        request(nums_h(), true).validate().unwrap();
    }

    /// A payment verifies only against the request whose `k` it was built
    /// for, even when the payee holds the receiver keys of other requests
    /// with the same tree.
    #[test]
    fn verify_payment_binds_the_request_receiver_key() {
        let first = request(key(3).public_key(), true);
        let second = request(key(4).public_key(), true);
        let payment = first.pay(&key(5), &key(1)).unwrap();

        first
            .verify_payment(&payment.secret, &payment.spend_info, Some(&key(3)), &[])
            .unwrap();
        // The key that reconstructs the payment is not the second request's.
        assert!(matches!(
            second.verify_payment(&payment.secret, &payment.spend_info, Some(&key(3)), &[]),
            Err(Error::NutrootMismatch("receiver key"))
        ));
        // The second request's own key does not derive the disclosed K at
        // slot 0, so route 3->4 fallback must not accept it.
        assert!(matches!(
            second.verify_payment(&payment.secret, &payment.spend_info, Some(&key(4)), &[]),
            Err(Error::NutrootMismatch("receiver key"))
        ));
        assert!(matches!(
            first.verify_payment(&payment.secret, &payment.spend_info, None, &[]),
            Err(Error::NutrootMismatch("receiver key"))
        ));
        // An unblinded K == request.k beside E is route 4 (disclosed), not
        // receiver-keyed slot 0, so it must also be rejected.
        let mut unblinded = payment.spend_info.clone();
        unblinded.internal_key = Some(key(3).public_key());
        let root = merkle_root(unblinded.tree.as_ref().unwrap()).unwrap();
        let unblinded_secret = tweaked_key(
            &key(3).public_key(),
            &tweak(&key(3).public_key(), Some(&root)),
        )
        .unwrap();
        assert!(matches!(
            first.verify_payment(&unblinded_secret, &unblinded, Some(&key(3)), &[]),
            Err(Error::NutrootMismatch("receiver key"))
        ));
    }

    #[test]
    fn exact_tree_rules() {
        let option = request(key(3).public_key(), true);
        let payment = option.pay(&key(5), &key(1)).unwrap();

        // A tree with an extra leaf is not the requested tree.
        let mut extra = payment.spend_info.clone();
        let threshold = Leaf::Threshold {
            n: 1,
            keys: vec![key(9).public_key()],
        }
        .to_leaf_bytes()
        .unwrap();
        extra.tree.as_mut().unwrap().push(threshold);
        let root = merkle_root(extra.tree.as_ref().unwrap()).unwrap();
        let k = extra.internal_key.unwrap();
        let secret = tweaked_key(&k, &tweak(&k, Some(&root))).unwrap();
        assert!(matches!(
            option.verify_payment(&secret, &extra, Some(&key(3)), &[]),
            Err(Error::NutrootMismatch("tree"))
        ));

        // A key not tagged blind-me must come back verbatim.
        let verbatim = request(key(3).public_key(), false);
        assert!(matches!(
            verbatim.verify_payment(&payment.secret, &payment.spend_info, Some(&key(3)), &[]),
            Err(Error::NutrootMismatch("tree"))
        ));
    }

    /// A tree holds at most `MAX_LEAVES` leaves: a longer `l` is refused
    /// wherever the request is used.
    #[test]
    fn too_many_requested_leaves_are_refused() {
        let leaves = |count: u8| -> Vec<LeafBytes> {
            (0..count)
                .map(|n| {
                    Leaf::Threshold {
                        n: 1,
                        keys: vec![key(10 + n).public_key()],
                    }
                    .to_leaf_bytes()
                    .unwrap()
                })
                .collect()
        };
        let mut option = NutrootOption {
            k: key(3).public_key(),
            l: Some(leaves(MAX_LEAVES as u8)),
            b: None,
        };
        option.validate().unwrap();
        let payment = option.pay(&key(5), &key(1)).unwrap();
        option
            .verify_payment(&payment.secret, &payment.spend_info, Some(&key(3)), &[])
            .unwrap();

        option.l = Some(leaves(MAX_LEAVES as u8 + 1));
        let too_many = |result: Result<(), Error>| {
            assert!(matches!(
                result,
                Err(Error::NutrootTooManyLeaves { actual: 9, max: 8 })
            ));
        };
        too_many(option.validate());
        too_many(option.check_spend_path());
        too_many(option.pay(&key(5), &key(1)).map(|_| ()));
        too_many(
            option
                .verify_payment(&payment.secret, &payment.spend_info, Some(&key(3)), &[])
                .map(|_| ()),
        );
    }

    /// Leaves that stand for one another are matched one-to-one, whichever
    /// of them a requested leaf is tried against first.
    #[test]
    fn exact_tree_matches_interchangeable_leaves() {
        let threshold = |n: u8| Leaf::Threshold {
            n: 1,
            keys: vec![key(n).public_key()],
        };
        // Key 4 is blind-me and not the payee's, so any point may replace
        // it; key 9 comes back verbatim.
        let blind_me = [key(4).public_key()];
        let blinding = Blinding {
            blind_me: &blind_me,
            owned: HashMap::new(),
        };
        let mut requested = vec![threshold(4); MAX_LEAVES - 1];
        requested.push(threshold(9));

        // The first requested leaf would take the only disclosed leaf the
        // last one accepts.
        let mut disclosed: Vec<Leaf> = (0..MAX_LEAVES as u8).map(|n| threshold(20 + n)).collect();
        disclosed[0] = threshold(9);
        assert!(exact_tree(&requested, &disclosed, &blinding));
        disclosed.reverse();
        assert!(exact_tree(&requested, &disclosed, &blinding));

        // Every blind-me leaf matches every disclosed leaf, and nothing
        // matches the verbatim one.
        disclosed[MAX_LEAVES - 1] = threshold(30);
        assert!(!exact_tree(&requested, &disclosed, &blinding));

        // Two requested leaves cannot share a disclosed leaf.
        let requested = vec![threshold(9), threshold(9)];
        assert!(!exact_tree(
            &requested,
            &[threshold(9), threshold(20)],
            &blinding
        ));
        assert!(exact_tree(
            &requested,
            &[threshold(9), threshold(9)],
            &blinding
        ));
        assert!(!exact_tree(&requested, &[threshold(9)], &blinding));
    }

    #[test]
    fn json_round_trip() {
        let json = serde_json::json!({
            "k": "02f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9",
            "l": [AFTER_LEAF],
            "b": [KEY4],
        });
        let option: NutrootOption = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&option).unwrap(), json);
    }

    /// tests/18-tests.md NUMS request with `b`: the payment the spec lists
    #[test]
    fn nums_request_with_blinding_vector() {
        let option = request(nums_h(), true);
        let payment = option.pay(&key(5), &key(7)).unwrap();
        assert_eq!(
            payment.secret.to_hex(),
            "02fb23814e330739413a6e3982a21916002962002bc101ac105a28e0cf3bcb46d1"
        );
        let expected: SpendInfo = serde_json::from_value(serde_json::json!({
            "E": "022f8bde4d1a07209355b4a7250a5c5128e88b84bddc619ab7cba8d569b240efe4",
            "K": "028edfebd6fdea3e1d89359af20868a2e76315b36cdb1a79de497a1757ca7bd407",
            "u": "0000000000000000000000000000000000000000000000000000000000000007",
            "tree": [BLINDED_LEAF],
        }))
        .unwrap();
        assert_eq!(payment.spend_info, expected);
        // The payee (no receiver key needed under NUMS) accepts it.
        option
            .verify_payment(&payment.secret, &payment.spend_info, None, &[])
            .unwrap();
    }

    /// tests/18-tests.md: the payer's own key (test key `6`) in the blind-me
    /// slot reconstructs and matches the tree, and the owner of key `4`
    /// rejects it
    #[test]
    fn blind_me_slot_vector() {
        let option = request(nums_h(), true);
        let secret = PublicKey::from_hex(
            "02d8c1a2b8dfb450e12c7bbabf07b26b14c06d8bf695a2fa36a813b6eac64be6e7",
        )
        .unwrap();
        let spend_info: SpendInfo = serde_json::from_value(serde_json::json!({
            "E": "022f8bde4d1a07209355b4a7250a5c5128e88b84bddc619ab7cba8d569b240efe4",
            "K": "028edfebd6fdea3e1d89359af20868a2e76315b36cdb1a79de497a1757ca7bd407",
            "u": "0000000000000000000000000000000000000000000000000000000000000007",
            "tree": ["00020200010104002103fff97bd5755eeea420453a14355235d382f6472f8568a18b2f057a146029755606000468a3be80"],
        }))
        .unwrap();
        option
            .verify_payment(&secret, &spend_info, None, &[])
            .unwrap();
        option
            .verify_payment(&secret, &spend_info, None, &[key(9)])
            .unwrap();
        assert!(matches!(
            option.verify_payment(&secret, &spend_info, None, &[key(4)]),
            Err(Error::NutrootMismatch("tree"))
        ));

        // The honest payment is the owner's blinding.
        let payment = option.pay(&key(5), &key(7)).unwrap();
        option
            .verify_payment(&payment.secret, &payment.spend_info, None, &[key(4)])
            .unwrap();
    }

    /// The owner of a `b` key checks its blinding in every leaf, on either
    /// kind of request, and whatever order the tree arrives in.
    #[test]
    fn owned_blind_me_keys_are_checked() {
        let other = Leaf::Threshold {
            n: 1,
            keys: vec![key(9).public_key(), key(4).public_key()],
        };
        for k in [key(3).public_key(), nums_h()] {
            let receiver = (k != nums_h()).then(|| key(3));
            let mut option = request(k, true);
            option
                .l
                .get_or_insert_with(Vec::new)
                .insert(0, other.to_leaf_bytes().unwrap());
            let payment = option.pay(&key(5), &key(7)).unwrap();
            let internal_key = match receiver.is_some() {
                true => blind_slot(&key(5), &k, 0).unwrap(),
                false => payment.spend_info.internal_key.unwrap(),
            };
            let verify = |tree: Vec<LeafBytes>| {
                let root = merkle_root(&tree).unwrap();
                let secret =
                    tweaked_key(&internal_key, &tweak(&internal_key, Some(&root))).unwrap();
                let mut spend_info = payment.spend_info.clone();
                spend_info.tree = Some(tree);
                option.verify_payment(&secret, &spend_info, receiver.as_ref(), &[key(4)])
            };
            let honest = payment.spend_info.tree.clone().unwrap();
            verify(honest.clone()).unwrap();
            verify(honest.iter().rev().cloned().collect()).unwrap();

            // Each owned slot in turn holds another key, or the owner's key
            // left unblinded.
            for substitute in [key(6).public_key(), key(4).public_key()] {
                let first = Leaf::Threshold {
                    n: 1,
                    keys: vec![key(9).public_key(), substitute],
                }
                .to_leaf_bytes()
                .unwrap();
                let second = with_keys(
                    &LeafBytes::from_str(AFTER_LEAF)
                        .unwrap()
                        .parse_known()
                        .unwrap(),
                    vec![substitute],
                )
                .to_leaf_bytes()
                .unwrap();
                for tree in [
                    vec![first, honest[1].clone()],
                    vec![honest[0].clone(), second],
                ] {
                    assert!(matches!(verify(tree), Err(Error::NutrootMismatch("tree"))));
                }
            }
        }
    }

    /// tests/18-tests.md: the NUMS request's creqA encoding
    #[test]
    fn nums_request_creq_a_vector() {
        use std::str::FromStr;

        use crate::nuts::nut18::PaymentRequest;

        let encoded = "creqAo2FhCGF1Y3NhdGdudXRyb290o2FreEIwMjUwOTI5Yjc0YzFhMDQ5NTRiNzhiNGI2MDM1ZTk3YTVlMDc4YTVhMGYyOGVjOTZkNTQ3YmZlZTlhY2U4MDNhYzBhbIF4YjAwMDIwMjAwMDEwMTA0MDAyMTAyZTQ5M2RiZjFjMTBkODBmMzU4MWU0OTA0OTMwYjE0MDRjYzZjMTM5MDBlZTA3NTg0NzRmYTk0YWJlOGM0Y2QxMzA2MDAwNDY4YTNiZTgwYWKBeEIwMmU0OTNkYmYxYzEwZDgwZjM1ODFlNDkwNDkzMGIxNDA0Y2M2YzEzOTAwZWUwNzU4NDc0ZmE5NGFiZThjNGNkMTM=";
        let decoded = PaymentRequest::from_str(encoded).unwrap();
        assert_eq!(decoded.nutroot, Some(request(nums_h(), true)));
        assert_eq!(decoded.to_string(), encoded);
    }
}
