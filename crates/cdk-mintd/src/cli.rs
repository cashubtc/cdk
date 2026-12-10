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
        help = "Protected setup config for `federation setup` commands; as a startup flag it is obsolete, use `config init` or `config apply` instead",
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
    /// The `--config` path, when the selected command reads one.
    ///
    /// Only the `federation setup` ceremony commands take `--config` (their
    /// protected local setup config). For every other command it is an
    /// obsolete startup flag and this returns `None`.
    pub fn command_config(&self) -> Option<&std::path::Path> {
        match &self.command {
            #[cfg(feature = "federation")]
            Some(Commands::Federation(args))
                if matches!(args.command, FederationCommand::Setup(_)) =>
            {
                self.config.as_deref()
            }
            _ => None,
        }
    }

    /// Whether `--config` was given to a command that does not read it.
    pub fn has_obsolete_config(&self) -> bool {
        self.config.is_some() && self.command_config().is_none()
    }
}

/// Commands exposed by the `cdk-mintd` binary.
#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Generate or inspect federation setup material.
    #[cfg(feature = "federation")]
    Federation(Box<FederationArgs>),
    /// Manage the database-backed mintd configuration.
    Config(ConfigArgs),
    /// Initialize or inspect the mint Iroh endpoint identity.
    #[cfg(feature = "iroh")]
    Iroh(IrohArgs),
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
    fn command_definition_is_consistent() {
        use clap::CommandFactory;

        CLIArgs::command().debug_assert();
    }

    #[test]
    fn config_flag_is_global_and_rejected_outside_setup() {
        for argv in [
            vec!["cdk-mintd", "--config", "legacy.toml"],
            vec!["cdk-mintd", "-c", "legacy.toml"],
            vec![
                "cdk-mintd",
                "config",
                "apply",
                "--file",
                "mint.toml",
                "-c",
                "legacy.toml",
            ],
            vec!["cdk-mintd", "config", "show", "--config", "legacy.toml"],
        ] {
            let args = CLIArgs::try_parse_from(&argv)
                .unwrap_or_else(|error| panic!("{argv:?} should parse: {error}"));
            assert_eq!(
                args.config.as_deref(),
                Some(std::path::Path::new("legacy.toml"))
            );
            assert!(args.has_obsolete_config(), "{argv:?}");
            assert_eq!(args.command_config(), None);
        }
        let args = CLIArgs::try_parse_from(["cdk-mintd", "config", "show"]).expect("parses");
        assert!(!args.has_obsolete_config());
    }

    #[cfg(feature = "federation")]
    #[test]
    fn setup_commands_read_the_global_config_flag() {
        for argv in [
            vec![
                "cdk-mintd",
                "federation",
                "setup",
                "propose",
                "--config",
                "setup.json",
            ],
            vec![
                "cdk-mintd",
                "federation",
                "setup",
                "activate",
                "-c",
                "setup.json",
            ],
            vec![
                "cdk-mintd",
                "--config",
                "setup.json",
                "federation",
                "setup",
                "status",
            ],
        ] {
            let args = CLIArgs::try_parse_from(&argv)
                .unwrap_or_else(|error| panic!("{argv:?} should parse: {error}"));
            assert_eq!(
                args.command_config(),
                Some(std::path::Path::new("setup.json")),
                "{argv:?}"
            );
            assert!(!args.has_obsolete_config(), "{argv:?}");
        }
    }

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

    #[test]
    fn no_subcommand_still_parses_daemon_startup() {
        let args = CLIArgs::try_parse_from(["cdk-mintd"]).expect("daemon arguments should parse");
        assert!(args.command.is_none());
    }
}

#[cfg(feature = "iroh")]
#[derive(Debug, Args)]
pub struct IrohArgs {
    #[command(subcommand)]
    pub command: IrohCommand,
}

#[cfg(feature = "iroh")]
#[derive(Debug, Subcommand)]
pub enum IrohCommand {
    /// Create or load the protected endpoint key and print its stable public URL.
    Init(IrohInitArgs),
    /// Export a current standard endpoint ticket for a protected identity.
    Ticket(IrohTicketArgs),
}

#[cfg(feature = "iroh")]
#[derive(Debug, Clone, Args)]
pub struct IrohInitArgs {
    /// Protected endpoint-key path; defaults below the mint work directory.
    #[arg(long)]
    pub secret_key_file: Option<PathBuf>,
}

#[cfg(feature = "iroh")]
#[derive(Debug, Clone, Args)]
pub struct IrohTicketArgs {
    /// Protected endpoint-key path; defaults below the mint work directory.
    #[arg(long)]
    pub secret_key_file: Option<PathBuf>,
    /// Direct UDP address to include in the exported endpoint ticket.
    #[arg(long)]
    pub bind_addr: std::net::SocketAddr,
}

#[cfg(feature = "federation")]
pub use crate::federation::cli::*;

#[cfg(all(test, feature = "iroh"))]
mod iroh_tests {
    use super::*;

    #[test]
    fn parses_iroh_identity_initialization_without_secret_material_in_argv() {
        let args =
            CLIArgs::try_parse_from(["cdk-mintd", "--work-dir", "mint-state", "iroh", "init"])
                .expect("Iroh init command parses");
        let Some(Commands::Iroh(iroh)) = args.command else {
            panic!("expected Iroh command");
        };
        assert!(matches!(
            iroh.command,
            IrohCommand::Init(IrohInitArgs {
                secret_key_file: None
            })
        ));
    }

    #[test]
    fn parses_current_iroh_endpoint_ticket_export() {
        let args = CLIArgs::try_parse_from([
            "cdk-mintd",
            "--work-dir",
            "mint-state",
            "iroh",
            "ticket",
            "--bind-addr",
            "127.0.0.1:8092",
        ])
        .expect("Iroh ticket command parses");
        let Some(Commands::Iroh(iroh)) = args.command else {
            panic!("expected Iroh command");
        };
        assert!(matches!(
            iroh.command,
            IrohCommand::Ticket(IrohTicketArgs {
                secret_key_file: None,
                bind_addr,
            }) if bind_addr == "127.0.0.1:8092".parse().expect("test bind address")
        ));
    }
}
