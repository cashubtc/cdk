use std::env;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use cdk::types::FeeReserve;
use cdk_cln::Cln as CdkCln;
use cdk_common::database::DynKVStore;
use cdk_lnd::Lnd as CdkLnd;
use cdk_sqlite::mint::memory;
use ldk_node::lightning::ln::msgs::SocketAddress;
use ldk_node::Node;
use tokio::sync::oneshot::Sender;
use tokio::sync::Notify;

use crate::ln_regtest::bitcoin_client::BitcoinClient;
use crate::ln_regtest::bitcoind::Bitcoind;
use crate::ln_regtest::cln::Clnd;
use crate::ln_regtest::ln_client::{ClnClient, LightningClient, LndClient};
use crate::ln_regtest::lnd::Lnd;

pub const BITCOIND_ADDR: &str = "127.0.0.1:18443";
pub const ZMQ_RAW_BLOCK: &str = "tcp://127.0.0.1:28332";
pub const ZMQ_RAW_TX: &str = "tcp://127.0.0.1:28333";
pub const BITCOIN_RPC_USER: &str = "testuser";
pub const BITCOIN_RPC_PASS: &str = "testpass";

const BITCOIN_DIR: &str = "bitcoin";

pub const LND_ADDR: &str = "0.0.0.0:18449";
pub const LND_RPC_ADDR: &str = "localhost:10009";

pub const LND_TWO_ADDR: &str = "0.0.0.0:18410";
pub const LND_TWO_RPC_ADDR: &str = "localhost:10010";

pub const CLN_ADDR: &str = "127.0.0.1:19846";
pub const CLN_TWO_ADDR: &str = "127.0.0.1:19847";

/// Network configuration for Bitcoin Core and Lightning nodes in regtest
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegtestNetworkConfig {
    /// Bitcoin Core RPC host (e.g. `127.0.0.1`)
    pub bitcoind_rpc_host: String,
    /// Bitcoin Core RPC port (e.g. `18443`)
    pub bitcoind_rpc_port: u16,
    /// Bitcoin Core RPC username
    pub bitcoind_rpc_user: String,
    /// Bitcoin Core RPC password
    pub bitcoind_rpc_password: String,
    /// Bitcoin Core ZMQ rawblock port
    pub zmq_raw_block_port: u16,
    /// Bitcoin Core ZMQ rawtx port
    pub zmq_raw_tx_port: u16,
    /// Number of initial regtest blocks to ensure exist
    pub initial_blocks: u64,
    /// CLN node 1 P2P port
    pub cln1_port: u16,
    /// CLN node 2 P2P port
    pub cln2_port: u16,
    /// LND node 1 P2P port
    pub lnd1_port: u16,
    /// LND node 1 gRPC port
    pub lnd1_rpc_port: u16,
    /// LND node 2 P2P port
    pub lnd2_port: u16,
    /// LND node 2 gRPC port
    pub lnd2_rpc_port: u16,
}

impl Default for RegtestNetworkConfig {
    fn default() -> Self {
        Self {
            bitcoind_rpc_host: "127.0.0.1".to_string(),
            bitcoind_rpc_port: 18443,
            bitcoind_rpc_user: BITCOIN_RPC_USER.to_string(),
            bitcoind_rpc_password: BITCOIN_RPC_PASS.to_string(),
            zmq_raw_block_port: 28332,
            zmq_raw_tx_port: 28333,
            initial_blocks: 200,
            cln1_port: 19846,
            cln2_port: 19847,
            lnd1_port: 18449,
            lnd1_rpc_port: 10009,
            lnd2_port: 18410,
            lnd2_rpc_port: 10010,
        }
    }
}

impl RegtestNetworkConfig {
    /// Full Bitcoin Core RPC address (`host:port`)
    pub fn bitcoind_rpc_addr(&self) -> String {
        format!("{}:{}", self.bitcoind_rpc_host, self.bitcoind_rpc_port)
    }

    /// ZMQ rawblock endpoint URI
    pub fn zmq_raw_block_uri(&self) -> String {
        format!("tcp://127.0.0.1:{}", self.zmq_raw_block_port)
    }

    /// ZMQ rawtx endpoint URI
    pub fn zmq_raw_tx_uri(&self) -> String {
        format!("tcp://127.0.0.1:{}", self.zmq_raw_tx_port)
    }
}

