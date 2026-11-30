//! `localsend` — an ergonomic LocalSend command line client.

mod cli;
mod commands;
mod error;
mod output;

use clap::{CommandFactory, Parser};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    let parsed = match cli::Cli::try_parse() {
        Ok(parsed) => parsed,
        Err(error) => {
            let _ = error.print();
            std::process::exit(error.exit_code());
        }
    };

    init_logging(parsed.verbose);

    let Some(command) = parsed.command else {
        let mut command = cli::Cli::command();
        if let Err(error) = command.print_help() {
            eprintln!("error: {error}");
            std::process::exit(error::EXIT_RUNTIME);
        }
        println!();
        return;
    };

    if let Err(error) = commands::dispatch(command).await {
        eprintln!("error: {}", output::sanitize_cell(&error.to_string()));
        std::process::exit(error.code());
    }
}

fn init_logging(verbosity: u8) {
    let fallback = match verbosity {
        0 => "warn",
        1 => "info",
        _ => "debug",
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(fallback));

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .try_init();
}
