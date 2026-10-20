//! FFI-compatible types
//!
//! This module contains all the FFI types used by the UniFFI bindings.
//! Types are organized into logical submodules for better maintainability.

// Module declarations
pub mod amount;
pub mod bip321;
mod codec;
pub mod invoice;
pub mod keys;
pub mod mint;
pub mod nostr_backup;
pub mod payment_request;
pub mod proof;
pub mod quote;
pub mod subscription;
pub mod transaction;
pub mod unit_metadata;
pub mod ur;
pub mod wallet;

// Re-export all types for convenient access
pub use amount::*;
pub use bip321::*;
pub use invoice::*;
pub use keys::*;
pub use mint::*;
pub use nostr_backup::*;
pub use payment_request::*;
pub use proof::*;
pub use quote::*;
pub use subscription::*;
pub use transaction::*;
pub use unit_metadata::*;
pub use ur::*;
pub use wallet::*;
