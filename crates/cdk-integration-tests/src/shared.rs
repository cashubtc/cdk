#![allow(clippy::needless_update)]
//! Shared utilities for mint integration tests
//!
//! This module provides common functionality used across different
//! integration test binaries to reduce code duplication.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use cdk_axum::cache;
use cdk_mintd::config::{Database, DatabaseEngine};
use tokio::signal;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::cli::{init_logging, CommonArgs};

/// Default minimum mint amount for test mints
const DEFAULT_MIN_MINT: u64 = 1;
/// Default maximum mint amount for test mints
const DEFAULT_MAX_MINT: u64 = 500_000;
/// Default minimum melt amount for test mints
const DEFAULT_MIN_MELT: u64 = 1;
/// Default maximum melt amount for test mints
const DEFAULT_MAX_MELT: u64 = 500_000;

/// Wait for mint to be ready by checking its info endpoint, with optional shutdown signal
pub async fn wait_for_mint_ready_with_shutdown(
    port: u16,
    timeout_secs: u64,
    shutdown_notify: Arc<CancellationToken>,
) -> Result<()> {
    wait_for_mint_ready(port, timeout_secs, shutdown_notify, None).await
}

/// Wait for a mint with the expected description to be ready.
pub async fn wait_for_mint_ready_with_description_and_shutdown(
    port: u16,
    timeout_secs: u64,
    shutdown_notify: Arc<CancellationToken>,
    expected_description: &str,
) -> Result<()> {
    wait_for_mint_ready(
        port,
        timeout_secs,
        shutdown_notify,
        Some(expected_description),
    )
    .await
}

async fn wait_for_mint_ready(
    port: u16,
    timeout_secs: u64,
    shutdown_notify: Arc<CancellationToken>,
    expected_description: Option<&str>,
) -> Result<()> {
    let url = format!("http://127.0.0.1:{port}/v1/info");
    let start_time = std::time::Instant::now();
    let http_client = cdk_common::HttpClient::new();

    println!("Waiting for mint on port {port} to be ready...");

    loop {
        // Check if timeout has been reached
        if start_time.elapsed().as_secs() > timeout_secs {
            return Err(anyhow::anyhow!("Timeout waiting for mint on port {}", port));
        }

        if shutdown_notify.is_cancelled() {
            return Err(anyhow::anyhow!("Canceled waiting for {}", port));
        }

        tokio::select! {
            // Try to make a request to the mint info endpoint
            result = http_client.get_raw(&url) => {
                match result {
                    Ok(response) => {
                        if response.is_success() {
                            match expected_description {
                                Some(expected_description) => {
                                    match response.json::<cdk::nuts::MintInfo>().await {
                                        Ok(info)
                                            if info.description.as_deref()
                                                == Some(expected_description) =>
                                        {
                                            println!("Mint on port {port} is ready");
                                            return Ok(());
                                        }
                                        Ok(_) => {
                                            println!(
                                                "Service on port {port} is not the expected mint"
                                            );
                                        }
                                        Err(err) => {
                                            println!(
                                                "Could not decode mint info from port {port}: {err}"
                                            );
                                        }
                                    }
                                }
                                None => {
                                    println!("Mint on port {port} is ready");
                                    return Ok(());
                                }
                            }
                        } else {
                            println!(
                                "Mint on port {} returned status: {}",
                                port,
                                response.status()
                            );
                        }
                    }
                    Err(e) => {
                        println!("Error connecting to mint on port {port}: {e}");
                    }
                }
            }

            // Check for shutdown signal
            _ = shutdown_notify.cancelled() => {
                return Err(anyhow::anyhow!(
                    "Shutdown requested while waiting for mint on port {}",
                    port
                ));
            }
        }

        // Wait before retrying to avoid overwhelming the mint during startup
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Initialize working directory
pub fn init_working_directory(work_dir: &str) -> Result<PathBuf> {
    let temp_dir = PathBuf::from_str(work_dir)?;

    // Create the temp directory if it doesn't exist
    fs::create_dir_all(&temp_dir)?;

    Ok(temp_dir)
}

/// Write environment variables to .env file
pub fn write_env_file(temp_dir: &Path, env_vars: &[(&str, &str)]) -> Result<()> {
    let mut env_content = String::new();

    for (key, value) in env_vars {
        env_content.push_str(&format!("{}={}\n", key, shell_quote(value)));
    }

    let env_path = temp_dir.join(".env");
    let temporary_path = temp_dir.join(format!(".env.{}.tmp", Uuid::new_v4()));
    let write_result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)?;
        file.write_all(env_content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary_path, env_path)?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(temporary_path);
    }

    write_result
}

