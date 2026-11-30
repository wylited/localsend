//! Session state, PIN throttling and simple rate limiting.

use std::{
    collections::{BTreeMap, HashMap},
    net::IpAddr,
    time::{Duration, Instant},
};

use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::{config::Pin, model::FileMetadata};

/// Per-file upload state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    /// Waiting for its upload request.
    Pending,
    /// An upload request is in flight.
    InProgress,
    /// Fully received.
    Finished,
    /// Permanently failed.
    Failed,
}

/// One file within an upload session.
#[derive(Debug, Clone)]
pub struct SessionFile {
    /// Metadata announced by the sender.
    pub dto: FileMetadata,
    /// Per-file upload token.
    pub token: String,
    /// Current state.
    pub status: FileStatus,
    /// Number of upload attempts (checksum retries).
    pub attempts: u8,
}

/// An accepted upload session.
#[derive(Debug)]
pub struct UploadSession {
    /// Session id.
    pub id: String,
    /// Sender address.
    pub sender_ip: IpAddr,
    /// Sender alias, for logs and events.
    pub sender_alias: String,
    /// Files by id.
    pub files: BTreeMap<String, SessionFile>,
    /// Last time a request touched this session.
    pub last_activity: Instant,
    /// Cancels a pending decision and in-flight upload bodies.
    pub cancel: CancellationToken,
}

impl UploadSession {
    /// Whether every file reached a terminal state.
    pub fn is_complete(&self) -> bool {
        self.files
            .values()
            .all(|f| matches!(f.status, FileStatus::Finished | FileStatus::Failed))
    }

    /// Mark a file as finished and report whether the session is complete.
    pub fn finish_file(&mut self, file_id: &str, ok: bool) -> bool {
        if let Some(file) = self.files.get_mut(file_id) {
            file.status = if ok {
                FileStatus::Finished
            } else {
                FileStatus::Failed
            };
        }
        self.last_activity = Instant::now();
        self.is_complete()
    }

    /// Reset a file for a checksum retry.
    pub fn retry_file(&mut self, file_id: &str) -> bool {
        if let Some(file) = self.files.get_mut(file_id)
            && file.attempts < 3
        {
            file.status = FileStatus::Pending;
            self.last_activity = Instant::now();
            return true;
        }
        false
    }
}

/// An accepted browser/download session.
#[derive(Debug, Clone)]
pub struct DownloadSession {
    /// Session id.
    pub id: String,
    /// Whether the file list has been accepted.
    pub accepted: bool,
    /// Last access.
    pub last_activity: Instant,
}

#[derive(Debug, Default)]
struct PinAttempts {
    failures: u32,
    blocked_until: Option<Instant>,
    last_seen: Option<Instant>,
}

#[derive(Debug)]
struct Window {
    count: u32,
    start: Instant,
}

/// A fixed-window per-IP rate limiter.
#[derive(Debug)]
pub struct RateLimiter {
    inner: Mutex<HashMap<IpAddr, Window>>,
    limit: u32,
    window: Duration,
}

impl RateLimiter {
    /// Create a limiter allowing `limit` requests per `window` per IP.
    pub fn new(limit: u32, window: Duration) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            limit,
            window,
        }
    }

    /// Return `true` when the request is allowed.
    pub async fn check(&self, ip: IpAddr) -> bool {
        let mut map = self.inner.lock().await;
        let now = Instant::now();
        if map.len() > 1024 {
            map.retain(|_, window| now.duration_since(window.start) < self.window);
        }
        let entry = map.entry(ip).or_insert(Window {
            count: 0,
            start: now,
        });
        if now.duration_since(entry.start) >= self.window {
            entry.count = 0;
            entry.start = now;
        }
        if entry.count >= self.limit {
            return false;
        }
        entry.count += 1;
        true
    }
}

/// Result of checking a PIN.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinCheck {
    /// No PIN configured.
    NotRequired,
    /// PIN accepted.
    Ok,
    /// A PIN is required but none was supplied.
    Required,
    /// The supplied PIN is wrong.
    Invalid,
    /// Too many failures; the caller should be blocked.
    Blocked,
}

