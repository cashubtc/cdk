//! Authenticated operator commands for the federated on-chain wallet.

use std::str::FromStr;

use anyhow::{bail, Context, Result};
use cdk_common::federation::{
    FederationAcceptedTransactionState, FederationRestMessageKind, FederationTransactionProposalId,
    FederationWalletRebroadcastResponse, FederationWalletTransactionRequest,
    FederationWalletTransactionStatus, MemberId,
};

use super::operator::{load_configs, target_member, FederationOperatorClient};
use crate::cli::{CLIArgs, FederationWalletRebroadcastArgs, FederationWalletTransactionArgs};

pub(crate) async fn run_transaction_status_command(
    cli_args: &CLIArgs,
    args: &FederationWalletTransactionArgs,
) -> Result<()> {
    let (public_config, private_config) = load_configs(
        cli_args,
        &args.target.configs,
        "federation transaction-status",
    )
    .await?;
    let member = target_member(&public_config, &private_config, args.target.member)?;
    let proposal_id = parse_proposal_id(&args.proposal_id)?;
    let transport = super::operator_transport(cli_args).await?;
    let client = FederationOperatorClient::new(&transport, &public_config, &private_config);
    let status: FederationWalletTransactionStatus = client
        .post_signed(
            &member,
            FederationRestMessageKind::WalletTransactionStatus,
            &["federation", "v1", "wallet", "transactions", "status"],
            FederationWalletTransactionRequest::new(proposal_id),
        )
        .await?;
    println!("{}", transaction_status_line(member.member_id, &status));
    Ok(())
}

pub(crate) async fn run_rebroadcast_command(
    cli_args: &CLIArgs,
    args: &FederationWalletRebroadcastArgs,
) -> Result<()> {
    ensure_rebroadcast_acknowledged(args.acknowledge_exact_byte_retry)?;
    let (public_config, private_config) =
        load_configs(cli_args, &args.target.configs, "federation rebroadcast").await?;
    let member = target_member(&public_config, &private_config, args.target.member)?;
    let proposal_id = parse_proposal_id(&args.proposal_id)?;
    let transport = super::operator_transport(cli_args).await?;
    let client = FederationOperatorClient::new(&transport, &public_config, &private_config);
    let response: FederationWalletRebroadcastResponse = client
        .post_signed(
            &member,
            FederationRestMessageKind::WalletRebroadcast,
            &["federation", "v1", "wallet", "transactions", "rebroadcast"],
            FederationWalletTransactionRequest::new(proposal_id),
        )
        .await?;
    println!(
        "member {}: exact_byte_retry_advanced={} {}",
        member.member_id,
        response.advanced,
        transaction_status_line(member.member_id, &response.status)
    );
    Ok(())
}

fn parse_proposal_id(value: &str) -> Result<FederationTransactionProposalId> {
    FederationTransactionProposalId::from_str(value)
        .with_context(|| format!("invalid transaction proposal id {value}"))
}

fn ensure_rebroadcast_acknowledged(acknowledged: bool) -> Result<()> {
    if !acknowledged {
        bail!("rebroadcast requires --acknowledge-exact-byte-retry");
    }
    Ok(())
}

fn transaction_status_line(member: MemberId, status: &FederationWalletTransactionStatus) -> String {
    format!(
        "member {} transaction {}: phase={} state={} root_epoch={} application_epoch={} signed={} broadcast_authorized={} broadcast_observations={} successful_broadcast_observations={} confirmation_observations={}",
        member,
        status.proposal_id,
        status.phase,
        transaction_state_name(status.state),
        status.root_key_epoch,
        status.application_key_epoch,
        status.signed,
        status.broadcast_authorized,
        status.broadcast_observations,
        status.successful_broadcast_observations,
        status.confirmation_observations
    )
}

fn transaction_state_name(state: FederationAcceptedTransactionState) -> &'static str {
    match state {
        FederationAcceptedTransactionState::Accepted => "accepted",
        FederationAcceptedTransactionState::Signed => "signed",
        FederationAcceptedTransactionState::BroadcastPending => "broadcast_pending",
        FederationAcceptedTransactionState::Broadcast => "broadcast",
        FederationAcceptedTransactionState::Confirmed => "confirmed",
        FederationAcceptedTransactionState::Abandoned => "abandoned",
        FederationAcceptedTransactionState::Replaced { .. } => "replaced",
    }
}

#[cfg(test)]
mod tests {
    use super::ensure_rebroadcast_acknowledged;

    #[test]
    fn destructive_adjacent_commands_require_explicit_acknowledgements() {
        assert!(ensure_rebroadcast_acknowledged(false).is_err());
        assert!(ensure_rebroadcast_acknowledged(true).is_ok());
    }
}
