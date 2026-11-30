//! `localsend-daemon`: a long-running LocalSend node controlled over a local
//! IPC socket.
//!
//! The process never daemonizes itself; `run` stays in the foreground for the
//! whole lifetime of the node. Run it under a systemd user unit, launchd, or
//! another supervisor that keeps it alive, for example:
//!
//! ```ini
//! [Service]
//! ExecStart=/usr/bin/localsend-daemon run --alias %H
//! Restart=on-failure
//! ```
//!
//! On macOS give the launchd plist the same `run` command and
//! `KeepAlive`/`RunAtLoad` keys instead of asking the binary to fork.

#![forbid(unsafe_code)]

mod client;
mod daemon;
mod ipc;
mod paths;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use localsend_core::{DEFAULT_PORT, Pin};
use serde_json::Value;

use crate::{client::Client, ipc::Command, paths::Paths};

/// LocalSend node daemon.
#[derive(Debug, Parser)]
#[command(name = "localsend-daemon", version, about)]
struct Cli {
    /// Control socket path (default: $XDG_RUNTIME_DIR/localsend/daemon.sock,
    /// else ~/.local/state/localsend/daemon.sock).
    #[arg(long, global = true, env = "LOCALSEND_SOCKET", value_name = "PATH")]
    socket: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the daemon in the foreground (use a service manager for background operation)
    Run(RunArgs),
    /// Print daemon status as JSON
    Status,
    /// Stop the running daemon
    Stop,
    /// List discovered peers
    Devices,
    /// List incoming requests awaiting a decision
    Pending,
    /// Accept an incoming request
    Accept {
        /// Session id from `pending`
        session: String,
        /// Accept only these file ids (default: all files)
        #[arg(long = "file", value_name = "ID")]
        files: Vec<String>,
        /// Accept every file
        #[arg(long)]
        all: bool,
    },
    /// Reject an incoming request
    Reject {
        /// Session id from `pending`
        session: String,
    },
    /// Send files to a peer or address
    Send {
        /// Peer fingerprint, alias, address, or host:port
        target: String,
        /// Files and directories to send
        #[arg(value_name = "PATH", required = true)]
        paths: Vec<PathBuf>,
        /// Receive PIN required by the peer
        #[arg(long)]
        pin: Option<String>,
    },
    /// Share files through the browser download surface
    Share {
        /// Files and directories to share
        #[arg(value_name = "PATH", required = true)]
        paths: Vec<PathBuf>,
    },
    /// Set or clear the receive PIN
    Pin {
        /// New PIN value
        value: Option<String>,
        /// Remove the receive PIN
        #[arg(long, conflicts_with = "value")]
        clear: bool,
    },
    /// Cancel an outgoing transfer
    Cancel {
        /// Session id from `send`
        session: String,
    },
    /// Stream daemon events as JSON lines
    Subscribe,
}

#[derive(Debug, Args)]
struct RunArgs {
    /// Device name shown to peers (default: host name)
    #[arg(long)]
    alias: Option<String>,
    /// TCP port; 0 asks the OS for an ephemeral port
    #[arg(long)]
    port: Option<u16>,
    /// Directory for received files (default: ~/Downloads)
    #[arg(long, value_name = "DIR")]
    dir: Option<PathBuf>,
    /// Require this PIN from senders
    #[arg(long)]
    pin: Option<String>,
    /// Accept incoming transfers without waiting for `accept`
    #[arg(long)]
    auto_accept: bool,
    /// Accepted for clarity; `run` is always foreground
    #[arg(long)]
    foreground: bool,
    /// Disable multicast and HTTP peer discovery
    #[arg(long)]
    no_discovery: bool,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let paths = Paths::resolve(cli.socket.as_deref());

    match cli.command {
        Commands::Run(args) => run(args, paths).await,
        Commands::Status => exec(Command::Status, paths).await,
        Commands::Stop => exec(Command::Stop, paths).await,
        Commands::Devices => exec(Command::Devices, paths).await,
        Commands::Pending => exec(Command::Pending, paths).await,
        Commands::Accept {
            session,
            files,
            all,
        } => {
            let all = all || files.is_empty();
            exec(
                Command::Accept {
                    session,
                    all,
                    files,
                },
                paths,
            )
            .await
        }
        Commands::Reject { session } => exec(Command::Reject { session }, paths).await,
        Commands::Send {
            target,
            paths: files,
            pin,
        } => {
            exec(
                Command::Send {
                    target,
                    paths: files,
                    pin,
                },
                paths,
            )
            .await
        }
        Commands::Share { paths: files } => exec(Command::Share { paths: files }, paths).await,
        Commands::Pin { value, clear } => {
            let value = match (value, clear) {
                (Some(value), false) => {
                    if let Err(error) = Pin::new(value.clone()) {
                        eprintln!("localsend-daemon: {error}");
                        return ExitCode::from(2);
                    }
                    Some(value)
                }
                (None, true) => None,
                _ => {
                    eprintln!("localsend-daemon: pin requires a value or --clear");
                    return ExitCode::from(2);
                }
            };
            exec(Command::Pin { value }, paths).await
        }
        Commands::Cancel { session } => exec(Command::Cancel { session }, paths).await,
        Commands::Subscribe => {
            let client = Client::new(paths);
            match client.subscribe().await {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => client_failure(error),
            }
        }
    }
}

async fn exec(cmd: Command, paths: Paths) -> ExitCode {
    let client = Client::new(paths);
    match client.request(cmd).await {
        Ok(data) => {
            print_json(&data);
            ExitCode::SUCCESS
        }
        Err(error) => client_failure(error),
    }
}

async fn run(args: RunArgs, paths: Paths) -> ExitCode {
    init_tracing();

    let alias = args.alias.unwrap_or_else(paths::default_alias);
    if alias.trim().is_empty() {
        eprintln!("localsend-daemon: alias must not be empty");
        return ExitCode::from(2);
    }
    let pin = match args.pin {
        Some(value) => match Pin::new(value) {
            Ok(pin) => Some(pin),
            Err(error) => {
                eprintln!("localsend-daemon: {error}");
                return ExitCode::from(2);
            }
        },
        None => None,
    };

    if args.foreground {
        tracing::debug!("running in the foreground");
    }

    let options = daemon::RunOptions {
        alias,
        port: args.port.unwrap_or(DEFAULT_PORT),
        download_dir: paths::expand_tilde(args.dir.unwrap_or_else(paths::default_download_dir)),
        pin,
        auto_accept: args.auto_accept,
        discovery: !args.no_discovery,
    };

    match daemon::run(options, paths).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("localsend-daemon: {error}");
            ExitCode::FAILURE
        }
    }
}

fn client_failure(error: client::Error) -> ExitCode {
    eprintln!("localsend-daemon: {error}");
    ExitCode::from(error.exit_code())
}

fn print_json(data: &Value) {
    match serde_json::to_string_pretty(data) {
        Ok(encoded) => println!("{encoded}"),
        Err(error) => eprintln!("localsend-daemon: cannot encode result: {error}"),
    }
}

fn init_tracing() {
    use tracing_subscriber::EnvFilter;

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}
