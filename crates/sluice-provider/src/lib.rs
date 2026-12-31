//! Provider adapters: wire formats, HTTP transport, and failure classification.
//!
//! `wire` holds pure conversions between each API and the canonical model, in
//! both directions, so the same code serves upstreams and clients.

pub mod adapter;
pub mod classify;
pub mod client;
pub mod wire;

pub use adapter::{Adapter, adapter_for, adapter_with};
pub use client::{Provider, UpstreamStream};
