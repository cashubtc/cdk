use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use cashu::Amount;
use cdk_integration_tests::cli::{init_logging, CommonArgs};
use cdk_integration_tests::init_regtest::{start_regtest_end_with_config, RegtestNetworkConfig};
use cdk_ldk_node::CdkLdkNodeBuilder;
use clap::Parser;
use ldk_node::lightning::ln::msgs::SocketAddress;
use tokio::signal;
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;

#[derive(Parser, Debug)]
#[command(name = "start-regtest")]
#[command(about = "Start regtest environment", long_about = None)]
struct Args {
    #[command(flatten)]
    common: CommonArgs,

    /// Bitcoin Core RPC host
    #[arg(
        long,
        env = "CDK_REGTEST_BITCOIND_RPC_HOST",
        default_value = "127.0.0.1"
    )]
    bitcoind_rpc_host: String,

    /// Bitcoin Core RPC port
    #[arg(long, env = "CDK_REGTEST_BITCOIND_RPC_PORT", default_value_t = 18443)]
    bitcoind_rpc_port: u16,

    /// Bitcoin Core RPC user
    #[arg(
        long,
        env = "CDK_REGTEST_BITCOIND_RPC_USER",
        default_value = "testuser"
    )]
    bitcoind_rpc_user: String,

    /// Bitcoin Core RPC password
    #[arg(
        long,
        env = "CDK_REGTEST_BITCOIND_RPC_PASSWORD",
        default_value = "testpass"
    )]
    bitcoind_rpc_password: String,

    /// Bitcoin Core ZMQ rawblock port
    #[arg(long, env = "CDK_REGTEST_ZMQ_RAW_BLOCK_PORT", default_value_t = 28332)]
    zmq_raw_block_port: u16,

    /// Bitcoin Core ZMQ rawtx port
    #[arg(long, env = "CDK_REGTEST_ZMQ_RAW_TX_PORT", default_value_t = 28333)]
    zmq_raw_tx_port: u16,

    /// Initial blocks to mine on a fresh chain
    #[arg(long, env = "CDK_REGTEST_INITIAL_BLOCKS", default_value_t = 200)]
    initial_blocks: u64,

    /// CLN node 1 P2P port
    #[arg(long, env = "CDK_REGTEST_CLN1_PORT", default_value_t = 19846)]
    cln1_port: u16,

    /// CLN node 2 P2P port
    #[arg(long, env = "CDK_REGTEST_CLN2_PORT", default_value_t = 19847)]
    cln2_port: u16,

    /// LND node 1 P2P port
    #[arg(long, env = "CDK_REGTEST_LND1_PORT", default_value_t = 18449)]
    lnd1_port: u16,

    /// LND node 1 gRPC port
    #[arg(long, env = "CDK_REGTEST_LND1_RPC_PORT", default_value_t = 10009)]
    lnd1_rpc_port: u16,

    /// LND node 2 P2P port
    #[arg(long, env = "CDK_REGTEST_LND2_PORT", default_value_t = 18410)]
    lnd2_port: u16,

    /// LND node 2 gRPC port
    #[arg(long, env = "CDK_REGTEST_LND2_RPC_PORT", default_value_t = 10010)]
    lnd2_rpc_port: u16,

    /// LDK Node temporary setup P2P port
    #[arg(long, env = "CDK_REGTEST_LDK_SETUP_PORT", default_value_t = 8092)]
    ldk_setup_port: u16,

    /// Skip starting Lightning nodes (start bitcoind only)
    #[arg(long, env = "CDK_REGTEST_SKIP_LN", default_value_t = false)]
    skip_ln: bool,

    /// Skip initializing the temporary LDK setup node
    #[arg(long, default_value_t = false)]
    skip_ldk: bool,

    /// Working directory path
    work_dir: String,
}

impl Args {
    fn to_network_config(&self) -> RegtestNetworkConfig {
        RegtestNetworkConfig {
            bitcoind_rpc_host: self.bitcoind_rpc_host.clone(),
            bitcoind_rpc_port: self.bitcoind_rpc_port,
            bitcoind_rpc_user: self.bitcoind_rpc_user.clone(),
            bitcoind_rpc_password: self.bitcoind_rpc_password.clone(),
            zmq_raw_block_port: self.zmq_raw_block_port,
            zmq_raw_tx_port: self.zmq_raw_tx_port,
            initial_blocks: self.initial_blocks,
            cln1_port: self.cln1_port,
            cln2_port: self.cln2_port,
            lnd1_port: self.lnd1_port,
            lnd1_rpc_port: self.lnd1_rpc_port,
            lnd2_port: self.lnd2_port,
            lnd2_rpc_port: self.lnd2_rpc_port,
        }
    }
}

