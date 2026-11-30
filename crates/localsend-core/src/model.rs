//! Wire types for the LocalSend v2.2 protocol.

use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, Ipv6Addr},
    path::Path,
    time::SystemTime,
};

use serde::{Deserialize, Deserializer, Serialize};

/// Protocol version advertised by this implementation.
pub const PROTOCOL_VERSION: &str = "2.2";

/// Default TCP/UDP port.
pub const DEFAULT_PORT: u16 = 53317;

/// Default IPv4 multicast group.
pub const MULTICAST_IPV4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 167);

/// Default IPv6 multicast group used by the official implementation.
pub const MULTICAST_IPV6: Ipv6Addr = Ipv6Addr::new(0xff12, 0, 0, 0, 0, 0, 0xfd3a, 0xe420);

/// Device type, used for display only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum DeviceType {
    /// Mobile device.
    Mobile,
    /// Desktop device.
    #[default]
    Desktop,
    /// Web browser.
    Web,
    /// Headless program.
    Headless,
    /// Server.
    Server,
}

impl<'de> Deserialize<'de> for DeviceType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            "mobile" => Self::Mobile,
            "desktop" => Self::Desktop,
            "web" => Self::Web,
            "headless" => Self::Headless,
            "server" => Self::Server,
            // The specification requires unknown values to fall back to desktop.
            _ => Self::Desktop,
        })
    }
}

/// Transport protocol used by a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    /// Plain HTTP.
    Http,
    /// TLS.
    #[default]
    Https,
}

impl Protocol {
    /// Scheme string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
        }
    }
}

/// A device announcement, as sent over multicast or to `/register`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    /// Display name.
    pub alias: String,
    /// Protocol version (major.minor).
    #[serde(default = "default_version")]
    pub version: String,
    /// Model string, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_model: Option<String>,
    /// Device category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_type: Option<DeviceType>,
    /// SHA-256 of the certificate (uppercase hex) under HTTPS, random otherwise.
    #[serde(default)]
    pub fingerprint: String,
    /// Listening port.
    #[serde(default = "default_port")]
    pub port: u16,
    /// Transport.
    #[serde(default)]
    pub protocol: Protocol,
    /// Whether the download API is active.
    #[serde(default)]
    pub download: bool,
    /// Multicast-only flag; absent in `/register` requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub announce: Option<bool>,
}

fn default_version() -> String {
    PROTOCOL_VERSION.to_owned()
}

const fn default_port() -> u16 {
    DEFAULT_PORT
}

impl PartialEq for Device {
    fn eq(&self, other: &Self) -> bool {
        self.fingerprint == other.fingerprint
    }
}

impl Eq for Device {}

impl Device {
    /// Build a device announcement.
    pub fn new(
        alias: impl Into<String>,
        port: u16,
        protocol: Protocol,
        fingerprint: String,
    ) -> Self {
        Self {
            alias: alias.into(),
            version: PROTOCOL_VERSION.to_owned(),
            device_model: None,
            device_type: Some(DeviceType::Headless),
            fingerprint,
            port,
            protocol,
            download: false,
            announce: None,
        }
    }

    /// The `/info` and `/register` response representation (no `port`/`protocol`/`announce`).
    pub fn info(&self) -> DeviceInfo {
        DeviceInfo {
            alias: self.alias.clone(),
            version: self.version.clone(),
            device_model: self.device_model.clone(),
            device_type: self.device_type,
            fingerprint: self.fingerprint.clone(),
            download: self.download,
        }
    }

    /// Validate peer-supplied strings before storing or displaying them.
    ///
    /// Bounds match the protocol's practical limits and keep an unauthenticated
    /// `/register` from amplifying memory use through the peer table.
    pub fn validate(&self) -> std::result::Result<(), &'static str> {
        if self.alias.trim().is_empty() || self.alias.chars().count() > 128 {
            return Err("invalid alias");
        }
        if self.version.len() > 16 {
            return Err("invalid version");
        }
        if self
            .device_model
            .as_ref()
            .is_some_and(|model| model.chars().count() > 64)
        {
            return Err("invalid device model");
        }
        if self.fingerprint.len() > 128 {
            return Err("invalid fingerprint");
        }
        if self.alias.chars().any(char::is_control)
            || self.version.chars().any(char::is_control)
            || self.fingerprint.chars().any(char::is_control)
            || self
                .device_model
                .as_ref()
                .is_some_and(|model| model.chars().any(char::is_control))
        {
            return Err("control characters in device fields");
        }
        Ok(())
    }

    /// Serialize for multicast.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

/// Device information returned by `/info` and `/register`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    /// Display name.
    pub alias: String,
    /// Protocol version.
    pub version: String,
    /// Model string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_model: Option<String>,
    /// Device category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_type: Option<DeviceType>,
    /// Certificate fingerprint.
    pub fingerprint: String,
    /// Whether the download API is active.
    #[serde(default)]
    pub download: bool,
}

/// Metadata for one file in a transfer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FileMetadata {
    /// Opaque file id.
    pub id: String,
    /// File name; may contain `/` for directory transfers.
    pub file_name: String,
    /// Size in bytes.
    pub size: u64,
    /// MIME type.
    #[serde(default = "default_mime")]
    pub file_type: String,
    /// SHA-256 hex, if the sender provided one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Optional inline preview (used for text messages).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// Optional timestamps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<FileMetadataExt>,
}

fn default_mime() -> String {
    "application/octet-stream".to_owned()
}

/// Optional file timestamps.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileMetadataExt {
    /// Modification time, RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
    /// Access time, RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accessed: Option<String>,
}

