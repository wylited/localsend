//! `localsend status`.

use localsend_core::RunningNode;
use serde_json::json;

use crate::{
    cli::{Overrides, Settings, StatusArgs},
    error::Result,
    output,
};

/// Execute `localsend status`.
pub async fn run(args: StatusArgs) -> Result<()> {
    let settings = Settings::load(Overrides::default())?;
    let running = super::start_node(&settings, false).await?;
    let outcome = print_status(&running, args.json);
    running.shutdown().await;
    outcome
}

fn print_status(running: &RunningNode, json: bool) -> Result<()> {
    let device = running.device();
    let protocol = device.protocol.as_str();

    if json {
        output::emit(json!({
            "alias": device.alias,
            "fingerprint": running.fingerprint(),
            "port": running.port(),
            "protocol": protocol,
            "download_dir": running.download_dir().display().to_string(),
        }));
        return Ok(());
    }

    println!("alias:        {}", output::sanitize_cell(&device.alias));
    println!("fingerprint:  {}", running.fingerprint());
    println!("port:         {}", running.port());
    println!("protocol:     {protocol}");
    println!("download_dir: {}", running.download_dir().display());
    Ok(())
}
