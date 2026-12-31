//! CLAnd

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};

/// Clnd
pub struct Clnd {
    data_dir: PathBuf,
    bitcoin_data_dir: PathBuf,
    addr: PathBuf,
    child: Option<Child>,
    bitcoin_rpc_host: String,
    bitcoin_rpc_port: u16,
    bitcoin_rpc_user: String,
    bitcoin_rpc_password: String,
}

impl Clnd {
    /// Create new [`Clnd`]
    pub fn new(
        bitcoin_data_dir: PathBuf,
        data_dir: PathBuf,
        addr: PathBuf,
        bitcoin_rpc_user: String,
        bitcoin_rpc_password: String,
    ) -> Self {
        Self {
            data_dir,
            bitcoin_data_dir,
            addr,
            child: None,
            bitcoin_rpc_host: "127.0.0.1".to_string(),
            bitcoin_rpc_port: 18443,
            bitcoin_rpc_user,
            bitcoin_rpc_password,
        }
    }

    /// Override Bitcoin Core RPC host and port
    pub fn with_bitcoin_rpc(mut self, host: String, port: u16) -> Self {
        self.bitcoin_rpc_host = host;
        self.bitcoin_rpc_port = port;
        self
    }

    /// Start clnd
    pub fn start_clnd(&mut self) -> Result<()> {
        let mut cmd = Command::new("lightningd");
        cmd.arg(format!(
            "--bitcoin-datadir={}",
            self.bitcoin_data_dir.to_string_lossy()
        ));
        cmd.arg("--network=regtest");
        cmd.arg("--log-level=debug");
        cmd.arg(format!(
            "--lightning-dir={}",
            self.data_dir.to_string_lossy()
        ));
        cmd.arg(format!("--bitcoin-rpcconnect={}", self.bitcoin_rpc_host));
        cmd.arg(format!("--bitcoin-rpcport={}", self.bitcoin_rpc_port));
        cmd.arg(format!("--bitcoin-rpcuser={}", self.bitcoin_rpc_user));
        cmd.arg(format!(
            "--bitcoin-rpcpassword={}",
            self.bitcoin_rpc_password
        ));

        cmd.arg(format!("--bind-addr={}", self.addr.to_string_lossy()));
        cmd.arg(format!(
            "--log-file={}",
            self.data_dir.join("debug.log").to_string_lossy()
        ));

        // Send output to dev null
        cmd.stdout(Stdio::null());

        let child = cmd.spawn()?;

        self.child = Some(child);

        // Let clnd start up
        sleep(Duration::from_secs(5));

        Ok(())
    }

    pub fn pid(&self) -> Result<u32> {
        let child = self.child.as_ref().ok_or(anyhow!("Unknown child"))?;

        Ok(child.id())
    }

    /// Stop clnd
    pub fn stop_clnd(&mut self) -> Result<()> {
        let child = self.child.take();

        match child {
            Some(mut child) => {
                child.kill()?;
            }
            None => bail!("No child to kill"),
        }

        Ok(())
    }
}

impl Drop for Clnd {
    fn drop(&mut self) {
        tracing::info!("Dropping clnd");
        if let Err(err) = self.stop_clnd() {
            tracing::error!("Could not stop clnd: {}", err);
        }
    }
}
