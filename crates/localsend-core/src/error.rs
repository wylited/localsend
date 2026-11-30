//! Error types for the LocalSend protocol engine.

use std::fmt;

/// Result alias used throughout the crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// All errors produced by this crate.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Filesystem or socket I/O failure.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON encoding or decoding failure.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// A spawned task failed.
    #[error("task join error: {0}")]
    Join(#[from] tokio::task::JoinError),

    /// TLS configuration or handshake failure.
    #[error("tls error: {0}")]
    Tls(#[from] rustls::Error),

    /// Certificate generation failure.
    #[error("certificate error: {0}")]
    Certificate(String),

    /// The configuration is invalid.
    #[error("invalid configuration: {0}")]
    Config(String),

    /// A peer-supplied path is unsafe or unusable.
    #[error("invalid path: {0}")]
    InvalidPath(String),

    /// The remote endpoint returned an error status.
    #[error("protocol error ({status}): {message}")]
    Protocol {
        /// HTTP status code.
        status: u16,
        /// Optional message from the peer.
        message: String,
    },

    /// The receiver requires a PIN, or the supplied PIN is wrong.
    #[error("pin required or invalid")]
    InvalidPin,

    /// The receiver throttled the request.
    #[error("too many requests")]
    TooManyRequests,

    /// Another transfer is already using the receiver.
    #[error("receiver is blocked by another session")]
    SessionBlocked,

    /// The session does not exist.
    #[error("session not found")]
    SessionNotFound,

    /// The session is no longer active.
    #[error("session inactive")]
    SessionInactive,

    /// The per-file upload token is wrong.
    #[error("invalid file token")]
    InvalidToken,

    /// The peer is not known.
    #[error("peer not found")]
    PeerNotFound,

    /// The receiver rejected the transfer.
    #[error("transfer rejected by receiver")]
    Rejected,

    /// The receiver accepted no files.
    #[error("receiver accepted no files")]
    NoFiles,

    /// The received bytes do not match the declared checksum.
    #[error("checksum mismatch")]
    ChecksumMismatch,

    /// The peer sent more or fewer bytes than declared.
    #[error("size mismatch: expected {expected}, received {received}")]
    SizeMismatch {
        /// Declared size.
        expected: u64,
        /// Received size.
        received: u64,
    },

    /// The operation exceeded its deadline.
    #[error("operation timed out")]
    Timeout,

    /// The node has been shut down.
    #[error("node is shut down")]
    Shutdown,

    /// A required feature was not enabled at build time.
    #[error("feature not enabled: {0}")]
    FeatureDisabled(&'static str),
}

impl Error {
    /// Build a protocol error from an HTTP status and body.
    pub fn protocol(status: u16, message: impl Into<String>) -> Self {
        Self::Protocol {
            status,
            message: message.into(),
        }
    }

    /// Whether this error is worth retrying.
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Timeout | Self::TooManyRequests)
    }
}

/// Errors while writing a received file.
#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    /// Filesystem failure.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// The peer sent the wrong number of bytes.
    #[error("size mismatch: expected {expected}, received {received}")]
    SizeMismatch {
        /// Declared size.
        expected: u64,
        /// Received size.
        received: u64,
    },
    /// The checksum did not match.
    #[error("checksum mismatch")]
    ChecksumMismatch,
    /// The path was rejected.
    #[error("invalid path: {0}")]
    InvalidPath(String),
    /// The upload body failed mid-stream.
    #[error("body error: {0}")]
    Body(String),
}

impl From<SaveError> for Error {
    fn from(value: SaveError) -> Self {
        match value {
            SaveError::Io(e) => Self::Io(e),
            SaveError::SizeMismatch { expected, received } => {
                Self::SizeMismatch { expected, received }
            }
            SaveError::ChecksumMismatch => Self::ChecksumMismatch,
            SaveError::InvalidPath(p) => Self::InvalidPath(p),
            SaveError::Body(m) => Self::Protocol {
                status: 400,
                message: m,
            },
        }
    }
}

/// A displayable status code error returned by a peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusError {
    /// HTTP status code.
    pub status: u16,
    /// Message body, if any.
    pub message: Option<String>,
}

impl fmt::Display for StatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.message {
            Some(m) => write!(f, "{}: {}", self.status, m),
            None => write!(f, "{}", self.status),
        }
    }
}

impl std::error::Error for StatusError {}

impl From<StatusError> for Error {
    fn from(value: StatusError) -> Self {
        match value.status {
            401 => Self::InvalidPin,
            403 => Self::Rejected,
            409 => Self::SessionBlocked,
            422 => Self::ChecksumMismatch,
            429 => Self::TooManyRequests,
            status => Self::protocol(status, value.message.unwrap_or_default()),
        }
    }
}
