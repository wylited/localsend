//! Line-delimited JSON IPC shared by the daemon and its CLI client.
//!
//! Every request and response is one JSON object on one line. Requests carry a
//! protocol version (`v`) that is checked before the command is interpreted,
//! so a newer client gets an explicit error instead of a confusing parse
//! failure.
//!
//! On Unix the transport is a mode-0600 Unix domain socket. Other platforms
//! bind an ephemeral loopback TCP port and require a random token on the first
//! line; the port and token are written to `daemon.port` next to where the
//! socket would have been.

use std::io;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{
        AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
        BufReader, BufWriter,
    },
    sync::broadcast,
};

use crate::{daemon::Daemon, paths::Paths};

/// IPC protocol version understood by this build.
pub const PROTOCOL_VERSION: u32 = 1;

/// A request envelope. The command is flattened next to `v`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// Protocol version, always [`PROTOCOL_VERSION`] for requests we send.
    pub v: u32,
    /// The command and its parameters.
    #[serde(flatten)]
    pub cmd: Command,
}

impl Request {
    /// Wrap a command with the current protocol version.
    pub fn new(cmd: Command) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            cmd,
        }
    }
}

/// All commands accepted over the control socket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    /// Daemon status.
    Status,
    /// Discovered peers.
    Devices,
    /// Incoming requests waiting for a decision.
    Pending,
    /// Accept all or a subset of an incoming request.
    Accept {
        /// Session id returned by `pending`/`subscribe`.
        session: String,
        /// Accept every offered file.
        #[serde(default)]
        all: bool,
        /// File ids to accept instead of all.
        #[serde(default)]
        files: Vec<String>,
    },
    /// Reject an incoming request.
    Reject {
        /// Session id returned by `pending`/`subscribe`.
        session: String,
    },
    /// Start sending files.
    Send {
        /// Peer fingerprint, alias, address, or `host:port`.
        target: String,
        /// Files and directories to send.
        paths: Vec<std::path::PathBuf>,
        /// Optional receive PIN.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pin: Option<String>,
    },
    /// Cancel an outgoing transfer.
    Cancel {
        /// Session id returned by `send`.
        session: String,
    },
    /// Share files through the download surface.
    Share {
        /// Files and directories to share.
        paths: Vec<std::path::PathBuf>,
    },
    /// Set (`Some`) or clear (`None`) the receive PIN.
    Pin {
        /// New PIN value.
        #[serde(default)]
        value: Option<String>,
    },
    /// Stop the daemon.
    Stop,
    /// Stream events until the client disconnects.
    Subscribe,
}

/// A response envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    /// Protocol version.
    pub v: u32,
    /// Whether the command succeeded.
    pub ok: bool,
    /// Result payload on success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    /// Human-readable message on failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    /// Successful response carrying `data`.
    pub fn ok(data: Value) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            ok: true,
            data: Some(data),
            error: None,
        }
    }

    /// Failed response carrying `error`.
    pub fn error(error: impl Into<String>) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            ok: false,
            data: None,
            error: Some(error.into()),
        }
    }
}

/// Parse one request line, checking the version before the command.
pub fn parse_request(line: &str) -> Result<Command, String> {
    let value: Value =
        serde_json::from_str(line).map_err(|error| format!("invalid JSON: {error}"))?;
    let version = value
        .get("v")
        .and_then(Value::as_u64)
        .ok_or_else(|| "missing numeric \"v\" field".to_owned())?;
    if version != u64::from(PROTOCOL_VERSION) {
        return Err(format!(
            "unsupported protocol version {version}; this daemon speaks version {PROTOCOL_VERSION}"
        ));
    }
    let request: Request =
        serde_json::from_value(value).map_err(|error| format!("invalid request: {error}"))?;
    Ok(request.cmd)
}

/// Concrete listener used by [`serve`].
#[cfg(unix)]
pub type Listener = tokio::net::UnixListener;
/// Concrete listener used by [`serve`].
#[cfg(not(unix))]
pub type Listener = Bound;

