//! Federation node composition, runtime ownership, state tracking, and status reporting.

#[doc(hidden)]
pub mod alerts;
#[doc(hidden)]
pub mod bootstrap;
#[doc(hidden)]
pub mod components;
#[doc(hidden)]
pub mod construction;
#[doc(hidden)]
pub mod mint_state;
#[doc(hidden)]
pub mod notifications;
#[doc(hidden)]
pub mod retry;
#[doc(hidden)]
pub mod runtime;
#[doc(hidden)]
pub mod services;
#[doc(hidden)]
pub mod status;
#[doc(hidden)]
pub mod sync_state;

#[cfg(test)]
mod state_tests;
