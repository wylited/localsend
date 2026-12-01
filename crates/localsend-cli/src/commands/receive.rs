//! `localsend receive`.

use indicatif::ProgressBar;
use localsend_core::{Accept, IncomingRequest, RunningNode, ServerEvent, SessionEndReason};
use serde_json::json;
use tokio::sync::broadcast;

use crate::{
    cli::{Overrides, ReceiveArgs, Settings},
    error::{CliError, Result},
    output,
};

/// Execute `localsend receive`.
pub async fn run(args: ReceiveArgs) -> Result<()> {
    let settings = Settings::load(Overrides {
        download_dir: args.dir.clone(),
        pin: args.pin.clone(),
        ..Overrides::default()
    })?;

    std::fs::create_dir_all(&settings.download_dir)?;

    let mut running = super::start_node(&settings, true).await?;
    let outcome = receive_with(&mut running, &args, &settings).await;
    running.shutdown().await;
    outcome
}

async fn receive_with(
    running: &mut RunningNode,
    args: &ReceiveArgs,
    settings: &Settings,
) -> Result<()> {
    let mut incoming = running
        .take_incoming()
        .ok_or_else(|| CliError::runtime("incoming transfer queue is unavailable"))?;
    let mut events = running.subscribe();
    let interactive = output::stdin_is_tty();
    let mut bar: Option<ProgressBar> = None;

    loop {
        tokio::select! {
            request = incoming.recv() => {
                let Some(request) = request else {
                    return Ok(());
                };

                print_request(&request, settings, args.json);

                let accept = if args.yes {
                    true
                } else if interactive {
                    prompt_accept().await?
                } else {
                    false
                };

                if !accept {
                    request.reject();
                    if args.json {
                        output::emit(json!({ "event": "rejected" }));
                    }
                    if !interactive && !args.yes {
                        return Err(CliError::Rejected(
                            "transfer rejected: stdin is not a terminal (use --yes to accept)".to_owned(),
                        ));
                    }
                    continue;
                }

                if request.accept(Accept::All).is_err() {
                    // The sender gave up or the core's decision window closed;
                    // keep serving instead of terminating the receiver.
                    if args.json {
                        output::emit(json!({ "event": "expired" }));
                    }
                    continue;
                }
                if args.json {
                    output::emit(json!({ "event": "accepted" }));
                }
            }
            event = events.recv() => {
                match event {
                    Ok(ServerEvent::Progress { session_id, bytes, .. }) => {
                        if args.json {
                            output::emit(json!({
                                "event": "progress",
                                "session": session_id,
                                "bytes": bytes,
                            }));
                        } else {
                            let bar = bar.get_or_insert_with(output::receive_bar);
                            bar.set_position(bytes);
                        }
                    }
                    Ok(ServerEvent::SessionEnded { session_id, reason }) => {
                        if let Some(bar) = bar.take() {
                            bar.finish_and_clear();
                        }
                        report_end(&session_id, reason, args.json);
                        if args.once {
                            return end_result(reason);
                        }
                    }
                    Ok(ServerEvent::Register { .. } | ServerEvent::CancelReceived { .. }) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        return Err(CliError::runtime("server event stream closed"));
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => {
                if let Some(bar) = bar.take() {
                    bar.finish_and_clear();
                }
                return Err(CliError::Cancelled);
            }
        }
    }
}

fn print_request(request: &IncomingRequest, settings: &Settings, json: bool) {
    if json {
        output::emit(json!({
            "event": "request",
            "sender": &request.sender_alias,
            "fingerprint": &request.sender_fingerprint,
            "address": request.sender_addr.to_string(),
            "files": request.files.len(),
            "bytes": request.total_size(),
            "text": request.text_preview(),
            "names": request.files.values().map(|f| f.file_name.clone()).collect::<Vec<_>>(),
        }));
        return;
    }

    println!(
        "incoming transfer from {}",
        output::sanitize_cell(&request.sender_alias)
    );
    if let Some(fingerprint) = &request.sender_fingerprint {
        println!("  fingerprint: {}", output::sanitize_cell(fingerprint));
    }
    println!("  address: {}", request.sender_addr);
    println!(
        "  files: {} ({})",
        request.files.len(),
        output::human_bytes(request.total_size())
    );
    if let Some(text) = request.text_preview() {
        println!("  message: {}", output::sanitize_preview(text, 500));
    }
    println!("  saving to: {}", settings.download_dir.display());
}

async fn prompt_accept() -> Result<bool> {
    use std::io::Write;

    use tokio::io::{AsyncBufReadExt, BufReader};

    eprint!("Accept? [y/N] ");
    let _ = std::io::stderr().flush();

    let mut line = String::new();
    BufReader::new(tokio::io::stdin())
        .read_line(&mut line)
        .await?;

    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn reason_name(reason: SessionEndReason) -> &'static str {
    match reason {
        SessionEndReason::Finished => "finished",
        SessionEndReason::Cancelled => "cancelled",
        SessionEndReason::Failed => "failed",
        SessionEndReason::Timeout => "timed out",
    }
}

fn report_end(session_id: &str, reason: SessionEndReason, json: bool) {
    if json {
        output::emit(json!({
            "event": "session_end",
            "session": session_id,
            "reason": reason_name(reason),
        }));
    } else {
        println!("transfer {} (session {session_id})", reason_name(reason));
    }
}

fn end_result(reason: SessionEndReason) -> Result<()> {
    match reason {
        SessionEndReason::Finished => Ok(()),
        SessionEndReason::Cancelled => Err(CliError::Cancelled),
        SessionEndReason::Failed => Err(CliError::runtime("transfer failed")),
        SessionEndReason::Timeout => Err(CliError::runtime("transfer timed out")),
    }
}
