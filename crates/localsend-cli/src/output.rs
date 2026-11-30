//! Terminal and machine-readable output helpers.

use std::io::IsTerminal;

use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use localsend_core::{Peer, TransferSummary};

/// Whether stderr is attached to a terminal.
pub fn stderr_is_tty() -> bool {
    std::io::stderr().is_terminal()
}

/// Whether stdin is attached to a terminal.
pub fn stdin_is_tty() -> bool {
    std::io::stdin().is_terminal()
}

/// Print one JSON value on its own line.
///
/// Encoding a [`serde_json::Value`] cannot fail, so the fallback is only a
/// defensive guard.
pub fn emit(value: serde_json::Value) {
    match serde_json::to_string(&value) {
        Ok(line) => println!("{line}"),
        Err(_) => eprintln!("error: could not encode json output"),
    }
}

/// Remove ANSI escape sequences and control characters.
///
/// Newlines and tabs are preserved; everything else in the control ranges is
/// dropped. OSC sequences (terminated by BEL or ST) are removed as well.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.next() {
                Some('[') => {
                    // CSI: skip up to and including the final byte.
                    while let Some(&next) = chars.peek() {
                        chars.next();
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    // OSC: skip until BEL or ESC '\'.
                    while let Some(next) = chars.next() {
                        if next == '\u{7}' {
                            break;
                        }
                        if next == '\u{1b}' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if c.is_control() && c != '\n' && c != '\t' {
            continue;
        } else {
            out.push(c);
        }
    }
    out
}

/// Sanitize a value for a single-line table cell.
pub fn sanitize_cell(input: &str) -> String {
    strip_ansi(input)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Sanitize a possibly multi-line preview and truncate it.
pub fn sanitize_preview(input: &str, max_chars: usize) -> String {
    let cleaned = strip_ansi(input);
    let total = cleaned.chars().count();
    let mut out: String = cleaned.chars().take(max_chars).collect();
    if total > max_chars {
        out.push('…');
    }
    out.trim().to_owned()
}

/// Format a byte count in binary units.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// First few characters of a certificate fingerprint.
pub fn short_fingerprint(id: &str) -> String {
    id.chars().take(12).collect()
}

fn format_row(cells: [&str; 4], widths: [usize; 4]) -> String {
    format!(
        "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}",
        cells[0],
        cells[1],
        cells[2],
        cells[3],
        w0 = widths[0],
        w1 = widths[1],
        w2 = widths[2],
        w3 = widths[3]
    )
    .trim_end()
    .to_owned()
}

/// Print a device table (or a JSON array).
pub fn print_peers(peers: &[Peer], json: bool) {
    if json {
        let values: Vec<serde_json::Value> = peers
            .iter()
            .map(|peer| {
                serde_json::json!({
                    "id": peer.id,
                    "alias": peer.alias,
                    "address": peer.addr.to_string(),
                    "protocol": peer.protocol.as_str(),
                    "verified": peer.verified,
                })
            })
            .collect();
        emit(serde_json::Value::Array(values));
        return;
    }

    if peers.is_empty() {
        println!("no devices found.");
        return;
    }

    let rows: Vec<[String; 4]> = peers
        .iter()
        .map(|peer| {
            [
                sanitize_cell(&peer.alias),
                short_fingerprint(&sanitize_cell(&peer.id)),
                peer.addr.to_string(),
                if peer.verified { "yes" } else { "no" }.to_owned(),
            ]
        })
        .collect();

    let mut widths = [
        "ALIAS".chars().count(),
        "FINGERPRINT".chars().count(),
        "ADDRESS".chars().count(),
        "VERIFIED".chars().count(),
    ];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row.iter()) {
            *width = (*width).max(cell.chars().count());
        }
    }

    println!(
        "{}",
        format_row(["ALIAS", "FINGERPRINT", "ADDRESS", "VERIFIED"], widths)
    );
    for row in &rows {
        println!(
            "{}",
            format_row([&row[0], &row[1], &row[2], &row[3]], widths)
        );
    }
}

/// Progress bar for an outbound transfer.
pub fn send_bar(total: u64) -> ProgressBar {
    let bar = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr());
    let style = ProgressStyle::with_template(
        "{spinner:.green} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {bytes}/{total_bytes} \
         ({bytes_per_sec})",
    )
    .unwrap_or_else(|_| ProgressStyle::default_bar());
    bar.set_style(style);
    bar
}

/// Spinner-style progress bar for an inbound transfer.
pub fn receive_bar() -> ProgressBar {
    let bar = ProgressBar::with_draw_target(None, ProgressDrawTarget::stderr());
    let style =
        ProgressStyle::with_template("{spinner:.green} receiving {bytes} ({bytes_per_sec})")
            .unwrap_or_else(|_| ProgressStyle::default_spinner());
    bar.set_style(style);
    bar
}

/// Human summary of a completed send.
pub fn print_send_done(summary: &TransferSummary) {
    println!(
        "sent {} file(s), {} in {:.1}s",
        summary.files,
        human_bytes(summary.bytes),
        summary.elapsed.as_secs_f64()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_csi_and_controls() {
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m"), "red");
        assert_eq!(strip_ansi("a\u{0}b\u{7f}c"), "abc");
        assert_eq!(strip_ansi("line\nnext\ttab"), "line\nnext\ttab");
    }

    #[test]
    fn strips_osc_sequences() {
        assert_eq!(strip_ansi("a\u{1b}]0;title\u{7}b"), "ab");
        assert_eq!(strip_ansi("a\u{1b}]8;;http://x\u{1b}\\b"), "ab");
    }

    #[test]
    fn cells_become_single_line() {
        assert_eq!(sanitize_cell("a\nb\tc"), "a b c");
    }

    #[test]
    fn previews_are_truncated() {
        assert_eq!(sanitize_preview("abcdef", 3), "abc…");
        assert_eq!(sanitize_preview("abc", 3), "abc");
    }

    #[test]
    fn formats_byte_counts() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(1536), "1.5 KiB");
    }
}
