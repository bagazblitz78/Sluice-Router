//! Deterministic mock upstreams, a demo MCP server, and a load generator.
//! Used by tests, `sluice benchmark`, and `sluice chaos test`; never by the
//! gateway's request path.

pub mod demo_mcp;
pub mod load;
pub mod mock;

pub use mock::{Fault, Mock};
