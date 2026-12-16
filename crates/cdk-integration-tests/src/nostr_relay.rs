//! Shared local `nostr-rs-relay` subprocess helper for Nostr e2e tests.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use nostr::prelude::RelayUrl;

/// Manage a local `nostr-rs-relay` subprocess on an ephemeral TCP port.
///
/// Kills the subprocess and removes its temporary database directory on [`Drop`].
#[derive(Debug)]
pub struct NostrRelay {
    child: Option<Child>,
    port: u16,
    db_dir: PathBuf,
}

impl NostrRelay {
    /// Start a local `nostr-rs-relay` on a free TCP port.
    ///
    /// If `nostr-rs-relay` is unavailable on `PATH`:
    /// - In CI (`CI` environment variable set), panics loudly so a broken
    ///   devShell cannot silently skip the test.
    /// - Locally, returns `None` so the caller can skip gracefully.
    pub fn start() -> Option<Self> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").ok()?;
        let port = listener.local_addr().ok()?.port();
        drop(listener);

        let db_dir = std::env::temp_dir().join(format!("nostr-relay-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&db_dir).ok()?;

        let config_path = db_dir.join("config.toml");
        let config = format!(
            r#"[network]
port = {port}
address = "127.0.0.1"
"#
        );
        if std::fs::write(&config_path, config).is_err() {
            let _ = std::fs::remove_dir_all(&db_dir);
            return None;
        }

        let child = match Command::new("nostr-rs-relay")
            .arg("--config")
            .arg(&config_path)
            .arg("--db")
            .arg(&db_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&db_dir);
                if std::env::var("CI").is_ok() {
                    panic!(
                        "nostr-rs-relay not on PATH in CI ({err}); the regtest devShell must provide it"
                    );
                }
                return None;
            }
        };

        Some(Self {
            child: Some(child),
            port,
            db_dir,
        })
    }

    /// Return the TCP port the relay is configured to listen on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Return the `ws://127.0.0.1:<port>` WebSocket URL for the relay.
    pub fn ws_url(&self) -> String {
        format!("ws://127.0.0.1:{}", self.port)
    }

    /// Return the parsed [`RelayUrl`] for the relay.
    pub fn relay_url(&self) -> RelayUrl {
        RelayUrl::parse(&self.ws_url()).expect("valid local relay url")
    }

    /// Poll the relay's TCP port until it accepts connections or `timeout` expires.
    pub async fn wait_ready(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            if tokio::net::TcpStream::connect(("127.0.0.1", self.port))
                .await
                .is_ok()
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Drop for NostrRelay {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.db_dir);
    }
}
