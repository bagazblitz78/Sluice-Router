//! Shared domain types for Sluice: money, canonical requests, stream events,
//! errors, clocks, and token estimation. This crate performs no I/O.

pub mod clock;
pub mod error;
pub mod ir;
pub mod json;
pub mod money;
pub mod secret;
pub mod sse;
pub mod tokens;

pub use clock::{Clock, ManualClock, SystemClock};
pub use error::{ErrorKind, FailureClass, GatewayError, ProviderFailure};
pub use ir::*;
pub use money::{Money, Price, Pricing};
pub use secret::Secret;

/// Time-ordered identifier with a readable prefix, e.g. `req_0198...`.
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::now_v7().simple())
}
