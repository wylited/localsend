//! Streaming file writes with exact-size and checksum enforcement.

use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

/// Removes a temporary file when dropped, so a cancelled request cannot leave
/// `.part` files behind.
struct TempGuard {
    path: PathBuf,
    armed: bool,
}

impl TempGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::{
    error::SaveError,
    path::{ensure_parent, reserve, sanitize_relative, temp_path},
};

/// Where and how to store one incoming file.
pub struct SaveOptions<'a> {
    /// Download root.
    pub root: &'a Path,
    /// Peer-supplied file name.
    pub file_name: &'a str,
    /// Declared size.
    pub expected_size: u64,
    /// Optional declared checksum (hex).
    pub expected_sha256: Option<&'a str>,
    /// Optional sender timestamps.
    pub modified: Option<&'a str>,
    /// Stall timeout for body frames.
    pub stall_timeout: Duration,
}

/// Outcome of a successful save.
#[derive(Debug)]
pub struct SavedFile {
    /// Final path on disk.
    pub path: PathBuf,
    /// Bytes written.
    pub size: u64,
    /// SHA-256 of the received bytes (lowercase hex).
    pub sha256: String,
}

/// Stream a request body to disk.
///
/// The file is written to a temporary sibling, verified, then atomically
/// renamed onto a freshly reserved name. Existing files are never overwritten.
pub async fn save_body<B>(
    body: B,
    options: SaveOptions<'_>,
    mut progress: impl FnMut(u64),
) -> Result<SavedFile, SaveError>
where
    B: http_body::Body<Data = bytes::Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    let rel =
        sanitize_relative(options.file_name).map_err(|e| SaveError::InvalidPath(e.to_string()))?;
    let root = options.root;
    let parent = ensure_parent(root, &rel).map_err(|e| SaveError::InvalidPath(e.to_string()))?;
    let temp = temp_path(&parent, &rel).map_err(|e| SaveError::InvalidPath(e.to_string()))?;

    let temp_guard = TempGuard::new(temp.clone());
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .await
        .map_err(SaveError::Io)?;

    let mut hasher = Sha256::new();
    let mut written = 0u64;
    let mut body = std::pin::pin!(body);

    loop {
        let frame = match tokio::time::timeout(options.stall_timeout, body.frame()).await {
            Ok(Some(Ok(frame))) => frame,
            Ok(Some(Err(e))) => {
                cleanup(&file, &temp).await;
                return Err(SaveError::Body(e.to_string()));
            }
            Ok(None) => break,
            Err(_) => {
                cleanup(&file, &temp).await;
                return Err(SaveError::Body("stalled".into()));
            }
        };
        if let Some(data) = frame.data_ref() {
            written += data.len() as u64;
            if written > options.expected_size {
                cleanup(&file, &temp).await;
                return Err(SaveError::SizeMismatch {
                    expected: options.expected_size,
                    received: written,
                });
            }
            hasher.update(data);
            if let Err(e) = file.write_all(data).await {
                cleanup(&file, &temp).await;
                return Err(SaveError::Io(e));
            }
            progress(written);
        }
    }

    if let Err(e) = file.flush().await {
        cleanup(&file, &temp).await;
        return Err(SaveError::Io(e));
    }
    drop(file);

    if written != options.expected_size {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(SaveError::SizeMismatch {
            expected: options.expected_size,
            received: written,
        });
    }

    let sha256 = hex_lower(&hasher.finalize());
    if let Some(expected) = options.expected_sha256
        && !sha256.eq_ignore_ascii_case(expected)
    {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(SaveError::ChecksumMismatch);
    }

    let final_path = reserve(&parent, &rel).map_err(|e| SaveError::InvalidPath(e.to_string()))?;
    if let Err(e) = tokio::fs::rename(&temp, &final_path).await {
        let _ = tokio::fs::remove_file(&temp).await;
        let _ = tokio::fs::remove_file(&final_path).await;
        return Err(SaveError::Io(e));
    }
    temp_guard.disarm();

    if let Some(modified) = options.modified.and_then(parse_rfc3339) {
        let file = tokio::fs::File::open(&final_path).await?;
        let std_file = file.into_std().await;
        let _ = tokio::task::spawn_blocking(move || {
            let mut times = std::fs::FileTimes::new().set_modified(modified);
            times = times.set_accessed(SystemTime::now());
            std_file.set_times(times)
        })
        .await;
    }

    Ok(SavedFile {
        path: final_path,
        size: written,
        sha256,
    })
}

