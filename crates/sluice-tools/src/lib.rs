//! MCP gateway: policy gate, protocol client, and isolated tool broker.

pub mod broker;
pub mod client;
pub mod gate;
pub mod schema;

pub use gate::{Caller, ToolGate, ToolView};
