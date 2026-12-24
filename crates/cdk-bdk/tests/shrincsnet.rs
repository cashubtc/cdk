//! Live Hashcover SHRINCSnet (`hashcover.space`) connectivity tests.
//!
//! These tests connect to public Hashcover SHRINCSnet servers and are ignored by
//! default. Run them explicitly with:
//!
//! ```sh
//! cargo test -p cdk-bdk --test shrincsnet -- --ignored --nocapture
//! ```

use bdk_wallet::bitcoin::secp256k1::XOnlyPublicKey;
use bdk_wallet::bitcoin::{Network, Txid};
use bdk_wallet::chain::ChainPosition;
use bdk_wallet::{p2mr, shrincs, KeychainKind, Wallet};

const DEFAULT_ELECTRUM_URL: &str = "ssl://hashcover.space:50002";
const DEFAULT_ESPLORA_URL: &str = "https://hashcover.space/api";

// Known live P2MR address and transactions on Hashcover SHRINCSnet (block 1889).
const ECC_PK: &str = "5cb042c9c7b83656c14a7859f5278e105160f88e5824fe11c7d40b4a8159cff9";
const SHRINCS_PK: &str =
    "005a5c1d239df1cd07a1b77c7061760cc40dff3d22ca911ad06576531a936b2316a0cd3e479212ed2589ea7978f47851";
const EXPECTED_ADDRESS: &str = "tb1z3lflagl05cy8um95uhs7v4kwl3d22f8q9zzrfv6l54yd32whngzqzcyc9a";
const RECEIVE_TXID: &str = "d94af835ec973d8743ad27a53f600d613c0d2f1d82cca50c2f8bb40e46236ecc";
const SHRINCS_SPEND_TXID: &str = "7107ebdb9c01e2b9971a44bef2bda8f5b610ce942d92305c196f4aa5d02ef95c";

fn watch_only_shrincsnet_wallet() -> Wallet {
    let ecc: XOnlyPublicKey = ECC_PK.parse().expect("valid ECC pubkey");
    let shrincs_pk: shrincs::PublicKey = SHRINCS_PK.parse().expect("valid SHRINCS pubkey");
    let desc = p2mr::wallet_descriptor(&ecc, &shrincs_pk);

    let wallet = Wallet::create_single(desc)
        .network(Network::Signet)
        .create_wallet_no_persist()
        .expect("create P2MR signet wallet");
    assert_eq!(
        wallet
            .peek_address(KeychainKind::External, 0)
            .address
            .to_string(),
        EXPECTED_ADDRESS
    );
    wallet
}

#[cfg(feature = "electrum")]
#[test]
#[ignore = "connects to live Hashcover SHRINCSnet Electrum server"]
fn sync_live_shrincsnet_via_electrum() {
    use bdk_electrum::{electrum_client, BdkElectrumClient};

    let mut wallet = watch_only_shrincsnet_wallet();
    let url = std::env::var("SHRINCSNET_ELECTRUM_URL")
        .unwrap_or_else(|_| DEFAULT_ELECTRUM_URL.to_owned());
    let client = BdkElectrumClient::new(electrum_client::Client::new(&url).expect("electrum"));
    let update = client
        .full_scan(wallet.start_full_scan(), 1, 1, false)
        .expect("electrum full scan");
    wallet.apply_update(update).expect("apply update");

    for txid_str in [RECEIVE_TXID, SHRINCS_SPEND_TXID] {
        let txid: Txid = txid_str.parse().expect("txid");
        let wtx = wallet.get_tx(txid).expect("expected tx missing");
        assert!(matches!(
            wtx.chain_position,
            ChainPosition::Confirmed { anchor, .. } if anchor.block_id.height == 1889
        ));
    }
}

#[cfg(feature = "esplora")]
#[tokio::test]
#[ignore = "connects to live Hashcover SHRINCSnet Esplora server"]
async fn sync_live_shrincsnet_via_esplora() {
    use bdk_esplora::{esplora_client, EsploraAsyncExt};

    let mut wallet = watch_only_shrincsnet_wallet();
    let url =
        std::env::var("SHRINCSNET_ESPLORA_URL").unwrap_or_else(|_| DEFAULT_ESPLORA_URL.to_owned());
    let client = esplora_client::Builder::new(&url)
        .build_async()
        .expect("esplora client");
    let update = client
        .full_scan(wallet.start_full_scan(), 1, 1)
        .await
        .expect("esplora full scan");
    wallet.apply_update(update).expect("apply update");

    for txid_str in [RECEIVE_TXID, SHRINCS_SPEND_TXID] {
        let txid: Txid = txid_str.parse().expect("txid");
        let wtx = wallet.get_tx(txid).expect("expected tx missing");
        assert!(matches!(
            wtx.chain_position,
            ChainPosition::Confirmed { anchor, .. } if anchor.block_id.height == 1889
        ));
    }
}