/// Bind the control listener, refusing to take over a live daemon's socket.
#[cfg(unix)]
pub async fn bind(paths: &Paths) -> io::Result<Listener> {
    use std::os::unix::fs::PermissionsExt;

    crate::paths::ensure_private_dir(paths.state_dir()).await?;
    let path = &paths.socket;
    if path.as_os_str().len() > 100 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "socket path is too long for a Unix domain socket: {}",
                path.display()
            ),
        ));
    }

    // A live socket accepts a connection; a stale one refuses it and can be
    // removed before binding. Anything else (for example a permission error)
    // is reported instead of deleting a path we do not own.
    match tokio::net::UnixStream::connect(path).await {
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("another daemon is already listening on {}", path.display()),
            ));
        }
        Err(error) => match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                let _ = tokio::fs::remove_file(path).await;
            }
            _ => {
                if tokio::fs::symlink_metadata(path).await.is_ok() {
                    return Err(io::Error::new(
                        error.kind(),
                        format!(
                            "cannot use existing socket path {}: {error}",
                            path.display()
                        ),
                    ));
                }
            }
        },
    }

    let listener = tokio::net::UnixListener::bind(path)?;
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await?;
    Ok(listener)
}

/// Accept connections until the task is aborted.
#[cfg(unix)]
pub async fn serve(listener: tokio::net::UnixListener, daemon: std::sync::Arc<Daemon>) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let daemon = daemon.clone();
                tokio::spawn(async move {
                    if let Err(error) = handle_connection(stream, daemon, None).await {
                        tracing::debug!(%error, "IPC connection ended with an error");
                    }
                });
            }
            Err(error) => {
                tracing::warn!(%error, "IPC accept failed");
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }
}

/// Non-Unix listener bundle: ephemeral loopback port plus its access token.
#[cfg(not(unix))]
pub struct Bound {
    /// TCP listener.
    pub listener: tokio::net::TcpListener,
    /// Token clients must send on their first line.
    pub token: String,
}

/// Contents of `daemon.port` on non-Unix platforms.
#[cfg(not(unix))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortRecord {
    /// Bound loopback port.
    pub port: u16,
    /// Access token for the first line of every connection.
    pub token: String,
}

/// Bind an ephemeral loopback listener and publish its port and token.
#[cfg(not(unix))]
pub async fn bind(paths: &Paths) -> io::Result<Bound> {
    use std::net::Ipv4Addr;

    crate::paths::ensure_private_dir(paths.state_dir()).await?;

    if let Ok(encoded) = tokio::fs::read_to_string(&paths.port).await {
        if let Ok(record) = serde_json::from_str::<PortRecord>(encoded.trim()) {
            if tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, record.port))
                .await
                .is_ok()
            {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!(
                        "another daemon is already listening on {}",
                        paths.port.display()
                    ),
                ));
            }
        }
    }

    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let port = listener.local_addr()?.port();
    let token = random_token();
    let record = PortRecord {
        port,
        token: token.clone(),
    };
    let encoded = serde_json::to_string(&record).map_err(io::Error::other)?;
    crate::paths::write_private_file(&paths.port, &encoded).await?;
    Ok(Bound { listener, token })
}

/// Accept loop for the non-Unix fallback transport.
#[cfg(not(unix))]
pub async fn serve(bound: Bound, daemon: std::sync::Arc<Daemon>) {
    let token = bound.token;
    loop {
        match bound.listener.accept().await {
            Ok((stream, _)) => {
                let daemon = daemon.clone();
                let token = token.clone();
                tokio::spawn(async move {
                    if let Err(error) = handle_connection(stream, daemon, Some(token)).await {
                        tracing::debug!(%error, "IPC connection ended with an error");
                    }
                });
            }
            Err(error) => {
                tracing::warn!(%error, "IPC accept failed");
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }
}

/// Generate a 32-byte hex token without adding a random-number dependency.
#[cfg(not(unix))]
fn random_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Write the daemon PID next to the socket.
pub async fn write_pid(paths: &Paths) -> io::Result<()> {
    crate::paths::write_private_file(&paths.pid, &format!("{}\n", std::process::id())).await
}

/// Remove the socket, PID file and (where used) port file.
pub async fn cleanup(paths: &Paths) {
    remove_if_exists(&paths.socket).await;
    remove_if_exists(&paths.pid).await;
    #[cfg(not(unix))]
    remove_if_exists(&paths.port).await;
}

async fn remove_if_exists(path: &std::path::Path) {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::debug!(path = %path.display(), %error, "could not remove runtime file")
        }
    }
}

