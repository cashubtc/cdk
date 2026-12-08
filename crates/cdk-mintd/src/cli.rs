use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(about = "A cashu mint written in rust", author = env!("CARGO_PKG_AUTHORS"), version = env!("CARGO_PKG_VERSION"))]
pub struct CLIArgs {
    #[arg(
        short,
        long,
        help = "Use the <directory> as the location of the database",
        required = false
    )]
    pub work_dir: Option<PathBuf>,
    #[cfg(feature = "sqlcipher")]
    #[arg(
        short,
        long,
        global = true,
        help = "Database password for SQLCipher (required when opening an encrypted database)"
    )]
    pub password: Option<String>,
    #[arg(
        short,
        long,
        global = true,
        help = "Legacy startup flag; use `config init` or `config apply` instead",
        required = false
    )]
    pub config: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        help = "Legacy seed file; accepted only by `config migrate`",
        required = false
    )]
    pub seed_file: Option<PathBuf>,
    #[arg(
        long,
        help = "Enable logging output",
        required = false,
        action = clap::ArgAction::SetTrue,
        default_value = "true"
    )]
    pub enable_logging: bool,
    #[command(subcommand)]
    pub command: Option<Commands>,
}

impl CLIArgs {
    /// Whether the command opens the mint database.
    ///
    /// `config validate` and `config migrate` read and write only configuration documents.
    pub fn opens_database(&self) -> bool {
        match &self.command {
            Some(Commands::Config(config)) => !matches!(
                &config.command,
                ConfigCommands::Validate(_) | ConfigCommands::Migrate(_)
            ),
            Some(Commands::Accounting(_)) | None => true,
        }
    }

    /// The database password, rejected for a command that opens no database.
    #[cfg(feature = "sqlcipher")]
    pub fn database_password(&self) -> anyhow::Result<Option<String>> {
        match (self.opens_database(), &self.password) {
            (false, Some(_)) => {
                anyhow::bail!("--password applies only to commands that open the database")
            }
            (_, password) => Ok(password.clone()),
        }
    }
}

/// Commands exposed by the `cdk-mintd` binary.
#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Manage the database-backed mintd configuration.
    Config(ConfigArgs),
    /// Manage durable keyset accounting.
    Accounting(AccountingArgs),
}

/// Arguments for durable keyset accounting commands.
#[derive(Debug, Args)]
pub struct AccountingArgs {
    #[command(subcommand)]
    pub command: AccountingCommands,
}

/// Durable keyset accounting operations.
#[derive(Debug, Subcommand)]
pub enum AccountingCommands {
    /// Drain queued keyset accounting events into materialized totals.
    Flush(FlushAccountingArgs),
}

/// Arguments for draining durable keyset accounting events.
#[derive(Debug, Args)]
pub struct FlushAccountingArgs {
    /// Maximum accounting events applied per transaction.
    #[arg(long, default_value_t = cdk::mint::KeysetAccountingConfig::default().batch_size)]
    pub batch_size: usize,
}

/// Arguments for database-backed configuration management.
#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: ConfigCommands,
}

/// Database-backed configuration operations.
#[derive(Debug, Subcommand)]
pub enum ConfigCommands {
    /// Convert a legacy TOML plus environment overrides into an import document.
    Migrate(MigrateConfigArgs),
    /// Initialize an unconfigured database from a TOML document.
    Init(InitConfigArgs),
    /// Validate a TOML document without changing the database.
    Validate(ConfigFileArgs),
    /// Replace the configuration used by the next mintd start.
    Apply(ApplyConfigArgs),
    /// Restore the last configuration known to have been applied.
    Rollback,
    /// Print the stored configuration document.
    Show,
    /// Export the stored configuration document.
    Export(ExportConfigArgs),
}

/// Arguments for initializing database-backed configuration.
#[derive(Debug, Args)]
pub struct InitConfigArgs {
    /// TOML document to import.
    #[arg(long)]
    pub file: PathBuf,
    /// Initialize a database that has never served a mint.
    #[arg(
        long,
        required_unless_present = "existing_mint",
        conflicts_with = "existing_mint"
    )]
    pub new_mint: bool,
    /// Import configuration into a database containing an existing mint.
    #[arg(
        long,
        required_unless_present = "new_mint",
        conflicts_with = "new_mint"
    )]
    pub existing_mint: bool,
    /// Permit an existing mint to create a BDK wallet when no wallet database exists.
    #[arg(long, requires = "existing_mint", conflicts_with = "new_mint")]
    pub allow_new_bdk_wallet: bool,
}

