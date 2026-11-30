//! Command implementations.

pub mod config;
pub mod devices;
pub mod link;
pub mod peers;
pub mod receive;
pub mod send;
pub mod status;

use localsend_core::{IncomingPolicy, Node, NodeConfig, Pin, Protocol, RunningNode};

use crate::{
    cli::{self, Command, Settings},
    error::{CliError, Result},
};

/// Dispatch a parsed command.
pub async fn dispatch(command: Command) -> Result<()> {
    match command {
        Command::Send(args) => send::run(args).await,
        Command::Receive(args) => receive::run(args).await,
        Command::Devices(args) => devices::run(args).await,
        Command::Status(args) => status::run(args).await,
        Command::Link(args) => link::run(args).await,
        Command::Config(args) => config::run(args).await,
        Command::Peers(args) => peers::run(args).await,
    }
}

/// Start a node advertising HTTPS.
pub async fn start_node(settings: &Settings, queue_incoming: bool) -> Result<RunningNode> {
    start_node_with(settings, queue_incoming, Protocol::Https).await
}

/// Start a node with an explicit transport.
///
/// Callers must pair every success with a `shutdown().await`; see the
/// `run` function in each command module for the shutdown-after-result
/// pattern.
pub async fn start_node_with(
    settings: &Settings,
    queue_incoming: bool,
    protocol: Protocol,
) -> Result<RunningNode> {
    let data_dir = cli::data_dir()?;
    let mut config = NodeConfig::new(
        settings.alias.clone(),
        settings.download_dir.clone(),
        data_dir,
    );
    config.port = settings.port;
    config.protocol = protocol;
    config.discovery = settings.discovery;
    config.incoming_policy = if queue_incoming {
        IncomingPolicy::Queue
    } else {
        IncomingPolicy::Reject
    };
    config.pin = match &settings.pin {
        Some(pin) => Some(Pin::new(pin.clone()).map_err(CliError::from)?),
        None => None,
    };

    let node = Node::new(config)?;
    Ok(node.start().await?)
}