async fn cleanup(file: &tokio::fs::File, temp: &Path) {
    let _ = file.set_len(0).await;
    let _ = tokio::fs::remove_file(temp).await;
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Minimal RFC 3339 parser for `YYYY-MM-DDTHH:MM:SSZ`.
fn parse_rfc3339(value: &str) -> Option<SystemTime> {
    let bytes = value.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let year: i64 = value.get(0..4)?.parse().ok()?;
    let month: i64 = value.get(5..7)?.parse().ok()?;
    let day: i64 = value.get(8..10)?.parse().ok()?;
    let hour: u64 = value.get(11..13)?.parse().ok()?;
    let minute: u64 = value.get(14..16)?.parse().ok()?;
    let second: u64 = value.get(17..19)?.parse().ok()?;
    if !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let days = days_from_civil(year, month as u32, day as u32);
    let secs = days
        .checked_mul(86_400)?
        .checked_add((hour * 3600 + minute * 60 + second) as i64)?;
    let secs = u64::try_from(secs).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::Full;

    #[tokio::test]
    async fn saves_and_renames_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let body = Full::new(bytes::Bytes::from_static(b"hello"));
        let saved = save_body(
            body,
            SaveOptions {
                root: dir.path(),
                file_name: "greeting.txt",
                expected_size: 5,
                expected_sha256: None,
                modified: None,
                stall_timeout: Duration::from_secs(5),
            },
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&saved.path).unwrap(), b"hello");
        assert_eq!(saved.sha256.len(), 64);
    }

    #[tokio::test]
    async fn rejects_size_mismatch_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let body = Full::new(bytes::Bytes::from_static(b"hello"));
        let err = save_body(
            body,
            SaveOptions {
                root: dir.path(),
                file_name: "greeting.txt",
                expected_size: 4,
                expected_sha256: None,
                modified: None,
                stall_timeout: Duration::from_secs(5),
            },
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SaveError::SizeMismatch { .. }));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn rejects_checksum_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let body = Full::new(bytes::Bytes::from_static(b"hello"));
        let err = save_body(
            body,
            SaveOptions {
                root: dir.path(),
                file_name: "greeting.txt",
                expected_size: 5,
                expected_sha256: Some("00"),
                modified: None,
                stall_timeout: Duration::from_secs(5),
            },
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SaveError::ChecksumMismatch));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn refuses_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let body = Full::new(bytes::Bytes::from_static(b"x"));
        let err = save_body(
            body,
            SaveOptions {
                root: dir.path(),
                file_name: "../escape.txt",
                expected_size: 1,
                expected_sha256: None,
                modified: None,
                stall_timeout: Duration::from_secs(5),
            },
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SaveError::InvalidPath(_)));
    }

    #[test]
    fn rejects_out_of_range_timestamps() {
        assert!(parse_rfc3339("0000-01-01T00:00:00Z").is_none());
        assert!(parse_rfc3339("1969-12-31T23:59:59Z").is_none());
        assert!(parse_rfc3339("2021-01-01T24:00:00Z").is_none());
        assert!(parse_rfc3339("2021-01-01T12:60:00Z").is_none());
    }

    #[test]
    fn parses_timestamps() {
        let t = parse_rfc3339("2021-01-01T12:34:56Z").unwrap();
        assert_eq!(
            t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs(),
            1_609_504_496
        );
    }
}