/// Quote a string for safe use as one POSIX shell word.
pub fn shell_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');

    for ch in value.chars() {
        match ch {
            '\'' => quoted.push_str("'\\''"),
            _ => quoted.push(ch),
        }
    }

    quoted.push('\'');
    quoted
}

/// Create a shutdown handler that listens for Ctrl+C
pub fn create_shutdown_handler() -> Arc<Notify> {
    let notify = Arc::new(Notify::new());
    let notify_clone = notify.clone();

    tokio::spawn(async move {
        signal::ctrl_c().await.expect("failed to listen for event");
        println!("\nShutdown signal received");
        notify_clone.notify_waiters();
    });

    notify
}

/// Wait for shutdown signal
pub async fn wait_for_shutdown_signal(shutdown: Arc<Notify>) {
    shutdown.notified().await;
    println!("Shutting down...");
}

/// Display mint information
pub fn display_mint_info(port: u16, work_dir: &Path, database_type: &str) {
    let temp_dir = work_dir.to_path_buf();
    println!("\nMint is running!");
    println!("Port: {}", port);
    println!("Temp directory: {temp_dir:?}");
    println!("Database type: {database_type}");
}

/// Create settings for a fake wallet mint
pub fn create_fake_wallet_settings(
    port: u16,
    database: &str,
    mnemonic: Option<String>,
    signatory_config: Option<cdk_mintd::config::Signatory>,
    fake_wallet_config: Option<cdk_mintd::config::FakeWallet>,
    onchain_config: Option<cdk_mintd::config::Onchain>,
) -> cdk_mintd::config::Settings {
    let engine = DatabaseEngine::from_str(database).expect("valid database");

    // If using PostgreSQL, get the connection URL from the environment or use default
    let postgres_config = if engine == DatabaseEngine::Postgres {
        let url = std::env::var("CDK_MINTD_DATABASE_URL").unwrap_or_else(|_| {
            "postgresql://cdk_user:cdk_password@localhost:5432/cdk_mint".to_string()
        });
        Some(cdk_mintd::config::PostgresConfig {
            url,
            ..Default::default()
        })
    } else {
        None
    };

    cdk_mintd::config::Settings {
        info: cdk_mintd::config::Info {
            url: format!("http://127.0.0.1:{port}"),
            quote_ttl: None,

            listen_host: "127.0.0.1".to_string(),
            listen_port: port,
            seed: None,
            mnemonic: mnemonic.clone(),
            input_fee_ppk: None,
            use_keyset_v2: None,
            keyset_version: None,
            keyset_refresh_interval_ms: None,
            shutdown_timeout_seconds: None,
            keyset_rotation_interval_seconds: 0,
            postgres_state_notifications: false,
            http_cache: cache::Config::default(),
            logging: cdk_mintd::config::LoggingConfig {
                output: cdk_mintd::config::LoggingOutput::Both,
                console_level: Some("debug".to_string()),
                file_level: Some("debug".to_string()),
            },
            enable_info_page: None,
        },
        signatory: signatory_config,
        mint_info: cdk_mintd::config::MintInfo::default(),
        limits: cdk_mintd::config::Limits::default(),
        payment_backend: vec![
            cdk_mintd::config::PaymentBackend {
                backend: cdk_mintd::config::PaymentBackendType::FakeWallet,
                unit: cdk::nuts::CurrencyUnit::Sat,
                invoice_description: None,
                min_mint: DEFAULT_MIN_MINT.into(),
                max_mint: DEFAULT_MAX_MINT.into(),
                min_melt: DEFAULT_MIN_MELT.into(),
                max_melt: DEFAULT_MAX_MELT.into(),
                ..Default::default()
            },
            cdk_mintd::config::PaymentBackend {
                backend: cdk_mintd::config::PaymentBackendType::FakeWallet,
                unit: cdk::nuts::CurrencyUnit::Usd,
                invoice_description: None,
                min_mint: DEFAULT_MIN_MINT.into(),
                max_mint: DEFAULT_MAX_MINT.into(),
                min_melt: DEFAULT_MIN_MELT.into(),
                max_melt: DEFAULT_MAX_MELT.into(),
                ..Default::default()
            },
        ],
        cln: None,
        lnd: None,
        ldk_node: None,
        onchain: onchain_config,
        fake_wallet: fake_wallet_config,
        grpc_processor: None,
        database: Database {
            engine,
            postgres: postgres_config,
        },
        auth_database: None,
        #[cfg(feature = "bdk")]
        bdk: None,
        mint_management_rpc: None,
        auth: None,
        prometheus: Some(Default::default()),
        ..Default::default()
    }
}

