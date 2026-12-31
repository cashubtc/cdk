//! Bitcoind

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};

fn prefixed_path_arg(prefix: &str, path: &Path) -> OsString {
    let mut argument = OsString::from(prefix);
    argument.push(path);
    argument
}

/// Bitcoind
pub struct Bitcoind {
    rpc_user: String,
    rpc_password: String,
    addr: PathBuf,
    data_dir: PathBuf,
    child: Option<Child>,
    zmq_raw_block: String,
    zmq_raw_tx: String,
}

impl Bitcoind {
    /// Create new [`Bitcoind`]
    pub fn new(
        data_dir: PathBuf,
        addr: PathBuf,
        rpc_user: String,
        rpc_password: String,
        zmq_raw_block: String,
        zmq_raw_tx: String,
    ) -> Self {
        Self {
            rpc_user,
            rpc_password,
            addr,
            data_dir,
            child: None,
            zmq_raw_block,
            zmq_raw_tx,
        }
    }

    fn build_args(&self) -> Vec<OsString> {
        let mut args = vec![
            OsString::from("-regtest"),
            prefixed_path_arg("-datadir=", &self.data_dir),
            OsString::from("-fallbackfee=0.00001"),
            OsString::from("-rpcallowip=0.0.0.0/0"),
            OsString::from(format!("-rpcuser={}", self.rpc_user)),
            OsString::from(format!("-rpcpassword={}", self.rpc_password)),
            OsString::from(format!("-zmqpubrawblock={}", self.zmq_raw_block)),
            OsString::from(format!("-zmqpubrawtx={}", self.zmq_raw_tx)),
            OsString::from("-deprecatedrpc=warnings"),
        ];

        let addr_str = self.addr.to_string_lossy();
        if let Some((host, port)) = addr_str.rsplit_once(':') {
            if !host.is_empty() {
                args.push(OsString::from(format!("-rpcbind={host}")));
            }
            if !port.is_empty() {
                args.push(OsString::from(format!("-rpcport={port}")));
            }
        }

        args
    }

    /// Start bitcoind
    pub fn start_bitcoind(&mut self) -> Result<()> {
        println!("Starting bitcoind");

        std::fs::create_dir_all(&self.data_dir)?;
        println!("created dir: {}", self.data_dir.display());

        let mut cmd = Command::new("bitcoind");
        cmd.args(self.build_args());

        // Send output to dev null
        cmd.stdout(Stdio::null());

        let child = cmd.spawn().map_err(|e| {
            anyhow!(
                "Failed to spawn bitcoind process: {}. Is 'bitcoind' installed and in your PATH?",
                e
            )
        })?;

        self.child = Some(child);

        // Let bitcoind start up
        sleep(Duration::from_secs(5));

        Ok(())
    }

    pub fn pid(&self) -> Result<u32> {
        let child = self.child.as_ref().ok_or(anyhow!("Unknown child"))?;

        Ok(child.id())
    }

    /// Stop bitcoind
    pub fn stop_bitcoind(&mut self) -> Result<()> {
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

impl Drop for Bitcoind {
    fn drop(&mut self) {
        tracing::info!("Dropping bitcoind");
        if let Err(err) = self.stop_bitcoind() {
            tracing::error!("Could not stop bitcoind: {}", err);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    use super::*;

    #[test]
    fn datadir_argument_preserves_non_utf8_bytes() {
        let path = PathBuf::from(OsString::from_vec(b"data-\xff".to_vec()));

        assert_eq!(
            prefixed_path_arg("-datadir=", &path).as_bytes(),
            b"-datadir=data-\xff"
        );
    }

    #[test]
    fn build_args_includes_rpc_bind_and_port() {
        let bitcoind = Bitcoind::new(
            PathBuf::from("/tmp/btc"),
            PathBuf::from("127.0.0.2:19443"),
            "alice".to_string(),
            "secret".to_string(),
            "tcp://127.0.0.1:29332".to_string(),
            "tcp://127.0.0.1:29333".to_string(),
        );
        let args: Vec<String> = bitcoind
            .build_args()
            .into_iter()
            .map(|a| a.to_string_lossy().to_string())
            .collect();

        assert!(args.contains(&"-rpcbind=127.0.0.2".to_string()));
        assert!(args.contains(&"-rpcport=19443".to_string()));
        assert!(args.contains(&"-rpcuser=alice".to_string()));
        assert!(args.contains(&"-rpcpassword=secret".to_string()));
        assert!(args.contains(&"-zmqpubrawblock=tcp://127.0.0.1:29332".to_string()));
        assert!(args.contains(&"-zmqpubrawtx=tcp://127.0.0.1:29333".to_string()));
    }
}
