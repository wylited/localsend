//! Node configuration, limits, PIN handling and policy types.

use std::{path::PathBuf, time::Duration};

use subtle::ConstantTimeEq;

use crate::model::Protocol;

/// Resource limits for a node.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Maximum number of files in one prepare-upload request.
    pub max_files: usize,
    /// Maximum size of a single file.
    pub max_file_size: u64,
    /// Maximum total size of a transfer.
    pub max_total_size: u64,
    /// Maximum size of the prepare-upload JSON body.
    pub max_json_body: usize,
    /// Maximum concurrent inbound connections.
    pub connections_total: usize,
    /// Maximum concurrent inbound connections per IP.
    pub connections_per_ip: usize,
    /// Parallel uploads performed by the sender.
    pub upload_workers: usize,
    /// Time to wait for the application to decide on an incoming transfer.
    pub decision_timeout: Duration,
    /// Inactivity timeout for an active session.
    pub session_idle_timeout: Duration,
    /// Stall timeout for an upload body.
    pub stall_timeout: Duration,
    /// Peer table capacity.
    pub max_peers: usize,
    /// Peer time-to-live.
    pub peer_ttl: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_files: 10_000,
            max_file_size: 10 * 1024 * 1024 * 1024,
            max_total_size: 100 * 1024 * 1024 * 1024,
            max_json_body: 2 * 1024 * 1024,
            connections_total: 64,
            connections_per_ip: 8,
            upload_workers: 4,
            decision_timeout: Duration::from_secs(60),
            session_idle_timeout: Duration::from_secs(600),
            stall_timeout: Duration::from_secs(30),
            max_peers: 256,
            peer_ttl: Duration::from_secs(120),
        }
    }
}

/// A receive PIN.
#[derive(Clone)]
pub struct Pin(String);

impl Pin {
    /// Create a PIN. PINs shorter than four characters are rejected.
    pub fn new(value: impl Into<String>) -> Result<Self, crate::Error> {
        let value = value.into();
        if value.chars().count() < 4 {
            return Err(crate::Error::Config(
                "PIN must be at least 4 characters".into(),
            ));
        }
        Ok(Self(value))
    }

    /// Constant-time comparison.
    pub fn verify(&self, candidate: &str) -> bool {
        self.0.as_bytes().ct_eq(candidate.as_bytes()).into()
    }
}

impl std::fmt::Debug for Pin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pin(<redacted>)")
    }
}

/// Whether the browser download surface is enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WebMode {
    /// Disabled.
    #[default]
    Disabled,
    /// Serve the download page and the download API.
    Download,
}

/// What to do with an incoming request when no application is listening.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IncomingPolicy {
    /// Reject immediately.
    #[default]
    Reject,
    /// Keep the request until the decision timeout.
    Queue,
}

/// Everything needed to start a node.
#[derive(Debug, Clone)]
pub struct NodeConfig {
    /// Device name shown to peers.
    pub alias: String,
    /// TCP/UDP port; `0` asks the OS for one.
    pub port: u16,
    /// Where received files are written.
    pub download_dir: PathBuf,
    /// Where the identity is stored.
    pub data_dir: PathBuf,
    /// Transport to advertise.
    pub protocol: Protocol,
    /// Optional receive PIN.
    pub pin: Option<Pin>,
    /// Browser download surface.
    pub web: WebMode,
    /// Incoming behaviour without a listener.
    pub incoming_policy: IncomingPolicy,
    /// Require client certificates on TLS.
    pub require_client_cert: bool,
    /// Serve the full upload API over plain HTTP. Only enable this for an
    /// explicit HTTP node that must receive files; browser share nodes should
    /// leave it disabled so only the download surface is plaintext.
    pub allow_plain_api: bool,
    /// Enable multicast/HTTP discovery.
    pub discovery: bool,
    /// Delay between announcement rounds.
    pub announce_interval: Duration,
    /// Resource limits.
    pub limits: Limits,
}

impl NodeConfig {
    /// Build a configuration with defaults for the optional settings.
    pub fn new(
        alias: impl Into<String>,
        download_dir: impl Into<PathBuf>,
        data_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            alias: alias.into(),
            port: crate::model::DEFAULT_PORT,
            download_dir: download_dir.into(),
            data_dir: data_dir.into(),
            protocol: Protocol::Https,
            pin: None,
            web: WebMode::Disabled,
            incoming_policy: IncomingPolicy::Reject,
            require_client_cert: false,
            allow_plain_api: false,
            discovery: true,
            announce_interval: Duration::from_secs(30),
            limits: Limits::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_is_constant_time_equal() {
        let pin = Pin::new("123456").unwrap();
        assert!(pin.verify("123456"));
        assert!(!pin.verify("123457"));
        assert!(!pin.verify(""));
    }

    #[test]
    fn debug_redacts_pin() {
        let pin = Pin::new("secret").unwrap();
        assert!(!format!("{pin:?}").contains("secret"));
    }

    #[test]
    fn empty_pin_rejected() {
        assert!(Pin::new("").is_err());
    }
}