/// Arguments for migrating a legacy configuration.
#[derive(Debug, Args)]
pub struct MigrateConfigArgs {
    /// Legacy TOML document to read.
    #[arg(long)]
    pub file: PathBuf,
    /// Migrated TOML document to write.
    #[arg(long)]
    pub output: PathBuf,
    /// Directory for literal secrets extracted from the legacy TOML.
    #[arg(long)]
    pub secrets_dir: Option<PathBuf>,
    /// Overwrite generated output and secret files.
    #[arg(long)]
    pub force: bool,
}

/// Arguments containing a configuration document path.
#[derive(Debug, Args)]
pub struct ConfigFileArgs {
    /// TOML document to read or write.
    #[arg(long)]
    pub file: PathBuf,
}

/// Arguments for exporting the stored configuration.
#[derive(Debug, Args)]
pub struct ExportConfigArgs {
    /// TOML document to write.
    #[arg(long)]
    pub file: PathBuf,
    /// Overwrite the destination if it already exists.
    #[arg(long)]
    pub force: bool,
}

/// Arguments for replacing the stored configuration.
#[derive(Debug, Args)]
pub struct ApplyConfigArgs {
    /// TOML document to validate and store.
    #[arg(long)]
    pub file: PathBuf,
    /// Validate the document and persisted constraints without writing it.
    #[arg(long)]
    pub validate_only: bool,
    /// Permit creation of a BDK wallet when no wallet database exists.
    #[arg(long)]
    pub allow_new_bdk_wallet: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_configuration_commands() {
        CLIArgs::try_parse_from([
            "cdk-mintd",
            "config",
            "init",
            "--new-mint",
            "--file",
            "/tmp/mint.toml",
        ])
        .expect("new-mint initialization should parse");
        CLIArgs::try_parse_from([
            "cdk-mintd",
            "config",
            "init",
            "--existing-mint",
            "--file",
            "/tmp/mint.toml",
        ])
        .expect("existing-mint initialization should parse");
        CLIArgs::try_parse_from([
            "cdk-mintd",
            "config",
            "validate",
            "--file",
            "/tmp/mint.toml",
        ])
        .expect("configuration validation should parse");

        let args =
            CLIArgs::try_parse_from(["cdk-mintd", "config", "export", "--file", "/tmp/mint.toml"])
                .expect("configuration export should parse");
        assert!(matches!(
            args.command,
            Some(Commands::Config(ConfigArgs {
                command: ConfigCommands::Export(ExportConfigArgs { force: false, .. }),
            }))
        ));

        let args = CLIArgs::try_parse_from([
            "cdk-mintd",
            "config",
            "export",
            "--file",
            "/tmp/mint.toml",
            "--force",
        ])
        .expect("configuration export should parse");
        assert!(matches!(
            args.command,
            Some(Commands::Config(ConfigArgs {
                command: ConfigCommands::Export(ExportConfigArgs { force: true, .. }),
            }))
        ));

        CLIArgs::try_parse_from([
            "cdk-mintd",
            "config",
            "apply",
            "--file",
            "/tmp/mint.toml",
            "--validate-only",
        ])
        .expect("configuration apply should parse");
        CLIArgs::try_parse_from(["cdk-mintd", "config", "show"])
            .expect("configuration show should parse");
        CLIArgs::try_parse_from(["cdk-mintd", "config", "rollback"])
            .expect("configuration rollback should parse");

        let args = CLIArgs::try_parse_from([
            "cdk-mintd",
            "config",
            "migrate",
            "--file",
            "/tmp/legacy.toml",
            "--output",
            "/tmp/migrated.toml",
            "--secrets-dir",
            "/tmp/mint-secrets",
        ])
        .expect("configuration migration should parse");
        assert!(matches!(
            args.command,
            Some(Commands::Config(ConfigArgs {
                command: ConfigCommands::Migrate(MigrateConfigArgs { force: false, .. }),
            }))
        ));

        let args = CLIArgs::try_parse_from([
            "cdk-mintd",
            "--seed-file",
            "/tmp/seed.txt",
            "config",
            "migrate",
            "--file",
            "/tmp/legacy.toml",
            "--output",
            "/tmp/migrated.toml",
        ])
        .expect("legacy seed-file migration should parse");
        assert_eq!(args.seed_file, Some(PathBuf::from("/tmp/seed.txt")));
    }

