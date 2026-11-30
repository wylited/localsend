//! Runtime paths for the daemon's IPC socket, PID file and persistent data.
//!
//! The control socket lives in `$XDG_RUNTIME_DIR/localsend` when a runtime
//! directory is available, otherwise under
//! `$XDG_STATE_HOME/localsend` or `~/.local/state/localsend`. An explicit
//! `--socket` overrides all of that; the PID file always sits next to the
//! socket.

use std::{
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
};

/// Socket file name.
pub const SOCKET_FILE: &str = "daemon.sock";
/// PID file name, placed next to the socket.
pub const PID_FILE: &str = "daemon.pid";
/// Non-Unix control-port file name.
pub const PORT_FILE: &str = "daemon.port";

/// Paths used by one daemon instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// IPC socket (Unix) or the file containing the TCP port and token.
    pub socket: PathBuf,
    /// PID file next to the socket.
    pub pid: PathBuf,
    /// Non-Unix port/token file.
    #[cfg_attr(unix, allow(dead_code))]
    pub port: PathBuf,
}

impl Paths {
    /// Resolve paths from an optional explicit socket.
    pub fn resolve(explicit_socket: Option<&Path>) -> Self {
        let socket = explicit_socket.map_or_else(default_socket_path, Path::to_path_buf);
        let state_dir = socket
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        Self {
            pid: state_dir.join(PID_FILE),
            port: state_dir.join(PORT_FILE),
            socket,
        }
    }

    /// Directory holding the socket and PID file.
    pub fn state_dir(&self) -> &Path {
        self.socket
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
    }
}

/// Default socket path, based on the process environment.
pub fn default_socket_path() -> PathBuf {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR");
    let home = std::env::var_os("HOME");
    socket_path_for(runtime.as_deref(), home.as_deref(), &std::env::temp_dir())
}

/// Pure socket selection, split out so it can be tested without touching the
/// process environment.
pub fn socket_path_for(
    runtime_dir: Option<&OsStr>,
    home: Option<&OsStr>,
    fallback: &Path,
) -> PathBuf {
    let base = non_empty(runtime_dir)
        .map(Path::to_path_buf)
        .or_else(|| non_empty(home).map(|home| home.join(".local/state")))
        .unwrap_or_else(|| fallback.to_path_buf());
    base.join("localsend").join(SOCKET_FILE)
}

/// Persistent directory holding the device identity.
///
/// Uses the platform data directory, matching the CLI so both front-ends
/// present the same device fingerprint.
pub fn default_data_dir() -> PathBuf {
    directories::BaseDirs::new()
        .map(|dirs| dirs.data_dir().join("localsend"))
        .unwrap_or_else(|| std::env::temp_dir().join("localsend"))
}

/// Expand a leading `~` (config values and `--dir=~/...` are not shell-expanded).
pub fn expand_tilde(path: PathBuf) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => directories::BaseDirs::new()
            .map(|dirs| dirs.home_dir().join(rest))
            .unwrap_or(path),
        Err(_) => path,
    }
}

/// Default receive directory.
pub fn default_download_dir() -> PathBuf {
    match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() => PathBuf::from(home).join("Downloads"),
        _ => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    }
}

/// Best-effort device name for the default alias.
pub fn default_alias() -> String {
    for key in ["HOSTNAME", "HOST", "USER"] {
        if let Some(value) = std::env::var_os(key).filter(|value| !value.is_empty()) {
            return value.to_string_lossy().into_owned();
        }
    }
    "localsend".to_owned()
}

fn non_empty(value: Option<&OsStr>) -> Option<&Path> {
    value
        .map(Path::new)
        .filter(|path| !path.as_os_str().is_empty())
}

/// Create a directory readable only by the owner.
///
/// Existing directories are only tightened when they are the default
/// `localsend` state directory, so an explicit socket under `/tmp` never
/// changes `/tmp`'s mode.
pub async fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    let existed = tokio::fs::metadata(dir).await.is_ok();
    tokio::fs::create_dir_all(dir).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let is_default_dir = dir.file_name() == Some(OsStr::new("localsend"));
        if !existed || is_default_dir {
            tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).await?;
        }
    }
    Ok(())
}

/// Write a file readable only by the owner.
pub async fn write_private_file(path: &Path, contents: &str) -> io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        options.mode(0o600);
    }
    let mut file = options.open(path).await?;
    file.write_all(contents.as_bytes()).await?;
    file.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_prefers_runtime_directory() {
        let path = socket_path_for(
            Some(OsStr::new("/run/user/1000")),
            Some(OsStr::new("/home/user")),
            Path::new("/tmp"),
        );
        assert_eq!(path, PathBuf::from("/run/user/1000/localsend/daemon.sock"));
    }

    #[test]
    fn socket_falls_back_to_home_then_temp() {
        let home = socket_path_for(
            Some(OsStr::new("")),
            Some(OsStr::new("/home/user")),
            Path::new("/tmp"),
        );
        assert_eq!(
            home,
            PathBuf::from("/home/user/.local/state/localsend/daemon.sock")
        );

        let temp = socket_path_for(None, None, Path::new("/tmp"));
        assert_eq!(temp, PathBuf::from("/tmp/localsend/daemon.sock"));
    }

    #[test]
    fn explicit_socket_places_pid_next_to_it() {
        let paths = Paths::resolve(Some(Path::new("/tmp/localsend-test/control.sock")));
        assert_eq!(
            paths.socket,
            PathBuf::from("/tmp/localsend-test/control.sock")
        );
        assert_eq!(paths.pid, PathBuf::from("/tmp/localsend-test/daemon.pid"));
        assert_eq!(paths.state_dir(), Path::new("/tmp/localsend-test"));
    }

    #[test]
    fn relative_socket_uses_current_directory() {
        let paths = Paths::resolve(Some(Path::new("control.sock")));
        assert_eq!(paths.state_dir(), Path::new("."));
        assert_eq!(paths.pid, PathBuf::from("./daemon.pid"));
    }
}
