//! Threshold custody: FROST signing, Bark custody, Bitcoin broadcast, and wallet liveness.

#[cfg(feature = "federation-bark")]
#[doc(hidden)]
pub mod bark_custody;
#[cfg(feature = "federation-bark")]
#[doc(hidden)]
pub mod bark_node;
#[cfg(feature = "federation-bdk")]
#[doc(hidden)]
pub mod broadcast;
#[doc(hidden)]
pub mod frost_signing;
#[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
#[doc(hidden)]
pub mod operator;
#[cfg(any(feature = "federation-bdk", feature = "federation-bark"))]
pub(crate) mod signer_fan_out;
#[cfg(feature = "federation-bdk")]
#[doc(hidden)]
pub mod wallet_liveness;
#[doc(hidden)]
pub mod wallet_operation_publisher;
