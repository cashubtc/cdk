//! Replication environment variables

use crate::config::Replication;

pub const ENV_REPLICATION_ENABLED: &str = "CDK_MINTD_REPLICATION_ENABLED";

impl Replication {
    pub fn from_env(mut self) -> Self {
        // A malformed value turns replication off rather than keeping a
        // configured `true`, like the other opt-in switches.
        if let Some(enabled) = super::bool_override(ENV_REPLICATION_ENABLED) {
            self.enabled = enabled;
        }
        self
    }
}
