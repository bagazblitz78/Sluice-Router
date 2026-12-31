use clap::Parser;
use std::path::PathBuf;

/// Sluice AI gateway daemon.
#[derive(Parser)]
#[command(name = "sluiced", version)]
struct Args {
    /// Configuration file. Defaults to $SLUICE_CONFIG, ./sluice.toml, then /etc/sluice/sluice.toml.
    #[arg(short, long)]
    config: Option<PathBuf>,
    /// Override a setting, e.g. --set server.listen=0.0.0.0:8787
    #[arg(long = "set", value_name = "KEY=VALUE")]
    set: Vec<String>,
    /// Validate the configuration and exit.
    #[arg(long)]
    check: bool,
}

fn main() {
    if let Some(code) = sluice_cli::internal_entry() {
        std::process::exit(code);
    }
    let a = Args::parse();
    std::process::exit(sluice_cli::daemon::main(sluice_cli::find_config(a.config), a.set, a.check));
}