/// Serve a single connection: request lines in, response lines out.
async fn handle_connection<S>(
    stream: S,
    daemon: std::sync::Arc<Daemon>,
    token: Option<String>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let mut writer = BufWriter::new(write_half);

    if let Some(expected) = token {
        let mut raw = Vec::new();
        match read_line(&mut reader, &mut raw).await? {
            Some(line) if line == expected => {}
            Some(_) => {
                write_response(&mut writer, &Response::error("invalid IPC token")).await?;
                return Ok(());
            }
            None => return Ok(()),
        }
    }

    let mut raw = Vec::new();
    loop {
        let Some(line) = read_line(&mut reader, &mut raw).await? else {
            return Ok(());
        };

        match parse_request(&line) {
            Ok(Command::Subscribe) => {
                write_response(&mut writer, &Response::ok(json!({"subscribed": true}))).await?;
                stream_events(&mut reader, &mut writer, &daemon).await?;
                return Ok(());
            }
            Ok(cmd) => {
                let stop = matches!(&cmd, Command::Stop);
                let response = match daemon.handle(cmd).await {
                    Ok(data) => Response::ok(data),
                    Err(error) => Response::error(error),
                };
                write_response(&mut writer, &response).await?;
                if stop {
                    daemon.request_stop();
                }
            }
            Err(error) => {
                // Keep the connection usable after a malformed request.
                write_response(&mut writer, &Response::error(error)).await?;
            }
        }
    }
}

/// Read one newline-terminated UTF-8 line. Invalid UTF-8 is replaced so the
/// JSON parser can report it as a malformed request instead of dropping the
/// connection.
async fn read_line<R>(reader: &mut R, raw: &mut Vec<u8>) -> io::Result<Option<String>>
where
    R: AsyncBufRead + Unpin,
{
    raw.clear();
    let read = reader.read_until(b'\n', raw).await?;
    if read == 0 {
        return Ok(None);
    }
    while matches!(raw.last(), Some(b'\n' | b'\r')) {
        raw.pop();
    }
    Ok(Some(String::from_utf8_lossy(raw).into_owned()))
}

async fn write_response<W>(writer: &mut W, response: &Response) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut encoded = serde_json::to_vec(response).map_err(io::Error::other)?;
    encoded.push(b'\n');
    writer.write_all(&encoded).await?;
    writer.flush().await
}

async fn stream_events<R, W>(
    reader: &mut BufReader<R>,
    writer: &mut BufWriter<W>,
    daemon: &Daemon,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut events = daemon.subscribe_events();
    let mut scratch = [0u8; 256];
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(value) => write_response(writer, &Response::ok(value)).await?,
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::debug!(skipped, "event subscriber fell behind");
                }
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            },
            read = reader.read(&mut scratch) => match read {
                Ok(0) => return Ok(()),
                Ok(_) => {}
                Err(error) => return Err(error),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_and_response_roundtrip() {
        let request = Request::new(Command::Accept {
            session: "session-1".to_owned(),
            all: false,
            files: vec!["file-a".to_owned(), "file-b".to_owned()],
        });
        let line = serde_json::to_string(&request).unwrap();
        assert_eq!(parse_request(&line).unwrap(), request.cmd);

        let response = Response::ok(json!({"session": "session-1", "accepted": 2}));
        let line = serde_json::to_string(&response).unwrap();
        let decoded: Response = serde_json::from_str(&line).unwrap();
        assert_eq!(decoded, response);

        let failure = Response::error("boom");
        let line = serde_json::to_string(&failure).unwrap();
        let decoded: Response = serde_json::from_str(&line).unwrap();
        assert_eq!(decoded, failure);
        assert!(!decoded.ok);
    }

    #[test]
    fn send_pin_is_optional_on_the_wire() {
        let line = r#"{"v":1,"cmd":"send","target":"Peer","paths":["/tmp/a"]}"#;
        let cmd = parse_request(line).unwrap();
        assert_eq!(
            cmd,
            Command::Send {
                target: "Peer".to_owned(),
                paths: vec!["/tmp/a".into()],
                pin: None,
            }
        );
    }

    #[test]
    fn other_versions_are_rejected_clearly() {
        let error = parse_request(r#"{"v":2,"cmd":"status"}"#).unwrap_err();
        assert!(error.contains("unsupported protocol version 2"), "{error}");

        let error = parse_request(r#"{"cmd":"status"}"#).unwrap_err();
        assert!(error.contains("\"v\""), "{error}");

        assert_eq!(
            parse_request(r#"{"v":1,"cmd":"status"}"#).unwrap(),
            Command::Status
        );
    }

    #[test]
    fn malformed_json_is_an_error_not_a_panic() {
        let error = parse_request("{not json").unwrap_err();
        assert!(error.starts_with("invalid JSON:"), "{error}");

        let error = parse_request(r#"{"v":1,"cmd":"nope"}"#).unwrap_err();
        assert!(error.starts_with("invalid request:"), "{error}");
    }
}
