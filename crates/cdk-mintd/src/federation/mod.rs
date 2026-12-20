//! Federation subsystem for `cdk-mintd`: CLI, configuration, operator commands,
//! setup ceremonies, and daemon startup wiring.

pub(crate) mod backup;
#[cfg(feature = "federation-bark")]
pub(crate) mod bark_operator;
#[cfg(feature = "federation-bdk")]
pub(crate) mod bdk_backend;
pub(crate) mod checkpoint_audit;
pub(crate) mod cli;
pub(crate) mod config;
pub(crate) mod configuration;
pub(crate) mod digest_compare;
pub(crate) mod dkg_status;
pub(crate) mod files;
pub(crate) mod inspect;
pub(crate) mod operator;
pub(crate) mod payment_observations;
pub(crate) mod reset;
pub(crate) mod setup_command;
#[cfg(any(test, feature = "federation-test-utils"))]
pub(crate) mod setup_fixture;
#[cfg(all(feature = "federation-test-utils", feature = "sqlite"))]
pub(crate) mod smoke;
#[cfg(test)]
mod startup_tests;
pub(crate) mod status;
#[cfg(feature = "federation-bdk")]
pub(crate) mod wallet_operator;

#[cfg(feature = "iroh")]
use std::path::PathBuf;

use anyhow::Result;
#[cfg(feature = "iroh")]
use cdk_federation::federation_transport_with_iroh_node;
use cdk_federation::{default_federation_transport, FederationTransport};

use crate::cli::{CLIArgs, FederationCommand};
#[cfg(feature = "iroh")]
use crate::{config as mint_config, iroh_runtime};

/// Federation-specific database handles carried alongside the standalone mint database.
pub(crate) struct FederationDatabases {
    #[cfg(feature = "federation-bark")]
    bark_store: cdk_federation_bark::DynFederationBarkStore,
}

impl FederationDatabases {
    #[cfg(feature = "federation-bark")]
    pub(crate) fn from_db<DB>(db: &std::sync::Arc<DB>) -> Self
    where
        DB: cdk_federation_bark::FederationBarkStore + Send + Sync + 'static,
    {
        Self {
            bark_store: db.clone(),
        }
    }

    #[cfg(not(feature = "federation-bark"))]
    pub(crate) fn from_db<DB>(_db: &std::sync::Arc<DB>) -> Self {
        Self {}
    }

    pub(crate) fn apply_to_builder(
        self,
        mint_builder: cdk::mint::MintBuilder,
    ) -> cdk::mint::MintBuilder {
        #[cfg(feature = "federation-bark")]
        {
            mint_builder.with_federation_bark_store(self.bark_store)
        }
        #[cfg(not(feature = "federation-bark"))]
        {
            mint_builder
        }
    }
}

pub(crate) async fn run_command(args: &CLIArgs, command: &FederationCommand) -> Result<()> {
    match command {
        FederationCommand::AuditCheckpoint(audit) => {
            checkpoint_audit::run_checkpoint_audit_command(args, audit).await?;
        }
        FederationCommand::BackupManifest(backup) => {
            backup::run_backup_manifest_command(args, backup).await?;
        }
        FederationCommand::CompareDigests(compare) => {
            digest_compare::run_compare_digests_command(args, compare).await?;
        }
        FederationCommand::DkgStatus(status) => {
            dkg_status::run_dkg_status_command(args, status).await?;
        }
        FederationCommand::Inspect(inspect) => {
            inspect::run_inspect_command(args, inspect).await?;
        }
        FederationCommand::Setup(setup) => {
            setup_command::run_setup_command(args, setup).await?;
        }
        #[cfg(feature = "fakewallet")]
        FederationCommand::FakeInvoice(fake_invoice) => {
            run_fake_invoice_command(fake_invoice)?;
        }
        FederationCommand::PaymentObservations(observations) => {
            payment_observations::run_payment_observations_command(args, observations).await?;
        }
        #[cfg(feature = "federation-test-utils")]
        FederationCommand::TestTrustedDealer(dealer) => {
            setup_fixture::run_trusted_dealer_command(dealer)?;
        }
        #[cfg(all(feature = "federation-test-utils", feature = "sqlite"))]
        FederationCommand::SmokeOperations(smoke) => {
            let transport = operator_transport(args).await?;
            smoke::run_smoke_operations_command(smoke, transport).await?;
        }
        FederationCommand::ResetMember(reset) => {
            reset::run_reset_member_command(args, reset).await?;
        }
        FederationCommand::Status(status) => {
            status::run_status_command(args, status).await?;
        }
        #[cfg(feature = "federation-bdk")]
        FederationCommand::WalletStatus(status) => {
            status::run_status_command(args, status).await?;
        }
        #[cfg(feature = "federation-bdk")]
        FederationCommand::TransactionStatus(transaction) => {
            wallet_operator::run_transaction_status_command(args, transaction).await?;
        }
        #[cfg(feature = "federation-bdk")]
        FederationCommand::Rebroadcast(rebroadcast) => {
            wallet_operator::run_rebroadcast_command(args, rebroadcast).await?;
        }
        #[cfg(feature = "federation-bark")]
        FederationCommand::BarkReconcile(reconcile) => {
            bark_operator::run_reconcile_command(args, reconcile).await?;
        }
        #[cfg(feature = "federation-bark")]
        FederationCommand::BarkRecoveryAddress(address) => {
            bark_operator::run_recovery_address_command(args, address).await?;
        }
        #[cfg(feature = "federation-bark")]
        FederationCommand::BarkRetry(retry) => {
            bark_operator::run_retry_command(args, retry).await?;
        }
    }
    Ok(())
}