impl FileMetadata {
    /// Describe a local file. No checksum is computed (LocalSend treats it as optional).
    pub fn from_path(path: &Path) -> Result<Self, crate::Error> {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| crate::Error::InvalidPath(path.display().to_string()))?
            .to_owned();
        Self::from_path_named(path, &name)
    }

    /// Describe a local file under an explicit wire name (used for directory transfers).
    pub fn from_path_named(path: &Path, name: &str) -> Result<Self, crate::Error> {
        let metadata = path.metadata()?;
        if !metadata.is_file() {
            return Err(crate::Error::InvalidPath(path.display().to_string()));
        }
        let file_type = mime_guess::from_path(path)
            .first()
            .map(|m| m.to_string())
            .unwrap_or_else(default_mime);
        let ext = FileMetadataExt {
            modified: metadata.modified().ok().map(format_system_time),
            accessed: metadata.accessed().ok().map(format_system_time),
        };
        Ok(Self {
            id: uuid::Uuid::new_v4().to_string(),
            file_name: name.to_owned(),
            size: metadata.len(),
            file_type,
            sha256: None,
            preview: None,
            metadata: Some(ext),
        })
    }

    /// Maximum inline preview size (bytes) accepted by the official clients.
    pub const MAX_PREVIEW: usize = 16 * 1024;

    /// Describe an in-memory text payload as a `text/plain` file with a preview.
    ///
    /// The preview is truncated to [`Self::MAX_PREVIEW`] bytes on a character
    /// boundary; the file itself is sent in full.
    pub fn from_text(text: &str) -> Self {
        let id = uuid::Uuid::new_v4().to_string();
        let mut end = text.len().min(Self::MAX_PREVIEW);
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        Self {
            file_name: format!("{id}.txt"),
            id,
            size: text.len() as u64,
            file_type: "text/plain".to_owned(),
            sha256: None,
            preview: Some(text[..end].to_owned()),
            metadata: None,
        }
    }

    /// Attach a SHA-256 checksum.
    pub fn with_sha256(mut self, sha256: Option<String>) -> Self {
        self.sha256 = sha256;
        self
    }
}

fn format_system_time(time: SystemTime) -> String {
    // RFC 3339 without pulling a date-time crate: seconds since the epoch are
    // valid only for a subset, so fall back to the debug representation.
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => format_rfc3339(d.as_secs()),
        Err(_) => String::new(),
    }
}

/// Format a Unix timestamp as RFC 3339 (UTC). Days-to-civil conversion per
/// Howard Hinnant's algorithm.
fn format_rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `POST /api/localsend/v2/prepare-upload` request body.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrepareUploadRequest {
    /// Sender device.
    pub info: Device,
    /// Files offered.
    pub files: BTreeMap<String, FileMetadata>,
}

/// `POST /api/localsend/v2/prepare-upload` response body.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrepareUploadResponse {
    /// Session id.
    pub session_id: String,
    /// File id to token.
    pub files: BTreeMap<String, String>,
}

/// `POST /api/localsend/v2/prepare-download` response body.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrepareDownloadResponse {
    /// Sender device info.
    pub info: DeviceInfo,
    /// Session id.
    pub session_id: String,
    /// Files available.
    pub files: BTreeMap<String, FileMetadata>,
}

/// Error body used by the official implementation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorResponse {
    /// Human-readable message.
    pub message: String,
}

impl ErrorResponse {
    /// Construct a message body.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_device_type_falls_back_to_desktop() {
        let value: DeviceType = serde_json::from_str("\"toaster\"").unwrap();
        assert_eq!(value, DeviceType::Desktop);
    }

    #[test]
    fn device_roundtrip_keeps_optional_fields() {
        let json = r#"{
            "alias":"x","version":"2.2","deviceModel":null,"deviceType":"headless",
            "fingerprint":"ABC","port":53317,"protocol":"https","download":true,"announce":true
        }"#;
        let device: Device = serde_json::from_str(json).unwrap();
        assert_eq!(device.device_type, Some(DeviceType::Headless));
        assert_eq!(device.protocol, Protocol::Https);
        assert_eq!(device.announce, Some(true));
        let encoded = serde_json::to_value(&device).unwrap();
        assert_eq!(encoded["port"], 53317);
    }

    #[test]
    fn register_response_omits_port_and_protocol() {
        let device = Device::new("x", 53317, Protocol::Https, "ABC".into());
        let value = serde_json::to_value(device.info()).unwrap();
        assert!(value.get("port").is_none());
        assert!(value.get("protocol").is_none());
        assert!(value.get("announce").is_none());
        assert_eq!(value["download"], false);
    }

    #[test]
    fn file_metadata_accepts_unknown_fields() {
        let json = r#"{"id":"a","fileName":"x","size":1,"fileType":"text/plain","extra":true}"#;
        let file: FileMetadata = serde_json::from_str(json).unwrap();
        assert_eq!(file.size, 1);
        assert!(file.sha256.is_none());
    }

    #[test]
    fn device_validation_bounds_strings() {
        let mut device = Device::new("ok", 53317, Protocol::Https, "ABC".into());
        assert!(device.validate().is_ok());
        device.alias = "x".repeat(129);
        assert!(device.validate().is_err());
        device.alias = "bad\u{1b}]0;x".into();
        assert!(device.validate().is_err());
        device.alias = "ok".into();
        device.fingerprint = "x".repeat(129);
        assert!(device.validate().is_err());
    }

    #[test]
    fn rfc3339_epoch() {
        assert_eq!(format_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_rfc3339(1_700_000_000), "2023-11-14T22:13:20Z");
    }
}
