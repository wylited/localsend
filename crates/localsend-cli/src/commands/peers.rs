//! `localsend peers`.

use std::time::Duration;

use localsend_core::RunningNode;

use crate::{
    cli::{Overrides, PeersArgs, PeersCommand, Settings},
    error::{CliError, Result},
    output,
};

/// Execute `localsend peers`.
pub async fn run(args: PeersArgs) -> Result<()> {
    let settings = Settings::load(Overrides::default())?;
    let mut running = super::start_node(&settings, false).await?;
    let outcome = peers_with(&mut running, &args).await;
    running.shutdown().await;
    outcome
}

async fn peers_with(running: &mut RunningNode, args: &PeersArgs) -> Result<()> {
    // Give discovery a moment to populate the in-memory table.
    tokio::time::sleep(Duration::from_secs(1)).await;

    match &args.command {
        PeersCommand::List => {
            let peers = running.peers().snapshot().await;
            output::print_peers(&peers, false);
            Ok(())
        }
        PeersCommand::Forget { id } => {
            let store = running.peers();
            let peers = store.snapshot().await;
            let peer = peers
                .iter()
                .find(|peer| {
                    peer.id.eq_ignore_ascii_case(id) || peer.alias.eq_ignore_ascii_case(id)
                })
                .cloned();

            match peer {
                Some(peer) => {
                    store.remove(&peer.id).await;
                    println!(
                        "forgot {} ({})",
                        output::sanitize_cell(&peer.alias),
                        output::sanitize_cell(&peer.id)
                    );
                    println!(
                        "note: persistent trust is not implemented; the peer may reappear after rediscovery"
                    );
                    Ok(())
                }
                None => Err(CliError::runtime(format!("peer '{id}' not found"))),
            }
        }
    }
}
