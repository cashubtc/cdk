#![doc = include_str!("../README.md")]

pub mod error;
/// Durable SQLite store configuration for the standalone payment processor binary.
#[doc(hidden)]
#[cfg(any(feature = "cln", feature = "lnd"))]
pub mod kv_store;
/// Protocol types and functionality for the CDK payment processor
pub mod proto;

pub use proto::cdk_payment_processor_client::CdkPaymentProcessorClient;
pub use proto::cdk_payment_processor_server::CdkPaymentProcessorServer;
pub use proto::{PaymentProcessorClient, PaymentProcessorServer};
#[doc(hidden)]
pub use tonic;
