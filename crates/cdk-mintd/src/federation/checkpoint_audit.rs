//! Authenticated checkpoint-audit operator command.

use anyhow::{bail, Result};
use cdk_common::federation::{
    FederationCheckpointAuditRequest, FederationCheckpointAuditResponse, FederationRestMessageKind,
    FEDERATION_REST_API_VERSION,
};

use super::operator::{load_configs, target_member, FederationOperatorClient};
use crate::cli::{CLIArgs, FederationCheckpointAuditArgs};

pub(crate) async fn run_checkpoint_audit_command(
    cli_args: &CLIArgs,
    args: &FederationCheckpointAuditArgs,
) -> Result<()> {
    let (public_config, private_config) =
        load_configs(cli_args, &args.configs, "federation checkpoint audit").await?;
    let member = target_member(&public_config, &private_config, Some(args.member))?;
    let transport = super::operator_transport(cli_args).await?;
    let client = FederationOperatorClient::new(&transport, &public_config, &private_config);
    let response: FederationCheckpointAuditResponse = client
        .post_signed(
            &member,
            FederationRestMessageKind::CheckpointAudit,
            &["federation", "v1", "checkpoints", "audit"],
            FederationCheckpointAuditRequest::new(),
        )
        .await?;
    if response.version != FEDERATION_REST_API_VERSION
        || response.federation_id != public_config.federation_id
        || response.member_id != member.member_id
    {
        bail!(
            "federation member {} returned a mismatched checkpoint audit response",
            member.member_id
        );
    }

    println!(
        "member {}: checkpoint={} journal_next_index={} finalized_next_item_index={} materialized_state_digest={} audit=matched",
        response.member_id,
        response.checkpoint.checkpoint_id,
        response.checkpoint.frontier.journal.next_index,
        response.checkpoint.frontier.finalized.next_item_index,
        response.materialized_state_digest,
    );
    Ok(())
}