/// Create settings for a CLN mint
pub fn create_cln_settings(
    port: u16,
    _cln_rpc_path: PathBuf,
    mnemonic: String,
    cln_config: cdk_mintd::config::Cln,
) -> cdk_mintd::config::Settings {
    cdk_mintd::config::Settings {
        info: cdk_mintd::config::Info {
            url: format!("http://127.0.0.1:{port}"),
            quote_ttl: None,

            listen_host: "127.0.0.1".to_string(),
            listen_port: port,
            seed: None,
            mnemonic: Some(mnemonic),
            input_fee_ppk: None,
            use_keyset_v2: None,
            keyset_version: None,
            keyset_refresh_interval_ms: None,
            shutdown_timeout_seconds: None,
            keyset_rotation_interval_seconds: 0,
            postgres_state_notifications: false,
            http_cache: cache::Config::default(),
            logging: cdk_mintd::config::LoggingConfig {
                output: cdk_mintd::config::LoggingOutput::Both,
                console_level: Some("debug".to_string()),
                file_level: Some("debug".to_string()),
            },
            enable_info_page: None,
        },
        mint_info: cdk_mintd::config::MintInfo::default(),
        limits: cdk_mintd::config::Limits::default(),
        payment_backend: vec![cdk_mintd::config::PaymentBackend {
            backend: cdk_mintd::config::PaymentBackendType::Cln,
            unit: cdk::nuts::CurrencyUnit::Sat,
            invoice_description: None,
            min_mint: DEFAULT_MIN_MINT.into(),
            max_mint: DEFAULT_MAX_MINT.into(),
            min_melt: DEFAULT_MIN_MELT.into(),
            max_melt: DEFAULT_MAX_MELT.into(),
            ..Default::default()
        }],
        onchain: None,
        cln: Some(cln_config),
        lnd: None,
        ldk_node: None,
        fake_wallet: None,
        grpc_processor: None,
        database: cdk_mintd::config::Database::default(),
        auth_database: None,
        #[cfg(feature = "bdk")]
        bdk: None,
        mint_management_rpc: None,
        auth: None,
        prometheus: Some(Default::default()),
        ..Default::default()
    }
}

