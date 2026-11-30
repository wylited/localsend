//! `localsend link`.

use localsend_core::{Protocol, RunningNode, discovery::local_ipv4};
use serde_json::json;

use crate::{
    cli::{LinkArgs, Overrides, Settings},
    error::{CliError, Result},
    output,
};

/// Execute `localsend link`.
pub async fn run(args: LinkArgs) -> Result<()> {
    let settings = Settings::load(Overrides::default())?;
    // The browser surface is served over plain HTTP so the printed URL works
    // without trusting a self-signed certificate.
    let mut running = super::start_node_with(&settings, false, Protocol::Http).await?;
    let outcome = link_with(&mut running, &args).await;
    running.shutdown().await;
    outcome
}

async fn link_with(running: &mut RunningNode, args: &LinkArgs) -> Result<()> {
    running.share(args.paths.clone()).await?;

    let host = local_ipv4()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "127.0.0.1".to_owned());
    let url = format!("http://{host}:{}/", running.port());

    if args.json {
        output::emit(json!({ "url": &url, "port": running.port() }));
    } else {
        println!("{url}");
        eprintln!("sharing {} path(s); press Ctrl+C to stop", args.paths.len());
    }

    tokio::signal::ctrl_c()
        .await
        .map_err(|error| CliError::runtime(format!("failed to wait for Ctrl+C: {error}")))?;

    running.clear_share().await;
    Ok(())
}
