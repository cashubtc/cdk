//! Shared authentication, config loading, and signed-POST client for federation operator commands.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use cdk_common::database::DynMintDatabase;
use cdk_common::federation::{
    FederationConfig, FederationRestMessageKind, FederationSignedRequest, MemberConfigPrivate,
    MemberConfigPublic, MemberId,
};
use cdk_http_client::Transport;
use serde::de::DeserializeOwned;
use serde::Serialize;

use super::cli::FederationConfigArgs;
use super::configuration::{
    federation_config_paths, read_federation_json, validate_private_federation_config_file,
};
use crate::cli::CLIArgs;

/// Authenticated client for signed operator POST requests against federation members.
pub(crate) struct FederationOperatorClient<'a, T> {
    transport: &'a T,
    public_config: &'a FederationConfig,
    private_config: &'a MemberConfigPrivate,
}

impl<'a, T> FederationOperatorClient<'a, T>
where
    T: Transport,
{
    pub(crate) fn new(
        transport: &'a T,
        public_config: &'a FederationConfig,
        private_config: &'a MemberConfigPrivate,
    ) -> Self {
        Self {
            transport,
            public_config,
            private_config,
        }
    }

    pub(crate) async fn post_signed<Req, Resp>(
        &self,
        member: &MemberConfigPublic,
        kind: FederationRestMessageKind,
        path_segments: &[&str],
        payload: Req,
    ) -> Result<Resp>
    where
        Req: Serialize + Send + Sync,
        Resp: DeserializeOwned,
    {
        let request = FederationSignedRequest::new_signed(
            self.public_config.federation_id,
            member.member_id,
            operator_sequence()?,
            kind,
            payload,
            self.private_config,
        )?;
        let url = member.federation_api_url.join_paths(path_segments)?;
        Ok(self
            .transport
            .http_post(url, None, &request)
            .await?
            .json_or_status_error()?)
    }
}

pub(crate) async fn load_configs(
    cli_args: &CLIArgs,
    configs: &FederationConfigArgs,
    action: &str,
) -> Result<(FederationConfig, MemberConfigPrivate)> {
    load_configs_inner(cli_args, configs, action, false).await
}

pub(crate) async fn load_configs_with_private_file_check(
    cli_args: &CLIArgs,
    configs: &FederationConfigArgs,
    action: &str,
) -> Result<(FederationConfig, MemberConfigPrivate)> {
    load_configs_inner(cli_args, configs, action, true).await
}

async fn load_configs_inner(
    cli_args: &CLIArgs,
    configs: &FederationConfigArgs,
    action: &str,
    check_private_file: bool,
) -> Result<(FederationConfig, MemberConfigPrivate)> {
    let (public_path, private_path) = federation_config_paths(
        cli_args,
        &configs.public_config,
        &configs.private_config,
        action,
    )
    .await?;
    if check_private_file {
        validate_private_federation_config_file(&private_path)?;
    }
    let public: FederationConfig = read_federation_json(&public_path, "public federation config")?;
    let private: MemberConfigPrivate =
        read_federation_json(&private_path, "private federation config")?;
    private
        .validate_against_public(&public)
        .context("private federation config does not match public federation config")?;
    Ok((public, private))
}

pub(crate) fn target_member(
    public: &FederationConfig,
    private: &MemberConfigPrivate,
    requested: Option<u16>,
) -> Result<MemberConfigPublic> {
    let member_id = match requested {
        Some(member_id) => MemberId::new(member_id)?,
        None => private.member_id,
    };
    public
        .member(member_id)
        .cloned()
        .with_context(|| format!("federation public config has no member {member_id}"))
}

pub(crate) async fn open_configured_mint_database(
    cli_args: &CLIArgs,
    settings: &crate::config::Settings,
    work_dir: &Path,
    context: &'static str,
) -> Result<DynMintDatabase> {
    #[cfg(feature = "sqlcipher")]
    let password = cli_args.password.clone();
    #[cfg(not(feature = "sqlcipher"))]
    let password = {
        let _ = cli_args;
        None
    };
    let crate::MintDatabases { localstore, .. } =
        crate::setup_database(settings, work_dir, password)
            .await
            .context(context)?;
    Ok(localstore)
}

/// Use the peer protocol's nanosecond sequence scale with process-wide uniqueness.
pub(crate) fn operator_sequence() -> Result<u64> {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos())?;
    let mut last = LAST.load(Ordering::Relaxed);
    loop {
        let next = now.max(last.checked_add(1).context("operator sequence exhausted")?);
        match LAST.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Ok(next),
            Err(observed) => last = observed,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn concurrent_commands_have_distinct_nanosecond_sequences() {
        let sequences = std::thread::scope(|scope| {
            let tasks: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        (0..128)
                            .map(|_| operator_sequence().expect("sequence"))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            tasks
                .into_iter()
                .flat_map(|task| task.join().expect("command"))
                .collect::<BTreeSet<_>>()
        });
        assert_eq!(sequences.len(), 8 * 128);
        assert!(sequences.first().copied().expect("sequence") > 1_000_000_000_000_000_000);
    }
}