/// Create settings for an LND mint
pub fn create_lnd_settings(
    port: u16,
    lnd_config: cdk_mintd::config::Lnd,
    mnemonic: String,
) -> cdk_mintd::config::Settings {
    cdk_mintd::config::Settings {
        info: cdk_mintd::config::Info {
            quote_ttl: None,
            url: format!("http://127.0.0.1:{port}"),
            listen_host: "127.0.0.1".to_string(),
            listen_port: port,
            seed: None,
            mnemonic: Some(mnemonic),
            input_fee_ppk: None,
            use_keyset_v2: None,
            keyset_version: None,
            keyset_refresh_interval_ms: None,
            shutdown_timeout_seconds: None,
            keyset_rotation_interval_seconds: 0,
            postgres_state_notifications: false,
            http_cache: cache::Config::default(),
            logging: cdk_mintd::config::LoggingConfig {
                output: cdk_mintd::config::LoggingOutput::Both,
                console_level: Some("debug".to_string()),
                file_level: Some("debug".to_string()),
            },
            enable_info_page: None,
        },
        mint_info: cdk_mintd::config::MintInfo::default(),
        limits: cdk_mintd::config::Limits::default(),
        payment_backend: vec![cdk_mintd::config::PaymentBackend {
            backend: cdk_mintd::config::PaymentBackendType::Lnd,
            unit: cdk::nuts::CurrencyUnit::Sat,
            invoice_description: None,
            min_mint: DEFAULT_MIN_MINT.into(),
            max_mint: DEFAULT_MAX_MINT.into(),
            min_melt: DEFAULT_MIN_MELT.into(),
            max_melt: DEFAULT_MAX_MELT.into(),
            ..Default::default()
        }],
        onchain: None,
        lnd: Some(lnd_config),
        fake_wallet: None,
        grpc_processor: None,
        database: cdk_mintd::config::Database::default(),
        auth_database: None,
        #[cfg(feature = "bdk")]
        bdk: None,
        mint_management_rpc: None,
        auth: None,
        prometheus: Some(Default::default()),
        ..Default::default()
    }
}

pub fn setup_logging(common: &CommonArgs) {
    init_logging(common.enable_logging, common.log_level);
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn test_temp_dir(name: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "cdk_write_env_{name}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time should be after unix epoch")
                .as_nanos()
        ));
        fs::create_dir_all(&dir).expect("test temp dir should be created");
        dir
    }

    #[test]
    fn write_env_file_shell_quotes_plain_values() {
        let dir = test_temp_dir("plain");

        write_env_file(&dir, &[("CDK_TEST_MINT_URL", "http://127.0.0.1:8085")])
            .expect("env file should be written");

        let content = fs::read_to_string(dir.join(".env")).expect("env file should be readable");
        fs::remove_dir_all(&dir).expect("test temp dir should be removed");

        assert_eq!(content, "CDK_TEST_MINT_URL='http://127.0.0.1:8085'\n");
    }

    #[test]
    fn write_env_file_neutralizes_shell_injection() {
        let dir = test_temp_dir("injection");
        let marker = dir.join("command_was_executed");
        let malicious = format!(
            "127.0.0.1\"\nINJECTED_SECRET=\"pwned\n$(touch {})`date`'\\",
            marker.display()
        );

        write_env_file(&dir, &[("CDK_TEST_MINT_URL", &malicious)])
            .expect("env file should be written");

        let output = Command::new("bash")
            .arg("-c")
            .arg("source \"$1\" && test \"${INJECTED_SECRET-unset}\" = unset")
            .arg("bash")
            .arg(dir.join(".env"))
            .output()
            .expect("bash should run");

        assert!(
            output.status.success(),
            "sourcing env file allowed an injected variable: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !marker.exists(),
            "sourcing env file executed command substitution"
        );

        fs::remove_dir_all(&dir).expect("test temp dir should be removed");
    }

    #[cfg(unix)]
    #[test]
    fn write_env_file_replaces_symlink_without_overwriting_target() {
        let dir = test_temp_dir("symlink");
        let target = dir.join("target");
        fs::write(&target, "preserve me").expect("target should be written");
        symlink(&target, dir.join(".env")).expect("env symlink should be created");

        write_env_file(&dir, &[("CDK_TEST_MINT_URL", "http://127.0.0.1:8085")])
            .expect("env file should replace the symlink");

        assert_eq!(
            fs::read_to_string(&target).expect("target should remain readable"),
            "preserve me"
        );
        assert!(!fs::symlink_metadata(dir.join(".env"))
            .expect("env file should exist")
            .file_type()
            .is_symlink());

        fs::remove_dir_all(&dir).expect("test temp dir should be removed");
    }
}