    #[test]
    fn initialization_requires_exactly_one_mint_mode() {
        assert!(CLIArgs::try_parse_from([
            "cdk-mintd",
            "config",
            "init",
            "--file",
            "/tmp/mint.toml",
        ])
        .is_err());
        assert!(CLIArgs::try_parse_from([
            "cdk-mintd",
            "config",
            "init",
            "--new-mint",
            "--existing-mint",
            "--file",
            "/tmp/mint.toml",
        ])
        .is_err());
        assert!(CLIArgs::try_parse_from([
            "cdk-mintd",
            "config",
            "init",
            "--new-mint",
            "--allow-new-bdk-wallet",
            "--file",
            "/tmp/mint.toml",
        ])
        .is_err());

        let args = CLIArgs::try_parse_from([
            "cdk-mintd",
            "config",
            "init",
            "--existing-mint",
            "--allow-new-bdk-wallet",
            "--file",
            "/tmp/mint.toml",
        ])
        .expect("existing mint may explicitly allow a new BDK wallet");
        assert!(matches!(
            args.command,
            Some(Commands::Config(ConfigArgs {
                command: ConfigCommands::Init(InitConfigArgs {
                    allow_new_bdk_wallet: true,
                    ..
                }),
            }))
        ));
    }

    #[cfg(feature = "sqlcipher")]
    #[test]
    fn commands_without_a_database_reject_password() {
        for command in [
            &["config", "validate", "--file", "/tmp/mint.toml"][..],
            &[
                "config",
                "migrate",
                "--file",
                "/tmp/legacy.toml",
                "--output",
                "/tmp/migrated.toml",
            ][..],
        ] {
            let args = CLIArgs::try_parse_from(
                ["cdk-mintd", "--password", "pass-value"]
                    .into_iter()
                    .chain(command.iter().copied()),
            )
            .expect("arguments should parse");

            let error = args
                .database_password()
                .expect_err("the command opens no database");
            assert!(!error.to_string().contains("pass-value"), "{error}");
        }
    }

    #[cfg(feature = "sqlcipher")]
    #[test]
    fn commands_with_a_database_accept_password() {
        for command in [
            &[][..],
            &["config", "show"][..],
            &["accounting", "flush"][..],
        ] {
            let args = CLIArgs::try_parse_from(
                ["cdk-mintd", "--password", "pass-value"]
                    .into_iter()
                    .chain(command.iter().copied()),
            )
            .expect("arguments should parse");

            assert_eq!(
                args.database_password()
                    .expect("the command opens the database"),
                Some("pass-value".to_string())
            );
        }
    }

    #[test]
    fn parses_accounting_flush_command() {
        let default_args = CLIArgs::try_parse_from(["cdk-mintd", "accounting", "flush"])
            .expect("default accounting flush should parse");
        assert!(default_args.opens_database());
        assert!(matches!(
            default_args.command,
            Some(Commands::Accounting(AccountingArgs {
                command: AccountingCommands::Flush(FlushAccountingArgs { batch_size: 1000 }),
            }))
        ));

        let custom_args = CLIArgs::try_parse_from([
            "cdk-mintd",
            "--work-dir",
            "/tmp/mint",
            "accounting",
            "flush",
            "--batch-size",
            "250",
        ])
        .expect("custom batch size accounting flush should parse");
        assert_eq!(custom_args.work_dir, Some(PathBuf::from("/tmp/mint")));
        assert!(matches!(
            custom_args.command,
            Some(Commands::Accounting(AccountingArgs {
                command: AccountingCommands::Flush(FlushAccountingArgs { batch_size: 250 }),
            }))
        ));
    }

    #[test]
    fn no_subcommand_still_parses_daemon_startup() {
        let args = CLIArgs::try_parse_from(["cdk-mintd"]).expect("daemon arguments should parse");
        assert!(args.command.is_none());
    }
}
