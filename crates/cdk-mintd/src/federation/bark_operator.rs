//! Authenticated, redacted operator commands for federated Bark.

use anyhow::{bail, Context, Result};
use cdk_common::federation::{FederationRestMessageKind, FEDERATION_REST_API_VERSION};
use cdk_federation_bark::{
    FederationBarkActionId, FederationBarkReconcileRequest, FederationBarkReconcileResponse,
    FederationBarkRecoveryAddressRequest, FederationBarkRecoveryAddressResponse,
    FederationBarkRetryRequest, FederationBarkRetryResponse,
};

use super::operator::{load_configs, target_member, FederationOperatorClient};
use crate::cli::{
    CLIArgs, FederationBarkReconcileArgs, FederationBarkRecoveryAddressArgs,
    FederationBarkRetryArgs,
};

pub(crate) async fn run_reconcile_command(
    cli_args: &CLIArgs,
    args: &FederationBarkReconcileArgs,
) -> Result<()> {
    let (public, private) =
        load_configs(cli_args, &args.target.configs, "federation bark-reconcile").await?;
    let member = target_member(&public, &private, args.target.member)?;
    let transport = super::operator_transport(cli_args).await?;
    let client = FederationOperatorClient::new(&transport, &public, &private);
    let response: FederationBarkReconcileResponse = client
        .post_signed(
            &member,
            FederationRestMessageKind::ApplicationReconcile,
            &["federation", "v1", "bark", "reconcile"],
            FederationBarkReconcileRequest::default(),
        )
        .await?;
    if response.version != FEDERATION_REST_API_VERSION {
        bail!("member returned an unsupported Bark reconcile response version");
    }
    println!(
        "member {} Bark reconcile: accepted_frontier={} local_frontier={}->{} readiness={} degraded_reason={}",
        member.member_id,
        response.accepted_frontier,
        response.local_frontier_before,
        response.local_frontier_after,
        response.readiness,
        response.degraded_reason.as_deref().unwrap_or("none"),
    );
    Ok(())
}

pub(crate) async fn run_retry_command(
    cli_args: &CLIArgs,
    args: &FederationBarkRetryArgs,
) -> Result<()> {
    if !args.acknowledge_bark_side_effects {
        bail!("Bark retry requires --acknowledge-bark-side-effects");
    }
    let action_id = FederationBarkActionId::from_hex(&args.action_id)
        .context("invalid federated Bark action id")?;
    let (public, private) =
        load_configs(cli_args, &args.target.configs, "federation bark-retry").await?;
    let member = target_member(&public, &private, args.target.member)?;
    let transport = super::operator_transport(cli_args).await?;
    let client = FederationOperatorClient::new(&transport, &public, &private);
    let response: FederationBarkRetryResponse = client
        .post_signed(
            &member,
            FederationRestMessageKind::ApplicationActionRetry,
            &["federation", "v1", "bark", "actions", "retry"],
            FederationBarkRetryRequest::new(action_id, true),
        )
        .await?;
    if response.version != FEDERATION_REST_API_VERSION || response.action_id != action_id {
        bail!("member returned a mismatched Bark retry response");
    }
    println!(
        "member {} Bark action {} retry: phase={}->{} advanced={}",
        member.member_id,
        response.action_id,
        response.phase_before.as_str(),
        response.phase_after.as_str(),
        response.advanced,
    );
    Ok(())
}

pub(crate) async fn run_recovery_address_command(
    cli_args: &CLIArgs,
    args: &FederationBarkRecoveryAddressArgs,
) -> Result<()> {
    let payload = FederationBarkRecoveryAddressRequest::new(args.reserve_id.clone());
    payload.validate()?;
    let (public, private) = load_configs(
        cli_args,
        &args.target.configs,
        "federation bark-recovery-address",
    )
    .await?;
    let member = target_member(&public, &private, args.target.member)?;
    let transport = super::operator_transport(cli_args).await?;
    let client = FederationOperatorClient::new(&transport, &public, &private);
    let response: FederationBarkRecoveryAddressResponse = client
        .post_signed(
            &member,
            FederationRestMessageKind::ApplicationWalletAddress,
            &["federation", "v1", "bark", "recovery", "address"],
            payload,
        )
        .await?;
    if response.version != FEDERATION_REST_API_VERSION || response.reserve_id != args.reserve_id {
        bail!("member returned a mismatched Bark recovery address response");
    }
    println!(
        "member {} Bark recovery reserve {}: address={} application={} key_epoch={} derivation_index={}",
        member.member_id,
        response.reserve_id,
        response.address,
        response.application_id,
        response.application_key_epoch,
        response.derivation_index,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_request_requires_explicit_acknowledgement() {
        let action = FederationBarkActionId::from_bytes([7; 32]).expect("action id");
        assert!(FederationBarkRetryRequest::new(action, false)
            .validate()
            .is_err());
        assert!(FederationBarkRetryRequest::new(action, true)
            .validate()
            .is_ok());
    }
}
