//! Transaction and endpoint limits environment variables

use std::env;
use std::str::FromStr;

use crate::config::Limits;

pub const ENV_MAX_INPUTS: &str = "CDK_MINTD_MAX_INPUTS";
pub const ENV_MAX_OUTPUTS: &str = "CDK_MINTD_MAX_OUTPUTS";
pub const ENV_WS_MAX_CONNECTIONS: &str = "CDK_MINTD_WS_MAX_CONNECTIONS";
pub const ENV_WS_MAX_SUBSCRIPTIONS_PER_CONNECTION: &str =
    "CDK_MINTD_WS_MAX_SUBSCRIPTIONS_PER_CONNECTION";
pub const ENV_WS_MAX_FILTERS_PER_SUBSCRIPTION: &str = "CDK_MINTD_WS_MAX_FILTERS_PER_SUBSCRIPTION";

/// Keeps the configured value when an override cannot be parsed, so a typo does
/// not quietly reset a ceiling to something nobody chose.
fn override_from_env<T>(key: &str, target: &mut T)
where
    T: FromStr,
{
    if let Ok(raw) = env::var(key) {
        match raw.parse::<T>() {
            Ok(value) => *target = value,
            Err(_) => tracing::warn!("Ignoring {key}: {raw:?} is not a valid value"),
        }
    }
}

impl Limits {
    /// Override limits with environment variables if set
    pub fn from_env(&self) -> Self {
        let mut limits = self.clone();

        override_from_env(ENV_MAX_INPUTS, &mut limits.max_inputs);
        override_from_env(ENV_MAX_OUTPUTS, &mut limits.max_outputs);
        override_from_env(ENV_WS_MAX_CONNECTIONS, &mut limits.ws_max_connections);
        override_from_env(
            ENV_WS_MAX_SUBSCRIPTIONS_PER_CONNECTION,
            &mut limits.ws_max_subscriptions_per_connection,
        );
        override_from_env(
            ENV_WS_MAX_FILTERS_PER_SUBSCRIPTION,
            &mut limits.ws_max_filters_per_subscription,
        );

        limits
    }
}