/// Configuration for regtest environment
pub struct RegtestConfig {
    pub mint_addr: String,
    pub cln_port: u16,
    pub lnd_port: u16,
    pub temp_dir: PathBuf,
}

impl Default for RegtestConfig {
    fn default() -> Self {
        Self {
            mint_addr: "127.0.0.1".to_string(),
            cln_port: 8085,
            lnd_port: 8087,
            temp_dir: std::env::temp_dir().join("cdk-itests-default"),
        }
    }
}

pub fn get_mint_url_with_config(config: &RegtestConfig, which: &str) -> String {
    let port = match which {
        "0" => config.cln_port,
        "1" => config.lnd_port,
        _ => panic!("Unknown mint identifier: {which}"),
    };
    format!("http://{}:{}", config.mint_addr, port)
}

pub fn get_mint_ws_url_with_config(config: &RegtestConfig, which: &str) -> String {
    let port = match which {
        "0" => config.cln_port,
        "1" => config.lnd_port,
        _ => panic!("Unknown mint identifier: {which}"),
    };
    format!("ws://{}:{}/v1/ws", config.mint_addr, port)
}

pub fn get_temp_dir() -> PathBuf {
    let dir = env::var("CDK_ITESTS_DIR").expect("Temp dir not set");
    std::fs::create_dir_all(&dir).unwrap();
    dir.parse().expect("Valid path buf")
}

pub fn get_temp_dir_with_config(config: &RegtestConfig) -> &PathBuf {
    &config.temp_dir
}

