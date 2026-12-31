use sluice_server::{ServeOptions, serve};
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

fn init_logging(t: &sluice_config::Telemetry) {
    let filter = EnvFilter::try_from_env("SLUICE_LOG").unwrap_or_else(|_| EnvFilter::new(&t.log_level));
    let b = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr);
    if t.log_format == "json" {
        b.json().flatten_event(true).with_current_span(false).with_span_list(false).init();
    } else {
        b.init();
    }
}

/// Runs the gateway until SIGINT or SIGTERM. Returns the exit code.
pub fn main(config: Option<PathBuf>, overrides: Vec<String>, check: bool) -> i32 {
    let o = match ServeOptions::load(config.clone(), overrides) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("sluiced: {e}");
            return 3;
        }
    };
    if check {
        for w in &o.loaded.warnings {
            eprintln!("warning: {}: {}", w.path, w.message);
        }
        println!("configuration is valid ({})", o.loaded.checksum);
        return 0;
    }
    init_logging(&o.loaded.config.telemetry);
    if config.is_none() {
        tracing::warn!("no configuration file found; using defaults");
    }
    let mut rt = tokio::runtime::Builder::new_multi_thread();
    if o.loaded.config.server.worker_threads > 0 {
        rt.worker_threads(o.loaded.config.server.worker_threads);
    }
    let rt = match rt.enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("sluiced: cannot start runtime: {e}");
            return 1;
        }
    };
    let code = rt.block_on(async {
        // Installed first so an early signal is not lost.
        let mut signals = match Signals::new() {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(error = %e, "cannot install signal handlers");
                return 1;
            }
        };
        let running = match serve(o).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(error = %e, "startup failed");
                eprintln!("sluiced: {e}");
                return 1;
            }
        };
        while signals.next().await == Signal::Reload {
            if let Err(e) = running.app.reload_file("sighup", "signal").await {
                tracing::error!(error = %e, "reload rejected; previous configuration stays active");
            }
        }
        tracing::info!("shutting down");
        running.shutdown().await;
        0
    });
    rt.shutdown_timeout(std::time::Duration::from_secs(2));
    code
}

#[derive(PartialEq)]
enum Signal {
    Reload,
    Stop,
}

#[cfg(unix)]
struct Signals {
    int: tokio::signal::unix::Signal,
    term: tokio::signal::unix::Signal,
    hup: tokio::signal::unix::Signal,
}
#[cfg(unix)]
impl Signals {
    fn new() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self { int: signal(SignalKind::interrupt())?, term: signal(SignalKind::terminate())?, hup: signal(SignalKind::hangup())? })
    }
    async fn next(&mut self) -> Signal {
        tokio::select! {
            _ = self.int.recv() => Signal::Stop,
            _ = self.term.recv() => Signal::Stop,
            _ = self.hup.recv() => Signal::Reload,
        }
    }
}
#[cfg(not(unix))]
struct Signals;
#[cfg(not(unix))]
impl Signals {
    fn new() -> std::io::Result<Self> {
        Ok(Self)
    }
    async fn next(&mut self) -> Signal {
        let _ = tokio::signal::ctrl_c().await;
        Signal::Stop
    }
}
