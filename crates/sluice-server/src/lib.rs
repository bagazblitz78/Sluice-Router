//! The gateway: request pipeline, HTTP surfaces, and background work.

pub mod accounting;
pub mod admin;
pub mod agent;
pub mod api;
pub mod auth;
pub mod coord;
pub mod limits;
pub mod mcp;
pub mod pipeline;
pub mod replay;
pub mod serve;
pub mod state;
pub mod telemetry;

pub use serve::{Running, ServeOptions, serve};
pub use state::App;

/// `ring` needs no build tools beyond a C compiler; it lacks post-quantum key
/// exchange, which is why rustls marks it deprecated.
#[allow(deprecated)]
pub(crate) fn crypto() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Installs the process-wide TLS provider. Safe to call repeatedly.
pub fn init_crypto() {
    let _ = crypto().install_default();
}
