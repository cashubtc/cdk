//! Parity tests confirming `cdk_frost::bip32` descriptors match `cdk_bitcoin_wallet`.

use std::collections::BTreeMap;

use bdk_wallet::bitcoin::secp256k1::{PublicKey, Secp256k1, SecretKey};
use bdk_wallet::bitcoin::{Address, Network};
use cdk_bitcoin_wallet::DescriptorConfig;
use cdk_frost::bip32::{application_registration, FrostBip32, WalletBranch, WalletIndex};
use cdk_frost::{DerivedPublicPackage, MemberId, RootKeyEpoch};

const MAX_NORMAL_INDEX: u32 = (1 << 31) - 1;

fn application() -> DerivedPublicPackage {
    let secp = Secp256k1::new();
    let point = |value: u8| {
        let secret = SecretKey::from_slice(&[value; 32]).expect("test secret");
        PublicKey::from_secret_key(&secp, &secret).serialize()
    };
    let shares = BTreeMap::from([
        (MemberId::new(1).expect("member"), point(11)),
        (MemberId::new(2).expect("member"), point(12)),
        (MemberId::new(3).expect("member"), point(13)),
    ]);
    DerivedPublicPackage::new(
        RootKeyEpoch::new(7).expect("epoch"),
        application_registration().expect("registration"),
        2,
        shares,
        point(7),
    )
    .expect("application package")
}

#[test]
fn descriptors_and_frost_derivation_match_bdk() {
    let network = Network::Regtest;
    let adapter = FrostBip32::new(application(), network).expect("adapter");
    let descriptors = adapter.descriptors();
    let config = DescriptorConfig::new(&descriptors.external, &descriptors.internal, network)
        .expect("BDK descriptors");

    for (branch, descriptor) in [
        (WalletBranch::External, config.external()),
        (WalletBranch::Internal, config.internal()),
    ] {
        for raw_index in [0, 1, 17, 1_000_003, MAX_NORMAL_INDEX] {
            let index = WalletIndex::new(raw_index).expect("normal index");
            let target = adapter.derive(branch, index).expect("derived target");
            let script = descriptor
                .at_derivation_index(raw_index)
                .expect("descriptor child")
                .script_pubkey();
            let bdk_address = Address::from_script(&script, network).expect("P2TR address");
            assert_eq!(target.address(network).expect("FROST address"), bdk_address);
            assert_eq!(
                target.public_package().internal_group_key(),
                target.child_xpub().public_key.serialize()
            );
        }
    }
}

#[test]
fn public_derivation_property_matches_bdk_descriptors() {
    let network = Network::Signet;
    let adapter = FrostBip32::new(application(), network).expect("adapter");
    let descriptors = adapter.descriptors();
    let config = DescriptorConfig::new(&descriptors.external, &descriptors.internal, network)
        .expect("BDK descriptors");
    let mut candidate = 0x5a17_91d3_u32;
    for _ in 0..256 {
        candidate = candidate
            .wrapping_mul(1_664_525)
            .wrapping_add(1_013_904_223)
            & MAX_NORMAL_INDEX;
        let index = WalletIndex::new(candidate).expect("normal index");
        for (branch, descriptor) in [
            (WalletBranch::External, config.external()),
            (WalletBranch::Internal, config.internal()),
        ] {
            let target = adapter.derive(branch, index).expect("FROST child");
            let script = descriptor
                .at_derivation_index(candidate)
                .expect("descriptor child")
                .script_pubkey();
            assert_eq!(
                target.address(network).expect("FROST address"),
                Address::from_script(&script, network).expect("BDK address")
            );
        }
    }
}
