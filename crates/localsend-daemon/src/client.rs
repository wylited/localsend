//! Blocking-free client used by every subcommand except `run`.

use std::{fmt, io};

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};

use crate::{
    ipc::{Command, PROTOCOL_VERSION, Request, Response},
    paths::Paths,
};

/// Client-side failure, mapped to the CLI exit codes.
#[derive(Debug)]
pub enum Error {
    /// No daemon answered on the control socket.
    NotRunning,
    /// Connection or framing failure.
    Io(io::Error),
    /// The daemon spoke a different protocol version or sent bad JSON.
    Protocol(String),
    /// The daemon rejected the command.
    Remote(String),
}

impl Error {
    /// Process exit code for this failure.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::NotRunning => 3,
            Self::Io(_) | Self::Protocol(_) | Self::Remote(_) => 1,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => formatter.write_str("daemon is not running"),
            Self::Io(error) => write!(formatter, "{error}"),
            Self::Protocol(message) => write!(formatter, "protocol error: {message}"),
            Self::Remote(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// A client bound to one control socket.
pub struct Client {
    paths: Paths,
}

impl Client {
    /// Create a client for the given paths.
    pub fn new(paths: Paths) -> Self {
        Self { paths }
    }

    /// Send one command and return its result payload.
    pub async fn request(&self, cmd: Command) -> Result<Value, Error> {
        let response = self.exchange(cmd).await?;
        Ok(response.data.unwrap_or(Value::Null))
    }

    /// Subscribe and print each event as one JSON line until EOF.
    pub async fn subscribe(&self) -> Result<(), Error> {
        let stream = connect(&self.paths).await?;
        #[cfg(not(unix))]
        let (stream, token) = stream;
        let (read_half, write_half) = tokio::io::split(stream);
        let mut reader = BufReader::new(read_half);
        let mut writer = BufWriter::new(write_half);

        #[cfg(not(unix))]
        {
            writer.write_all(token.as_bytes()).await?;
            writer.write_all(b"\n").await?;
        }

        write_request(&mut writer, &Command::Subscribe).await?;
        let acknowledgement = read_response(&mut reader).await?;
        checked(acknowledgement)?;

        loop {
            let mut line = String::new();
            let read = reader.read_line(&mut line).await?;
            if read == 0 {
                return Ok(());
            }
            let response: Response = serde_json::from_str(line.trim_end())
                .map_err(|error| Error::Protocol(format!("invalid event line: {error}")))?;
            let response = checked(response)?;
            let data = response.data.unwrap_or(Value::Null);
            let encoded = serde_json::to_string(&data)
                .map_err(|error| Error::Protocol(format!("cannot encode event: {error}")))?;
            let mut stdout = tokio::io::stdout();
            stdout.write_all(encoded.as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
        }
    }

    async fn exchange(&self, cmd: Command) -> Result<Response, Error> {
        let stream = connect(&self.paths).await?;
        #[cfg(not(unix))]
        let (stream, token) = stream;
        let (read_half, write_half) = tokio::io::split(stream);
        let mut reader = BufReader::new(read_half);
        let mut writer = BufWriter::new(write_half);

        #[cfg(not(unix))]
        {
            writer.write_all(token.as_bytes()).await?;
            writer.write_all(b"\n").await?;
        }

        write_request(&mut writer, &cmd).await?;
        checked(read_response(&mut reader).await?)
    }
}

async fn write_request<W>(writer: &mut W, cmd: &Command) -> Result<(), Error>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let encoded = serde_json::to_string(&Request::new(cmd.clone()))
        .map_err(|error| Error::Protocol(format!("cannot encode request: {error}")))?;
    writer.write_all(encoded.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

async fn read_response<R>(reader: &mut R) -> Result<Response, Error>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    let mut line = String::new();
    let read = reader.read_line(&mut line).await?;
    if read == 0 {
        return Err(Error::Protocol(
            "daemon closed the connection without a response".to_owned(),
        ));
    }
    serde_json::from_str(line.trim_end())
        .map_err(|error| Error::Protocol(format!("invalid response: {error}")))
}

fn checked(response: Response) -> Result<Response, Error> {
    if response.v != PROTOCOL_VERSION {
        return Err(Error::Protocol(format!(
            "daemon speaks protocol version {}; this client speaks {PROTOCOL_VERSION}",
            response.v
        )));
    }
    if !response.ok {
        return Err(Error::Remote(
            response
                .error
                .unwrap_or_else(|| "daemon reported an error".to_owned()),
        ));
    }
    Ok(response)
}

#[cfg(unix)]
async fn connect(paths: &Paths) -> Result<tokio::net::UnixStream, Error> {
    // A daemon that was just started may have created the socket file before
    // it begins accepting; give it a short grace period.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match tokio::net::UnixStream::connect(&paths.socket).await {
            Ok(stream) => return Ok(stream),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                if std::time::Instant::now() >= deadline {
                    return Err(Error::NotRunning);
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(error) => return Err(Error::Io(error)),
        }
    }
}

#[cfg(not(unix))]
async fn connect(paths: &Paths) -> Result<(tokio::net::TcpStream, String), Error> {
    use crate::ipc::PortRecord;

    let encoded = match tokio::fs::read_to_string(&paths.port).await {
        Ok(encoded) => encoded,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Err(Error::NotRunning);
        }
        Err(error) => return Err(Error::Io(error)),
    };
    let record: PortRecord = serde_json::from_str(encoded.trim())
        .map_err(|error| Error::Protocol(format!("invalid daemon.port file: {error}")))?;
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", record.port))
        .await
        .map_err(|error| {
            if error.kind() == io::ErrorKind::ConnectionRefused {
                Error::NotRunning
            } else {
                Error::Io(error)
            }
        })?;
    Ok((stream, record.token))
}
