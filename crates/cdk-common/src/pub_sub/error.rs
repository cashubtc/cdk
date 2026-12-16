//! Error types for the pub-sub module.

use tokio::sync::mpsc::error::TrySendError;

#[derive(thiserror::Error, Debug)]
/// Error
pub enum Error {
    /// No subscription found
    #[error("Subscription not found")]
    NoSubscription,

    /// Parsing error
    #[error("Parsing Error {0}")]
    ParsingError(String),

    /// Internal error, carrying the failure it wraps so a log line names it.
    #[error("Internal error {0}")]
    Internal(#[source] Box<dyn std::error::Error + Send + Sync>),

    /// Internal error
    #[error("Internal error {0}")]
    InternalStr(String),

    /// Not supported
    #[error("Not supported")]
    NotSupported,

    /// A terminal transport error that must not be retried
    #[error("Terminal error {0}")]
    Terminal(String),

    /// Channel is full
    #[error("Channel is full")]
    ChannelFull,

    /// Channel is closed
    #[error("Channel is close")]
    ChannelClosed,
}

impl<T> From<TrySendError<T>> for Error {
    fn from(value: TrySendError<T>) -> Self {
        match value {
            TrySendError::Closed(_) => Error::ChannelClosed,
            TrySendError::Full(_) => Error::ChannelFull,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::io;

    use super::*;

    /// A bus logs this error with `Display`, so a cause missing from the
    /// message is a cause nobody can read.
    #[test]
    fn an_internal_error_names_the_failure_it_wraps() {
        let error = Error::Internal(Box::new(io::Error::other("the mint refused the request")));

        assert!(
            error.to_string().contains("the mint refused the request"),
            "rendered as {error}"
        );
        assert!(error.source().is_some());
    }
}