pub(crate) async fn operator_transport(args: &CLIArgs) -> Result<FederationTransport> {
    #[cfg(feature = "iroh")]
    {
        let (work_dir, settings) = transport_settings(args).await?;
        let endpoint_id = iroh_runtime::protected_endpoint_id(&settings, &work_dir)?;
        let federation = configuration::FederationStartup::load(&settings)?;
        iroh_runtime::validate_federation_roster_endpoint(
            &settings,
            federation.as_ref().map(|federation| &federation.runtime),
            endpoint_id,
        )?;
        return client_transport(&settings).await;
    }
    #[cfg(not(feature = "iroh"))]
    {
        let _ = args;
        Ok(default_federation_transport())
    }
}

#[cfg(feature = "sqlite")]
pub(crate) async fn setup_transport(args: &CLIArgs) -> Result<FederationTransport> {
    #[cfg(feature = "iroh")]
    {
        let (_, settings) = transport_settings(args).await?;
        return client_transport(&settings).await;
    }
    #[cfg(not(feature = "iroh"))]
    {
        let _ = args;
        Ok(default_federation_transport())
    }
}

#[cfg(feature = "sqlite")]
pub(crate) async fn setup_server_transport(args: &CLIArgs) -> Result<(FederationTransport, bool)> {
    #[cfg(feature = "iroh")]
    {
        let (work_dir, settings) = transport_settings(args).await?;
        let runtime = iroh_runtime::initialize(&settings, &work_dir).await?;
        let transport = match runtime {
            Some(runtime) => federation_transport_with_iroh_node(runtime.node),
            None => default_federation_transport(),
        };
        Ok((transport, settings.info.http_enabled))
    }
    #[cfg(not(feature = "iroh"))]
    {
        let _ = args;
        Ok((default_federation_transport(), true))
    }
}

#[cfg(feature = "iroh")]
async fn transport_settings(args: &CLIArgs) -> Result<(PathBuf, mint_config::Settings)> {
    let work_dir = crate::get_work_directory(args).await?;
    let settings = crate::load_stored_settings(&work_dir, args).await?;
    Ok((work_dir, settings))
}

#[cfg(feature = "iroh")]
async fn client_transport(settings: &mint_config::Settings) -> Result<FederationTransport> {
    Ok(match iroh_runtime::initialize_client(settings).await? {
        Some(node) => federation_transport_with_iroh_node(node),
        None => default_federation_transport(),
    })
}

#[cfg(feature = "fakewallet")]
fn run_fake_invoice_command(args: &cli::FederationFakeInvoiceArgs) -> Result<()> {
    let state = match args.state {
        cli::FederationFakeInvoiceStateArg::Paid => cdk::nuts::MeltQuoteState::Paid,
        cli::FederationFakeInvoiceStateArg::Pending => cdk::nuts::MeltQuoteState::Pending,
        cli::FederationFakeInvoiceStateArg::Unpaid => cdk::nuts::MeltQuoteState::Unpaid,
        cli::FederationFakeInvoiceStateArg::Failed => cdk::nuts::MeltQuoteState::Failed,
        cli::FederationFakeInvoiceStateArg::Unknown => cdk::nuts::MeltQuoteState::Unknown,
    };

    let description =
        if state == cdk::nuts::MeltQuoteState::Paid && !args.pay_error && !args.check_error {
            args.description.clone()
        } else {
            serde_json::to_string(&cdk_fake_wallet::FakeInvoiceDescription {
                pay_invoice_state: state,
                check_payment_state: state,
                pay_err: args.pay_error,
                check_err: args.check_error,
            })?
        };

    println!(
        "{}",
        cdk_fake_wallet::create_fake_invoice(args.amount_msat, description)
    );

    Ok(())
}
