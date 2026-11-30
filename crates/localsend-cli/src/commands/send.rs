//! `localsend send`.

use std::{
    io::Read,
    pin::pin,
    time::{Duration, Instant},
};

use localsend_core::{Peer, RunningNode, Target, TransferEvent, TransferHandle, Trust};
use serde_json::json;
use tokio::sync::broadcast;

use crate::{
    cli::{self, Overrides, ParsedTarget, SendArgs, Settings},
    error::{CliError, Result},
    output,
};

/// Execute `localsend send`.
pub async fn run(args: SendArgs) -> Result<()> {
    if args.to.trim().is_empty() {
        return Err(CliError::usage("--to must not be empty"));
    }

    let settings = Settings::load(Overrides {
        pin: args.pin.clone(),
        ..Overrides::default()
    })?;

    // Read stdin before starting a node so a closed pipe cannot leave a
    // half-started server behind.
    let text = match args.text.as_deref() {
        Some("-") => Some(read_stdin_text()?),
        Some(raw) => Some(raw.to_owned()),
        None => None,
    };
    if text.is_none() && args.paths.is_empty() {
        return Err(CliError::usage("provide at least one PATH or --text"));
    }

    let mut running = super::start_node(&settings, false).await?;
    let outcome = send_with(&mut running, &args, &settings, text).await;
    running.shutdown().await;
    outcome
}

async fn send_with(
    running: &mut RunningNode,
    args: &SendArgs,
    settings: &Settings,
    text: Option<String>,
) -> Result<()> {
    let (target, trust) = match cli::parse_target(&args.to) {
        ParsedTarget::Addr(addr) => (Target::Addr(addr), Trust::Tofu),
        ParsedTarget::Peer(needle) => {
            let peer = resolve_peer(running, &needle, Duration::from_secs(args.wait)).await?;
            (Target::Peer(peer.id), Trust::Pinned)
        }
    };

    let mut builder = running.send(target).trust(trust).checksum(args.checksum);
    if let Some(pin) = &settings.pin {
        builder = builder.pin(pin.clone());
    }

    let mut ctrl_c = pin!(tokio::signal::ctrl_c());
    let handle = tokio::select! {
        result = async {
            match text {
                Some(text) => builder.text(text).await,
                None => builder.files(args.paths.clone()).await,
            }
        } => result?,
        _ = &mut ctrl_c => return Err(CliError::Cancelled),
    };

    if args.json || !output::stderr_is_tty() {
        transfer_with_events(handle).await
    } else {
        transfer_with_bar(handle).await
    }
}

async fn resolve_peer(running: &RunningNode, needle: &str, wait: Duration) -> Result<Peer> {
    let deadline = Instant::now() + wait;
    loop {
        let peers = running.peers().snapshot().await;
        if let Some(peer) = peers
            .iter()
            .find(|peer| peer.id.eq_ignore_ascii_case(needle))
        {
            return Ok(peer.clone());
        }
        let matches: Vec<&Peer> = peers
            .iter()
            .filter(|peer| peer.alias.eq_ignore_ascii_case(needle))
            .collect();
        match matches.len() {
            0 => {}
            1 => {
                let peer = matches[0];
                if !peer.verified {
                    return Err(CliError::NoPeer(format!(
                        "peer '{}' is unverified; use its fingerprint {}",
                        peer.alias, peer.id
                    )));
                }
                return Ok(peer.clone());
            }
            _ => {
                let candidates: Vec<String> = matches
                    .iter()
                    .map(|peer| format!("{} ({})", peer.alias, peer.id))
                    .collect();
                return Err(CliError::NoPeer(format!(
                    "alias '{needle}' is ambiguous; use a fingerprint: {}",
                    candidates.join(", ")
                )));
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(CliError::NoPeer(format!(
                "no peer matches '{needle}' (try `localsend devices`)"
            )));
        }
        tokio::time::sleep((deadline - now).min(Duration::from_millis(100))).await;
    }
}

async fn transfer_with_bar(handle: TransferHandle) -> Result<()> {
    let mut progress = handle.progress();
    let mut events = handle.subscribe();
    let total = progress.borrow().total_bytes;
    let bar = output::send_bar(total);

    let mut ctrl_c = pin!(tokio::signal::ctrl_c());
    let mut cancelled = false;

    loop {
        tokio::select! {
            _ = &mut ctrl_c => {
                cancelled = true;
                handle.cancel();
                break;
            }
            changed = progress.changed() => {
                match changed {
                    Ok(()) => {
                        let snapshot = progress.borrow_and_update().clone();
                        bar.set_position(snapshot.sent_bytes);
                        if snapshot.done {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            event = events.recv() => {
                match event {
                    Ok(TransferEvent::Finished { .. }) | Ok(TransferEvent::Failed { .. }) => break,
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                }
            }
        }
    }

    let result = handle.wait().await;
    bar.finish_and_clear();

    match result {
        Ok(summary) => {
            output::print_send_done(&summary);
            Ok(())
        }
        Err(_) if cancelled => Err(CliError::Cancelled),
        Err(error) => Err(error.into()),
    }
}

async fn transfer_with_events(handle: TransferHandle) -> Result<()> {
    let session = handle.session_id().to_owned();
    let mut progress = handle.progress();
    let mut events = handle.subscribe();
    let total = progress.borrow().total_bytes;

    output::emit(json!({ "event": "start", "session": &session, "total": total }));

    let mut ctrl_c = pin!(tokio::signal::ctrl_c());
    let mut cancelled = false;

    loop {
        tokio::select! {
            _ = &mut ctrl_c => {
                cancelled = true;
                handle.cancel();
                break;
            }
            changed = progress.changed() => {
                match changed {
                    Ok(()) => {
                        let snapshot = progress.borrow_and_update().clone();
                        output::emit(json!({
                            "event": "progress",
                            "session": &session,
                            "sent": snapshot.sent_bytes,
                            "total": snapshot.total_bytes,
                            "done": snapshot.done,
                        }));
                        if snapshot.done {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            event = events.recv() => {
                match event {
                    Ok(TransferEvent::Finished { .. }) | Ok(TransferEvent::Failed { .. }) => break,
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                }
            }
        }
    }

    let result = handle.wait().await;

    match result {
        Ok(summary) => {
            output::emit(json!({
                "event": "done",
                "session": summary.session_id,
                "files": summary.files,
                "bytes": summary.bytes,
                "seconds": summary.elapsed.as_secs_f64(),
            }));
            Ok(())
        }
        Err(_) if cancelled => {
            output::emit(json!({ "event": "cancelled", "session": &session }));
            Err(CliError::Cancelled)
        }
        Err(error) => {
            output::emit(json!({ "event": "error", "message": error.to_string() }));
            Err(error.into())
        }
    }
}

fn read_stdin_text() -> Result<String> {
    let mut buffer = String::new();
    std::io::stdin().lock().read_to_string(&mut buffer)?;
    Ok(normalize_text(buffer))
}

/// Strip exactly one trailing newline (`\n` or `\r\n`).
pub fn normalize_text(mut text: String) -> String {
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_one_trailing_newline() {
        assert_eq!(normalize_text("hello\n".to_owned()), "hello");
        assert_eq!(normalize_text("hello\r\n".to_owned()), "hello");
        assert_eq!(normalize_text("hello\n\n".to_owned()), "hello\n");
        assert_eq!(normalize_text("hello".to_owned()), "hello");
        assert_eq!(normalize_text(String::new()), "");
    }

    #[test]
    fn keeps_inner_newlines() {
        assert_eq!(normalize_text("a\nb\n".to_owned()), "a\nb");
    }
}
