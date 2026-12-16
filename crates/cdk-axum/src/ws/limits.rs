//! Ceilings applied to the public WebSocket endpoint.

use std::fmt;
use std::sync::Arc;

use thiserror::Error;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Operator-tunable ceilings for the public `/v1/ws` endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WsLimits {
    /// Maximum concurrent WebSocket connections across the whole process.
    pub max_connections: usize,
    /// Maximum concurrent subscriptions on one connection.
    pub max_subscriptions_per_connection: usize,
    /// Maximum filters accepted in a single subscription request.
    pub max_filters_per_subscription: usize,
}

impl WsLimits {
    /// Concurrent connections allowed when none is configured.
    ///
    /// Each connection holds a file descriptor for as long as it is open, so a
    /// process serving this many needs an open-file limit above it.
    pub const DEFAULT_MAX_CONNECTIONS: usize = 4096;

    /// Subscriptions per connection allowed when none is configured.
    ///
    /// A wallet sends one subscription per quote or proof it is watching, so
    /// this has to cover everything one wallet has in flight at once.
    pub const DEFAULT_MAX_SUBSCRIPTIONS_PER_CONNECTION: usize = 100;

    /// Filters per subscription allowed when none is configured.
    pub const DEFAULT_MAX_FILTERS_PER_SUBSCRIPTION: usize = 1000;

    /// Rejects limits the endpoint could not serve.
    ///
    /// Checked before a router is built rather than when traffic arrives,
    /// because a zero refuses every connection or every subscription for the
    /// life of the process, and a connection budget the semaphore cannot hold
    /// panics instead of failing.
    pub fn validate(&self) -> Result<(), WsLimitsError> {
        for (field, value) in [
            (WsLimitsField::MaxConnections, self.max_connections),
            (
                WsLimitsField::MaxSubscriptionsPerConnection,
                self.max_subscriptions_per_connection,
            ),
            (
                WsLimitsField::MaxFiltersPerSubscription,
                self.max_filters_per_subscription,
            ),
        ] {
            if value == 0 {
                return Err(WsLimitsError::Zero { field });
            }
        }

        if self.max_connections > Semaphore::MAX_PERMITS {
            return Err(WsLimitsError::TooManyConnections {
                maximum: Semaphore::MAX_PERMITS,
            });
        }

        Ok(())
    }
}

impl Default for WsLimits {
    fn default() -> Self {
        Self {
            max_connections: Self::DEFAULT_MAX_CONNECTIONS,
            max_subscriptions_per_connection: Self::DEFAULT_MAX_SUBSCRIPTIONS_PER_CONNECTION,
            max_filters_per_subscription: Self::DEFAULT_MAX_FILTERS_PER_SUBSCRIPTION,
        }
    }
}

/// A [`WsLimits`] field an invalid configuration can be blamed on, so a caller
/// that exposes these limits under its own names can report the failure in its
/// own vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsLimitsField {
    /// [`WsLimits::max_connections`].
    MaxConnections,
    /// [`WsLimits::max_subscriptions_per_connection`].
    MaxSubscriptionsPerConnection,
    /// [`WsLimits::max_filters_per_subscription`].
    MaxFiltersPerSubscription,
}

impl fmt::Display for WsLimitsField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::MaxConnections => "max_connections",
            Self::MaxSubscriptionsPerConnection => "max_subscriptions_per_connection",
            Self::MaxFiltersPerSubscription => "max_filters_per_subscription",
        };
        f.write_str(name)
    }
}

/// Why a [`WsLimits`] set cannot be served.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum WsLimitsError {
    /// A limit that has to leave at least one request possible was zero.
    #[error("{field} must be greater than zero")]
    Zero {
        /// The limit that was zero.
        field: WsLimitsField,
    },
    /// More connections than the semaphore backing the budget accepts.
    #[error("max_connections must not exceed {maximum}")]
    TooManyConnections {
        /// Largest budget the connection semaphore accepts.
        maximum: usize,
    },
}