fn signal_progress(work_dir: &Path) {
    let mut pipe = OpenOptions::new()
        .write(true)
        .open(work_dir.join("progress_pipe"))
        .expect("Failed to open pipe");

    pipe.write_all(b"checkpoint1\n")
        .expect("Failed to write to pipe");
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    // Initialize logging based on CLI arguments
    init_logging(args.common.enable_logging, args.common.log_level);

    let temp_dir = PathBuf::from_str(&args.work_dir)?;
    let network_config = args.to_network_config();

    let shutdown_regtest = Arc::new(Notify::new());
    let shutdown_clone = Arc::clone(&shutdown_regtest);
    let shutdown_clone_two = Arc::clone(&shutdown_regtest);

    let inner_node = if !args.skip_ln && !args.skip_ldk {
        let ldk_work_dir = temp_dir.join("ldk_mint");
        let node_builder = CdkLdkNodeBuilder::new(
            bitcoin::Network::Regtest,
            cdk_ldk_node::ChainSource::BitcoinRpc(cdk_ldk_node::BitcoinRpcConfig {
                host: network_config.bitcoind_rpc_host.clone(),
                port: network_config.bitcoind_rpc_port,
                user: network_config.bitcoind_rpc_user.clone(),
                password: network_config.bitcoind_rpc_password.clone(),
            }),
            ldk_work_dir.to_string_lossy().to_string(),
            cdk_common::common::FeeReserve {
                min_fee_reserve: Amount::ZERO,
                percent_fee_reserve: 0.0,
            },
            vec![SocketAddress::TcpIpV4 {
                addr: [127, 0, 0, 1],
                port: args.ldk_setup_port,
            }],
            std::sync::Arc::new(cdk_sqlite::mint::memory::empty().await?),
        );
        let cdk_ldk = node_builder.build()?;

        let node = cdk_ldk.node();
        // The setup node is stopped by `start_regtest_end_with_config`. `ldk-node` 0.7 can
        // panic when dropping a stopped node, so keep this short-lived wrapper
        // alive for the rest of the regtest process.
        std::mem::forget(cdk_ldk);
        Some(node)
    } else {
        None
    };

    let temp_dir_clone = temp_dir.clone();
    let skip_ln = args.skip_ln;

    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        start_regtest_end_with_config(
            &temp_dir_clone,
            &network_config,
            tx,
            shutdown_clone,
            inner_node,
            skip_ln,
        )
        .await
        .expect("Error starting regtest");
    });

    match timeout(Duration::from_secs(300), rx).await {
        Ok(Ok(())) => {
            tracing::info!("Regtest set up");
            signal_progress(&temp_dir);
        }
        Ok(Err(err)) => {
            tracing::error!("regtest setup task exited before signaling readiness: {err}");
            anyhow::bail!("Could not set up regtest");
        }
        Err(_) => {
            tracing::error!("regtest setup timed out after 5 minutes");
            anyhow::bail!("Could not set up regtest");
        }
    }

    let shutdown_future = async {
        // Wait for Ctrl+C signal
        signal::ctrl_c()
            .await
            .expect("failed to install CTRL+C handler");
        tracing::info!("Shutdown signal received");
        println!("\nReceived Ctrl+C, shutting down mints...");
        shutdown_clone_two.notify_waiters();
    };

    shutdown_future.await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_default_match_network_config_default() {
        let args = Args::parse_from(["start-regtest", "/tmp/work"]);
        assert_eq!(args.to_network_config(), RegtestNetworkConfig::default());
        assert_eq!(args.ldk_setup_port, 8092);
        assert!(!args.skip_ln);
        assert!(!args.skip_ldk);
        assert_eq!(args.work_dir, "/tmp/work");
    }

    #[test]
    fn args_override_network_config_fields() {
        let args = Args::parse_from([
            "start-regtest",
            "--bitcoind-rpc-host",
            "127.0.0.2",
            "--bitcoind-rpc-port",
            "19443",
            "--bitcoind-rpc-user",
            "alice",
            "--bitcoind-rpc-password",
            "secret",
            "--zmq-raw-block-port",
            "29332",
            "--zmq-raw-tx-port",
            "29333",
            "--initial-blocks",
            "150",
            "--cln1-port",
            "29846",
            "--cln2-port",
            "29847",
            "--lnd1-port",
            "28449",
            "--lnd1-rpc-port",
            "20009",
            "--lnd2-port",
            "28410",
            "--lnd2-rpc-port",
            "20010",
            "--ldk-setup-port",
            "9092",
            "--skip-ldk",
            "/tmp/custom",
        ]);
        let cfg = args.to_network_config();
        assert_eq!(cfg.bitcoind_rpc_addr(), "127.0.0.2:19443");
        assert_eq!(cfg.bitcoind_rpc_user, "alice");
        assert_eq!(cfg.bitcoind_rpc_password, "secret");
        assert_eq!(cfg.zmq_raw_block_uri(), "tcp://127.0.0.1:29332");
        assert_eq!(cfg.zmq_raw_tx_uri(), "tcp://127.0.0.1:29333");
        assert_eq!(cfg.initial_blocks, 150);
        assert_eq!(cfg.cln1_port, 29846);
        assert_eq!(cfg.cln2_port, 29847);
        assert_eq!(cfg.lnd1_port, 28449);
        assert_eq!(cfg.lnd1_rpc_port, 20009);
        assert_eq!(cfg.lnd2_port, 28410);
        assert_eq!(cfg.lnd2_rpc_port, 20010);
        assert_eq!(args.ldk_setup_port, 9092);
        assert!(args.skip_ldk);
    }
}