pub fn get_bitcoin_dir(temp_dir: &Path) -> PathBuf {
    let dir = temp_dir.join(BITCOIN_DIR);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

pub fn init_bitcoind(work_dir: &Path) -> Bitcoind {
    Bitcoind::new(
        get_bitcoin_dir(work_dir),
        BITCOIND_ADDR.parse().unwrap(),
        BITCOIN_RPC_USER.to_string(),
        BITCOIN_RPC_PASS.to_string(),
        ZMQ_RAW_BLOCK.to_string(),
        ZMQ_RAW_TX.to_string(),
    )
}

pub fn init_bitcoin_client() -> Result<BitcoinClient> {
    BitcoinClient::new(
        "wallet".to_string(),
        BITCOIND_ADDR.into(),
        None,
        Some(BITCOIN_RPC_USER.to_string()),
        Some(BITCOIN_RPC_PASS.to_string()),
    )
}

pub fn get_cln_dir(work_dir: &Path, name: &str) -> PathBuf {
    let dir = work_dir.join("cln").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

pub fn get_lnd_dir(work_dir: &Path, name: &str) -> PathBuf {
    let dir = work_dir.join("lnd").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

pub fn get_lnd_cert_file_path(lnd_dir: &Path) -> PathBuf {
    lnd_dir.join("tls.cert")
}

pub fn get_lnd_macaroon_path(lnd_dir: &Path) -> PathBuf {
    lnd_dir.join("data/chain/bitcoin/regtest/admin.macaroon")
}

pub async fn init_lnd(
    work_dir: &Path,
    lnd_dir: PathBuf,
    lnd_addr: &str,
    lnd_rpc_addr: &str,
) -> Lnd {
    Lnd::new(
        get_bitcoin_dir(work_dir),
        lnd_dir,
        lnd_addr.parse().unwrap(),
        lnd_rpc_addr.to_string(),
        BITCOIN_RPC_USER.to_string(),
        BITCOIN_RPC_PASS.to_string(),
        ZMQ_RAW_BLOCK.to_string(),
        ZMQ_RAW_TX.to_string(),
    )
}

pub fn generate_block(bitcoin_client: &BitcoinClient) -> Result<()> {
    let mine_to_address = bitcoin_client.get_new_address()?;
    let blocks = 10;
    tracing::info!("Mining {blocks} blocks to {mine_to_address}");

    bitcoin_client.generate_blocks(&mine_to_address, 10)?;

    Ok(())
}

pub async fn create_cln_backend(cln_client: &ClnClient) -> Result<CdkCln> {
    create_cln_backend_with_options(cln_client, false).await
}

pub async fn create_cln_backend_with_options(
    cln_client: &ClnClient,
    expose_private_channels: bool,
) -> Result<CdkCln> {
    let rpc_path = cln_client.rpc_path.clone();

    let fee_reserve = FeeReserve {
        min_fee_reserve: 1.into(),
        percent_fee_reserve: 1.0,
    };

    let kv_store: DynKVStore = Arc::new(memory::empty().await?);
    Ok(CdkCln::new(rpc_path, fee_reserve, expose_private_channels, kv_store).await?)
}

pub async fn create_lnd_backend(lnd_client: &LndClient) -> Result<CdkLnd> {
    let fee_reserve = FeeReserve {
        min_fee_reserve: 1.into(),
        percent_fee_reserve: 1.0,
    };

    let kv_store: DynKVStore = Arc::new(memory::empty().await?);

    Ok(CdkLnd::new(
        lnd_client.address.clone(),
        lnd_client.cert_file.clone(),
        lnd_client.macaroon_file.clone(),
        fee_reserve,
        kv_store,
    )
    .await?)
}

/// Wait for an LN client's RPC to be ready, retrying with backoff.
/// This handles the race condition where the RPC server is still starting up.
pub async fn wait_for_ln_ready<C>(ln_client: &C) -> Result<()>
where
    C: LightningClient,
{
    let max_retries = 30;
    let mut delay = Duration::from_millis(100);

    for attempt in 1..=max_retries {
        match ln_client.wait_chain_sync().await {
            Ok(_) => return Ok(()),
            Err(e) => {
                let err_str = e.to_string().to_lowercase();
                // Check if this is a startup/connection error that might resolve
                // LND: "starting up", "not yet ready" (gRPC)
                // CLN: "connection refused", "no such file" (Unix socket not ready)
                let is_startup_error = err_str.contains("starting up")
                    || err_str.contains("not yet ready")
                    || err_str.contains("connection refused")
                    || err_str.contains("no such file")
                    || err_str.contains("transport error");

                if is_startup_error {
                    tracing::debug!(
                        "RPC server not ready yet (attempt {}/{}), retrying in {:?}...",
                        attempt,
                        max_retries,
                        delay
                    );
                    tokio::time::sleep(delay).await;
                    // Exponential backoff, capped at 2 seconds
                    delay = std::cmp::min(delay * 2, Duration::from_secs(2));
                } else {
                    // For other errors, return immediately
                    return Err(e);
                }
            }
        }
    }

    anyhow::bail!("RPC server did not become ready after {max_retries} retries")
}

pub async fn fund_ln<C>(bitcoin_client: &BitcoinClient, ln_client: &C) -> Result<()>
where
    C: LightningClient,
{
    let ln_address = ln_client.get_new_onchain_address().await?;

    bitcoin_client.send_to_address(&ln_address, 5_000_000)?;

    ln_client.wait_chain_sync().await?;

    let mine_to_address = bitcoin_client.get_new_address()?;
    bitcoin_client.generate_blocks(&mine_to_address, 10)?;

    ln_client.wait_chain_sync().await?;

    Ok(())
}

pub async fn open_channel<C1, C2>(cln_client: &C1, lnd_client: &C2) -> Result<()>
where
    C1: LightningClient,
    C2: LightningClient,
{
    let cln_info = cln_client.get_connect_info().await?;

    let cln_pubkey = cln_info.pubkey;
    let cln_address = cln_info.address;
    let cln_port = cln_info.port;

    lnd_client
        .connect_peer(cln_pubkey.to_string(), cln_address.to_string(), cln_port)
        .await
        .unwrap();

    cln_client.wait_chain_sync().await?;
    lnd_client.wait_chain_sync().await?;

    let max_retries = 10;
    let mut delay = Duration::from_millis(500);

    for attempt in 1..=max_retries {
        match lnd_client
            .open_channel(1_500_000, &cln_pubkey.to_string(), Some(750_000))
            .await
        {
            Ok(_) => return Ok(()),
            Err(err) => {
                let err_str = err.to_string();
                let retryable = err_str.contains("Could not afford") || err_str.contains("UTXO");

                if !retryable || attempt == max_retries {
                    return Err(err);
                }

                tracing::warn!(
                    "Channel open failed (attempt {attempt}/{max_retries}): {err_str}, retrying in {delay:?}..."
                );
                tokio::time::sleep(delay).await;
                delay = std::cmp::min(delay * 2, Duration::from_secs(5));
                lnd_client.wait_chain_sync().await?;
            }
        }
    }

    bail!("Channel open retries exhausted")
}

fn summarize_ldk_channels(node: &Node) -> String {
    let channel_summary = node
        .list_channels()
        .iter()
        .map(|channel| {
            let confirmations = match channel.confirmations {
                Some(confirmations) => confirmations.to_string(),
                None => "none".to_string(),
            };
            format!(
                "peer={} usable={} ready={} confirmations={} inbound_msat={} outbound_msat={}",
                channel.counterparty_node_id,
                channel.is_usable,
                channel.is_channel_ready,
                confirmations,
                channel.inbound_capacity_msat,
                channel.outbound_capacity_msat
            )
        })
        .collect::<Vec<_>>()
        .join("; ");

    if channel_summary.is_empty() {
        "none".to_string()
    } else {
        channel_summary
    }
}

async fn wait_ldk_channels_usable(node: &Node, peer_ids: &[&str], max_checks: u32) -> Result<()> {
    for check in 0..=max_checks {
        node.sync_wallets()?;
        let channels = node.list_channels();
        let missing_peers = peer_ids
            .iter()
            .copied()
            .filter(|peer_id| {
                !channels.iter().any(|channel| {
                    channel.counterparty_node_id.to_string() == *peer_id && channel.is_usable
                })
            })
            .collect::<Vec<_>>();

        if missing_peers.is_empty() {
            tracing::info!("All expected LDK channels are usable");
            return Ok(());
        }

        if check == max_checks {
            break;
        }

        tracing::warn!(
            "Waiting for usable LDK channels with peers: {}",
            missing_peers.join(", ")
        );

        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    bail!(
        "Timeout waiting for usable LDK channels; channels: {}",
        summarize_ldk_channels(node)
    )
}

pub async fn start_regtest_end(
    work_dir: &Path,
    sender: Sender<()>,
    notify: Arc<Notify>,
    ldk_node: Option<Arc<Node>>,
    skip_ln: bool,
) -> anyhow::Result<()> {
    start_regtest_end_with_config(
        work_dir,
        &RegtestNetworkConfig::default(),
        sender,
        notify,
        ldk_node,
        skip_ln,
    )
    .await
}

/// Start regtest Bitcoin and Lightning network with explicit network configuration
pub async fn start_regtest_end_with_config(
    work_dir: &Path,
    config: &RegtestNetworkConfig,
    sender: Sender<()>,
    notify: Arc<Notify>,
    ldk_node: Option<Arc<Node>>,
    skip_ln: bool,
) -> anyhow::Result<()> {
    let bitcoind_rpc_addr = config.bitcoind_rpc_addr();
    let zmq_raw_block = config.zmq_raw_block_uri();
    let zmq_raw_tx = config.zmq_raw_tx_uri();

    let mut bitcoind = Bitcoind::new(
        get_bitcoin_dir(work_dir),
        PathBuf::from(&bitcoind_rpc_addr),
        config.bitcoind_rpc_user.clone(),
        config.bitcoind_rpc_password.clone(),
        zmq_raw_block.clone(),
        zmq_raw_tx.clone(),
    );
    bitcoind.start_bitcoind()?;

    let bitcoin_client = BitcoinClient::new(
        "wallet".to_string(),
        PathBuf::from(&bitcoind_rpc_addr),
        None,
        Some(config.bitcoind_rpc_user.clone()),
        Some(config.bitcoind_rpc_password.clone()),
    )?;
    bitcoin_client.create_wallet().ok();
    bitcoin_client.load_wallet()?;

    let current_blocks = bitcoin_client.get_block_count().unwrap_or(0);
    let blocks_to_mine = config.initial_blocks.saturating_sub(current_blocks);
    if blocks_to_mine > 0 {
        let new_add = bitcoin_client.get_new_address()?;
        bitcoin_client.generate_blocks(&new_add, blocks_to_mine)?;
    }

    if skip_ln {
        // Send notification that regtest set up is complete
        sender.send(()).expect("Could not send oneshot");

        // Wait until we are told to shutdown
        notify.notified().await;
        return Ok(());
    }

    let cln_one_dir = get_cln_dir(work_dir, "one");
    let mut clnd = Clnd::new(
        get_bitcoin_dir(work_dir),
        cln_one_dir.clone(),
        format!("127.0.0.1:{}", config.cln1_port).into(),
        config.bitcoind_rpc_user.clone(),
        config.bitcoind_rpc_password.clone(),
    )
    .with_bitcoin_rpc(config.bitcoind_rpc_host.clone(), config.bitcoind_rpc_port);
    clnd.start_clnd()?;

    let cln_client = ClnClient::new(cln_one_dir.clone(), None).await?;

    wait_for_ln_ready(&cln_client).await?;

    fund_ln(&bitcoin_client, &cln_client).await.unwrap();

    // Create second cln
    let cln_two_dir = get_cln_dir(work_dir, "two");
    let mut clnd_two = Clnd::new(
        get_bitcoin_dir(work_dir),
        cln_two_dir.clone(),
        format!("127.0.0.1:{}", config.cln2_port).into(),
        config.bitcoind_rpc_user.clone(),
        config.bitcoind_rpc_password.clone(),
    )
    .with_bitcoin_rpc(config.bitcoind_rpc_host.clone(), config.bitcoind_rpc_port);
    clnd_two.start_clnd()?;

    let cln_two_client = ClnClient::new(cln_two_dir.clone(), None).await?;

    wait_for_ln_ready(&cln_two_client).await?;

    fund_ln(&bitcoin_client, &cln_two_client).await.unwrap();

    let lnd_dir = get_lnd_dir(work_dir, "one");
    println!("{}", lnd_dir.display());

    let lnd_one_addr = format!("0.0.0.0:{}", config.lnd1_port);
    let lnd_one_rpc_addr = format!("localhost:{}", config.lnd1_rpc_port);
    let mut lnd = Lnd::new(
        get_bitcoin_dir(work_dir),
        lnd_dir.clone(),
        PathBuf::from(&lnd_one_addr),
        lnd_one_rpc_addr.clone(),
        config.bitcoind_rpc_user.clone(),
        config.bitcoind_rpc_password.clone(),
        zmq_raw_block.clone(),
        zmq_raw_tx.clone(),
    )
    .with_bitcoin_rpc_host(bitcoind_rpc_addr.clone());
    lnd.start_lnd().unwrap();
    tracing::info!("Started lnd node");

    let lnd_client = LndClient::new(
        format!("https://{lnd_one_rpc_addr}"),
        get_lnd_cert_file_path(&lnd_dir),
        get_lnd_macaroon_path(&lnd_dir),
    )
    .await?;

    wait_for_ln_ready(&lnd_client).await?;

    if let Some(node) = ldk_node.as_ref() {
        tracing::info!("Starting ldk node");
        node.start()?;
        let addr = node.onchain_payment().new_address().unwrap();
        bitcoin_client.send_to_address(&addr.to_string(), 5_000_000)?;
    }

    fund_ln(&bitcoin_client, &lnd_client).await.unwrap();

    // create second lnd node
    let lnd_two_dir = get_lnd_dir(work_dir, "two");
    let lnd_two_addr = format!("0.0.0.0:{}", config.lnd2_port);
    let lnd_two_rpc_addr = format!("localhost:{}", config.lnd2_rpc_port);
    let mut lnd_two = Lnd::new(
        get_bitcoin_dir(work_dir),
        lnd_two_dir.clone(),
        PathBuf::from(&lnd_two_addr),
        lnd_two_rpc_addr.clone(),
        config.bitcoind_rpc_user.clone(),
        config.bitcoind_rpc_password.clone(),
        zmq_raw_block,
        zmq_raw_tx,
    )
    .with_bitcoin_rpc_host(bitcoind_rpc_addr);
    lnd_two.start_lnd().unwrap();
    tracing::info!("Started second lnd node");

    let lnd_two_client = LndClient::new(
        format!("https://{lnd_two_rpc_addr}"),
        get_lnd_cert_file_path(&lnd_two_dir),
        get_lnd_macaroon_path(&lnd_two_dir),
    )
    .await?;

    wait_for_ln_ready(&lnd_two_client).await?;

    fund_ln(&bitcoin_client, &lnd_two_client).await.unwrap();

    // Open channels concurrently
    // Open channels
    {
        open_channel(&cln_client, &lnd_client).await.unwrap();
        tracing::info!("Opened channel between cln and lnd one");
        generate_block(&bitcoin_client)?;
        open_channel(&cln_client, &cln_two_client).await.unwrap();
        tracing::info!("Opened channel between cln and cln two");
        generate_block(&bitcoin_client)?;

        open_channel(&lnd_client, &lnd_two_client).await.unwrap();
        tracing::info!("Opened channel between lnd and lnd two");
        generate_block(&bitcoin_client)?;

        // open_channel(&cln_client, &lnd_two_client).await.unwrap();
        // tracing::info!("Opened channel between cln and lnd two");
        open_channel(&cln_two_client, &lnd_client).await.unwrap();
        tracing::info!("Opened channel between cln two and lnd");
        generate_block(&bitcoin_client)?;

        open_channel(&cln_client, &lnd_two_client).await.unwrap();
        tracing::info!("Opened channel between cln and lnd two");
        generate_block(&bitcoin_client)?;

        if let Some(node) = ldk_node {
            // Sync LDK wallet so it sees its confirmed on-chain balance
            // This is needed for anchor channel reserves
            node.sync_wallets()?;

            let pubkey = node.node_id();
            let listen_addr = node.listening_addresses();
            let listen_addr = listen_addr.as_ref().unwrap().first().unwrap();

            let (listen_addr, port) = match listen_addr {
                SocketAddress::TcpIpV4 { addr, port } => (Ipv4Addr::from(*addr).to_string(), port),
                _ => panic!(),
            };

            tracing::info!("Opening channel from cln to ldk");

            cln_client
                .connect_peer(pubkey.to_string(), listen_addr.clone(), *port)
                .await?;

            // Wait for CLN to sync after previous block generation to ensure UTXOs are available
            cln_client.wait_chain_sync().await?;

            // Retry opening channel with backoff - UTXO indexing may lag behind chain sync
            let mut delay = Duration::from_millis(500);
            let max_retries = 10;
            let mut last_err = None;
            for attempt in 1..=max_retries {
                match cln_client
                    .open_channel(1_500_000, &pubkey.to_string(), Some(750_000))
                    .await
                {
                    Ok(_) => {
                        last_err = None;
                        break;
                    }
                    Err(e) => {
                        let err_str = e.to_string();
                        // Check if this is a UTXO availability error that might resolve
                        if err_str.contains("Could not afford") || err_str.contains("UTXO") {
                            tracing::warn!(
                                "Channel open failed (attempt {}/{}): {}, retrying in {:?}...",
                                attempt,
                                max_retries,
                                err_str,
                                delay
                            );
                            last_err = Some(e);
                            tokio::time::sleep(delay).await;
                            delay = std::cmp::min(delay * 2, Duration::from_secs(5));
                            // Re-sync chain state before retry
                            cln_client.wait_chain_sync().await?;
                        } else {
                            // For other errors, fail immediately
                            panic!("Failed to open channel to LDK: {}", e);
                        }
                    }
                }
            }
            if let Some(e) = last_err {
                panic!(
                    "Failed to open channel to LDK after {} retries: {}",
                    max_retries, e
                );
            }

            generate_block(&bitcoin_client)?;

            let cln_two_info = cln_two_client.get_connect_info().await?;

            cln_client
                .connect_peer(cln_two_info.pubkey, listen_addr.clone(), cln_two_info.port)
                .await?;

            tracing::info!("Preparing LDK channel readiness");

            let cln_info = cln_client.get_connect_info().await?;

            node.connect(
                cln_info.pubkey.parse()?,
                SocketAddress::TcpIpV4 {
                    addr: cln_info
                        .address
                        .split('.')
                        .map(|part| part.parse())
                        .collect::<Result<Vec<u8>, _>>()?
                        .try_into()
                        .unwrap(),
                    port: cln_info.port,
                },
                true,
            )?;

            tracing::info!("Ldk channels opened");

            node.sync_wallets()?;

            tracing::info!("Ldk wallet synced");

            wait_ldk_channels_usable(&node, &[cln_info.pubkey.as_str()], 100).await?;

            cln_client
                .wait_channel_active_with_peer(&pubkey.to_string())
                .await?;

            cln_client.wait_channels_active().await?;

            lnd_client.wait_channels_active().await?;

            let stop_result = node.stop();
            // This setup-only node is intentionally restarted by the mint from
            // the same storage and seed. `ldk-node` 0.7 can panic when dropping
            // a stopped node, so avoid running its Drop implementation here.
            std::mem::forget(node);
            stop_result?;
        } else {
            cln_client.wait_channels_active().await?;

            lnd_client.wait_channels_active().await?;

            generate_block(&bitcoin_client)?;
        }
    }

    tracing::info!("Regtest channels active");

    // Send notification that regtest set up is complete
    sender.send(()).expect("Could not send oneshot");

    // Wait until we are told to shutdown
    // If we return the bitcoind, lnd, and cln will be dropped and shutdown
    notify.notified().await;

    Ok(())
}
