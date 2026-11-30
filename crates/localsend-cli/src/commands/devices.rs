//! `localsend devices`.

use std::{pin::pin, time::Duration};

use localsend_core::RunningNode;

use crate::{
    cli::{DevicesArgs, Overrides, Settings},
    error::Result,
    output,
};

/// Execute `localsend devices`.
pub async fn run(args: DevicesArgs) -> Result<()> {
    let settings = Settings::load(Overrides::default())?;
    let mut running = super::start_node(&settings, false).await?;
    let outcome = devices_with(&mut running, &args).await;
    running.shutdown().await;
    outcome
}

async fn devices_with(running: &mut RunningNode, args: &DevicesArgs) -> Result<()> {
    tokio::time::sleep(Duration::from_secs(args.timeout)).await;
    let peers = running.peers().snapshot().await;
    output::print_peers(&peers, args.json);

    if !args.watch {
        return Ok(());
    }

    let mut rx = running.peer_events();
    let mut ctrl_c = pin!(tokio::signal::ctrl_c());
    loop {
        tokio::select! {
            _ = &mut ctrl_c => break,
            changed = rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let peers = rx.borrow_and_update().clone();
                output::print_peers(&peers, args.json);
            }
        }
    }

    Ok(())
}
