//! Model registry, request classification, circuit breaking, and selection.
//! Purely computational: no I/O, and time and randomness are injected.

pub mod classify;
pub mod health;
pub mod registry;
pub mod select;
pub mod session;

pub use classify::{Category, Classification, Features, Risk, classify};
pub use health::{BreakerState, BreakerView, Health};
pub use registry::{Discovered, Model, Registry};
pub use select::{CallerPolicy, Candidate, Decision, Excluded, NeedCaps, RouteInput, Router};
pub use session::{SessionTracker, SessionView};