/// Per-IP PIN throttling: three failures trigger a cooldown.
#[derive(Debug, Default)]
pub struct PinThrottle {
    inner: Mutex<HashMap<IpAddr, PinAttempts>>,
}

impl PinThrottle {
    /// Check a candidate PIN.
    pub async fn check(&self, pin: Option<&Pin>, ip: IpAddr, candidate: Option<&str>) -> PinCheck {
        let Some(pin) = pin else {
            return PinCheck::NotRequired;
        };
        let mut map = self.inner.lock().await;
        let now = Instant::now();
        if map.len() > 1024 {
            map.retain(|_, entry| {
                entry.blocked_until.is_some_and(|until| until > now)
                    || entry
                        .last_seen
                        .is_some_and(|seen| now.duration_since(seen) < Duration::from_secs(60))
            });
        }
        let entry = map.entry(ip).or_default();
        entry.last_seen = Some(now);
        if let Some(until) = entry.blocked_until {
            if now < until {
                return PinCheck::Blocked;
            }
            entry.failures = 0;
            entry.blocked_until = None;
        }
        match candidate {
            Some(value) if pin.verify(value) => {
                entry.failures = 0;
                PinCheck::Ok
            }
            Some(_) => {
                entry.failures += 1;
                if entry.failures >= 3 {
                    entry.blocked_until = Some(now + Duration::from_secs(60));
                    PinCheck::Blocked
                } else {
                    PinCheck::Invalid
                }
            }
            None => PinCheck::Required,
        }
    }
}

/// Shared session storage.
#[derive(Debug)]
pub struct SessionStore {
    /// The single inbound upload slot.
    pub upload: Mutex<Option<UploadSession>>,
    /// Download sessions keyed by client IP.
    pub downloads: Mutex<HashMap<IpAddr, DownloadSession>>,
    /// PIN throttle.
    pub pins: PinThrottle,
    /// Prepare-upload rate limiter.
    pub prepare: RateLimiter,
    /// Register rate limiter.
    pub register: RateLimiter,
}

impl SessionStore {
    /// Build a store with conservative per-IP limits.
    pub fn new() -> Self {
        Self {
            upload: Mutex::new(None),
            downloads: Mutex::new(HashMap::new()),
            pins: PinThrottle::default(),
            prepare: RateLimiter::new(10, Duration::from_secs(60)),
            register: RateLimiter::new(120, Duration::from_secs(60)),
        }
    }
}

impl SessionStore {
    /// Drop all browser download sessions (after a share or PIN change).
    pub async fn clear_downloads(&self) {
        self.downloads.lock().await.clear();
    }
}

impl Default for SessionStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pin_throttle_blocks_after_three_failures() {
        let pin = Pin::new("1234").unwrap();
        let throttle = PinThrottle::default();
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        assert_eq!(
            throttle.check(Some(&pin), ip, Some("0000")).await,
            PinCheck::Invalid
        );
        assert_eq!(
            throttle.check(Some(&pin), ip, Some("0000")).await,
            PinCheck::Invalid
        );
        assert_eq!(
            throttle.check(Some(&pin), ip, Some("0000")).await,
            PinCheck::Blocked
        );
        assert_eq!(
            throttle.check(Some(&pin), ip, Some("1234")).await,
            PinCheck::Blocked
        );
    }

    #[tokio::test]
    async fn pin_missing_is_required() {
        let pin = Pin::new("1234").unwrap();
        let throttle = PinThrottle::default();
        let ip: IpAddr = "192.0.2.2".parse().unwrap();
        assert_eq!(
            throttle.check(Some(&pin), ip, None).await,
            PinCheck::Required
        );
    }

    #[tokio::test]
    async fn rate_limiter_enforces_window() {
        let limiter = RateLimiter::new(2, Duration::from_secs(60));
        let ip: IpAddr = "192.0.2.3".parse().unwrap();
        assert!(limiter.check(ip).await);
        assert!(limiter.check(ip).await);
        assert!(!limiter.check(ip).await);
    }
}
