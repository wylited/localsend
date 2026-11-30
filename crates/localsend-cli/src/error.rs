//! Error type and process exit codes.

use std::fmt;

/// Runtime failure.
pub const EXIT_RUNTIME: i32 = 1;
/// Usage error.
pub const EXIT_USAGE: i32 = 2;
/// The requested peer could not be found.
pub const EXIT_NO_PEER: i32 = 3;
/// The transfer was rejected.
pub const EXIT_REJECTED: i32 = 4;
/// The transfer was cancelled.
pub const EXIT_CANCELLED: i32 = 5;
/// A checksum did not match.
pub const EXIT_CHECKSUM: i32 = 6;

/// Result alias used by the CLI.
pub type Result<T, E = CliError> = std::result::Result<T, E>;

/// A CLI failure with the exit status it should produce.
#[derive(Debug)]
pub enum CliError {
    /// Bad command line or configuration request.
    Usage(String),
    /// Anything else that went wrong at runtime.
    Runtime(String),
    /// No peer matched the requested selector.
    NoPeer(String),
    /// The remote side rejected the transfer.
    Rejected(String),
    /// The local side cancelled the transfer.
    Cancelled,
    /// The transfer completed with a checksum mismatch.
    Checksum(String),
}

impl CliError {
    /// A usage error.
    pub fn usage(message: impl Into<String>) -> Self {
        Self::Usage(message.into())
    }

    /// A runtime error.
    pub fn runtime(message: impl Into<String>) -> Self {
        Self::Runtime(message.into())
    }

    /// The process exit status for this error.
    pub fn code(&self) -> i32 {
        match self {
            Self::Usage(_) => EXIT_USAGE,
            Self::Runtime(_) => EXIT_RUNTIME,
            Self::NoPeer(_) => EXIT_NO_PEER,
            Self::Rejected(_) => EXIT_REJECTED,
            Self::Cancelled => EXIT_CANCELLED,
            Self::Checksum(_) => EXIT_CHECKSUM,
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) | Self::Runtime(message) | Self::NoPeer(message) => {
                f.write_str(message)
            }
            Self::Rejected(message) => f.write_str(message),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Checksum(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for CliError {}

impl From<localsend_core::Error> for CliError {
    fn from(error: localsend_core::Error) -> Self {
        use localsend_core::Error;

        let message = error.to_string();
        match error {
            Error::PeerNotFound => Self::NoPeer(message),
            Error::Rejected | Error::NoFiles | Error::InvalidPin => Self::Rejected(message),
            Error::ChecksumMismatch => Self::Checksum(message),
            // The client surfaces peer refusals as raw HTTP statuses.
            Error::Protocol {
                status: 401 | 403, ..
            } => Self::Rejected(message),
            Error::Protocol { status: 422, .. } => Self::Checksum(message),
            _ => Self::Runtime(message),
        }
    }
}

impl From<std::io::Error> for CliError {
    fn from(error: std::io::Error) -> Self {
        Self::Runtime(format!("i/o error: {error}"))
    }
}

impl From<toml::de::Error> for CliError {
    fn from(error: toml::de::Error) -> Self {
        Self::Runtime(format!("invalid configuration: {error}"))
    }
}

impl From<toml::ser::Error> for CliError {
    fn from(error: toml::ser::Error) -> Self {
        Self::Runtime(format!("could not encode configuration: {error}"))
    }
}

impl From<serde_json::Error> for CliError {
    fn from(error: serde_json::Error) -> Self {
        Self::Runtime(format!("json error: {error}"))
    }
}

impl From<tokio::task::JoinError> for CliError {
    fn from(error: tokio::task::JoinError) -> Self {
        Self::Runtime(format!("task error: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_core_errors_to_exit_codes() {
        use localsend_core::Error;

        assert_eq!(CliError::from(Error::PeerNotFound).code(), EXIT_NO_PEER);
        assert_eq!(CliError::from(Error::Rejected).code(), EXIT_REJECTED);
        assert_eq!(CliError::from(Error::NoFiles).code(), EXIT_REJECTED);
        assert_eq!(CliError::from(Error::InvalidPin).code(), EXIT_REJECTED);
        assert_eq!(
            CliError::from(Error::ChecksumMismatch).code(),
            EXIT_CHECKSUM
        );
        assert_eq!(CliError::from(Error::Timeout).code(), EXIT_RUNTIME);
        assert_eq!(
            CliError::from(Error::protocol(401, "PIN required")).code(),
            EXIT_REJECTED
        );
        assert_eq!(
            CliError::from(Error::protocol(403, "blocked")).code(),
            EXIT_REJECTED
        );
        assert_eq!(
            CliError::from(Error::protocol(422, "Checksum mismatch")).code(),
            EXIT_CHECKSUM
        );
        assert_eq!(
            CliError::from(Error::protocol(500, "boom")).code(),
            EXIT_RUNTIME
        );
    }

    #[test]
    fn maps_cli_variants_to_exit_codes() {
        assert_eq!(CliError::usage("bad").code(), EXIT_USAGE);
        assert_eq!(CliError::runtime("boom").code(), EXIT_RUNTIME);
        assert_eq!(CliError::Cancelled.code(), EXIT_CANCELLED);
        assert_eq!(CliError::NoPeer("x".into()).code(), EXIT_NO_PEER);
        assert_eq!(CliError::Checksum("x".into()).code(), EXIT_CHECKSUM);
    }
}
