use clap::Parser;

fn main() {
    if let Some(code) = sluice_cli::internal_entry() {
        std::process::exit(code);
    }
    let cli = sluice_cli::cli::Cli::parse();
    std::process::exit(sluice_cli::cli::run(cli));
}
