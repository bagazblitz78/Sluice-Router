//! Shared implementation of the `sluice` and `sluiced` binaries.

pub mod bench;
pub mod cli;
pub mod daemon;
pub mod local;
pub mod output;

use std::path::PathBuf;

/// Handles the internal entry points used to run sandboxed tools. These must
/// work before any argument parsing or runtime setup.
pub fn internal_entry() -> Option<i32> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    match a.first().map(String::as_str) {
        Some("tool-broker") => Some(sluice_tools::broker::run_broker()),
        Some("tool-exec") => Some(sluice_tools::broker::run_exec(&a[1..])),
        // A harmless MCP server for trying out the tool gateway.
        Some("demo-mcp") => {
            sluice_testkit::demo_mcp::run(&a[1..]);
            Some(0)
        }
        _ => None,
    }
}

/// Explicit path, `SLUICE_CONFIG`, then the conventional locations.
pub fn find_config(explicit: Option<PathBuf>) -> Option<PathBuf> {
    explicit
        .or_else(|| std::env::var_os("SLUICE_CONFIG").map(PathBuf::from))
        .or_else(|| ["sluice.toml", "/etc/sluice/sluice.toml"].into_iter().map(PathBuf::from).find(|p| p.exists()))
}