impl WsLimitsError {
    /// The field an operator has to change, so a caller can name it in its own
    /// configuration vocabulary without matching on every variant.
    pub const fn field(self) -> WsLimitsField {
        match self {
            Self::Zero { field } => field,
            Self::TooManyConnections { .. } => WsLimitsField::MaxConnections,
        }
    }
}

/// Tracks how much of the connection budget is in use.
#[derive(Debug)]
pub(crate) struct WsConnectionLimiter {
    limits: WsLimits,
    global: Arc<Semaphore>,
}

impl WsConnectionLimiter {
    pub(crate) fn new(limits: WsLimits) -> Self {
        Self {
            global: Arc::new(Semaphore::new(limits.max_connections)),
            limits,
        }
    }

    pub(crate) fn limits(&self) -> &WsLimits {
        &self.limits
    }

    /// Claim a connection slot, or `None` when the process-wide budget is fully
    /// in use.
    pub(crate) fn try_acquire(&self) -> Option<WsConnectionGuard> {
        self.global
            .clone()
            .try_acquire_owned()
            .ok()
            .map(|permit| WsConnectionGuard { _permit: permit })
    }
}

/// Holds a connection's slot for the lifetime of the socket.
///
/// Releasing on drop rather than at the end of the read loop covers abrupt
/// disconnects and panics, which is when the slot would otherwise leak.
#[derive(Debug)]
pub(crate) struct WsConnectionGuard {
    _permit: OwnedSemaphorePermit,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limiter(max_connections: usize) -> WsConnectionLimiter {
        WsConnectionLimiter::new(WsLimits {
            max_connections,
            ..WsLimits::default()
        })
    }

    #[test]
    fn the_connection_budget_is_enforced() {
        let limiter = limiter(2);

        let _first = limiter.try_acquire().expect("first connection");
        let _second = limiter.try_acquire().expect("second connection");

        assert!(limiter.try_acquire().is_none());
    }

    #[test]
    fn dropping_a_guard_releases_the_slot() {
        let limiter = limiter(1);

        let guard = limiter.try_acquire().expect("first connection");
        assert!(limiter.try_acquire().is_none());

        drop(guard);

        limiter.try_acquire().expect("slot is available again");
    }

    #[test]
    fn the_shipped_defaults_validate() {
        WsLimits::default()
            .validate()
            .expect("defaults are servable");
    }

    #[test]
    fn the_defaults_keep_the_values_of_the_old_constants() {
        assert_eq!(
            WsLimits::default(),
            WsLimits {
                max_connections: 4096,
                max_subscriptions_per_connection: 100,
                max_filters_per_subscription: 1000,
            }
        );
    }

    #[test]
    fn a_limit_that_refuses_every_request_is_rejected() {
        for (limits, field) in [
            (
                WsLimits {
                    max_connections: 0,
                    ..WsLimits::default()
                },
                WsLimitsField::MaxConnections,
            ),
            (
                WsLimits {
                    max_subscriptions_per_connection: 0,
                    ..WsLimits::default()
                },
                WsLimitsField::MaxSubscriptionsPerConnection,
            ),
            (
                WsLimits {
                    max_filters_per_subscription: 0,
                    ..WsLimits::default()
                },
                WsLimitsField::MaxFiltersPerSubscription,
            ),
        ] {
            let err = limits.validate().expect_err("zero is not servable");
            assert_eq!(err, WsLimitsError::Zero { field });
            assert_eq!(err.field(), field);
        }
    }

    #[test]
    fn a_connection_budget_the_semaphore_cannot_hold_is_rejected() {
        let limits = WsLimits {
            max_connections: Semaphore::MAX_PERMITS + 1,
            ..WsLimits::default()
        };

        let err = limits.validate().expect_err("budget is not servable");
        assert_eq!(
            err,
            WsLimitsError::TooManyConnections {
                maximum: Semaphore::MAX_PERMITS,
            }
        );
        assert_eq!(err.field(), WsLimitsField::MaxConnections);
    }
}
