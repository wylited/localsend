//! Command-line types, configuration file handling and target parsing.

use std::{
    env, fs,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
};

use clap::{Args, Parser, Subcommand};
use directories::BaseDirs;
use serde::{Deserialize, Serialize};

use crate::error::{CliError, Result};

/// Default LocalSend port.
pub const DEFAULT_PORT: u16 = localsend_core::DEFAULT_PORT;

const CONFIG_APP_DIR: &str = "localsend";
const CONFIG_FILE_NAME: &str = "config.toml";

/// Commented template written on first run.
pub const CONFIG_TEMPLATE: &str = "\
# LocalSend CLI configuration.
#
# Values in this file are defaults for every command. Command line flags take
# precedence, then LOCALSEND_* environment variables, then this file.
# Unknown keys are rejected.
#
# alias = \"my-laptop\"
# port = 53317
# download_dir = \"/home/user/Downloads\"
# pin = \"123456\"
# discovery = true
";

/// The CLI entry point.
#[derive(Debug, Parser)]
#[command(
    name = "localsend",
    version,
    about = "Ergonomic LocalSend command line client",
    long_about = None
)]
pub struct Cli {
    /// Increase log verbosity (repeat for debug output).
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,

    /// Command to run.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Top-level commands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Send files or a text message to a peer.
    Send(SendArgs),
    /// Receive transfers into a directory.
    Receive(ReceiveArgs),
    /// Discover devices on the local network.
    Devices(DevicesArgs),
    /// Show this node's identity and settings.
    Status(StatusArgs),
    /// Share files through a local browser URL.
    Link(LinkArgs),
    /// Read or edit the configuration file.
    Config(ConfigArgs),
    /// Inspect or forget discovered peers.
    Peers(PeersArgs),
}

/// Arguments for `localsend send`.
#[derive(Debug, Args)]
pub struct SendArgs {
    /// Peer alias, fingerprint, or direct address (`ip[:port]`).
    #[arg(long, value_name = "PEER")]
    pub to: String,

    /// Text to send, or `-` to read it from standard input.
    #[arg(long, value_name = "TEXT", conflicts_with = "paths")]
    pub text: Option<String>,

    /// Receive PIN.
    #[arg(long, value_name = "PIN")]
    pub pin: Option<String>,

    /// Send SHA-256 checksums with the files.
    #[arg(long)]
    pub checksum: bool,

    /// Seconds to wait for discovery when `--to` is not an address.
    #[arg(long, value_name = "SECS", default_value_t = 3)]
    pub wait: u64,

    /// Print newline-delimited JSON events instead of a progress bar.
    #[arg(long)]
    pub json: bool,

    /// Files or directories to send.
    #[arg(value_name = "PATH", required_unless_present = "text")]
    pub paths: Vec<PathBuf>,
}

/// Arguments for `localsend receive`.
#[derive(Debug, Args)]
pub struct ReceiveArgs {
    /// Directory to write received files into.
    #[arg(long, value_name = "DIR")]
    pub dir: Option<PathBuf>,

    /// Receive PIN.
    #[arg(long, value_name = "PIN")]
    pub pin: Option<String>,

    /// Exit after one transfer session.
    #[arg(long)]
    pub once: bool,

    /// Accept every transfer without prompting.
    #[arg(long)]
    pub yes: bool,

    /// Print newline-delimited JSON events.
    #[arg(long)]
    pub json: bool,
}

/// Arguments for `localsend devices`.
#[derive(Debug, Args)]
pub struct DevicesArgs {
    /// Seconds to listen for announcements before printing.
    #[arg(long, value_name = "SECS", default_value_t = 2)]
    pub timeout: u64,

    /// Print a JSON array.
    #[arg(long)]
    pub json: bool,

    /// Keep printing whenever the peer table changes.
    #[arg(long)]
    pub watch: bool,
}

/// Arguments for `localsend status`.
#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Print a JSON object.
    #[arg(long)]
    pub json: bool,
}

/// Arguments for `localsend link`.
#[derive(Debug, Args)]
pub struct LinkArgs {
    /// Files or directories to share.
    #[arg(value_name = "PATH", required = true)]
    pub paths: Vec<PathBuf>,

    /// Print the URL as a JSON object.
    #[arg(long)]
    pub json: bool,
}

/// Arguments for `localsend config`.
#[derive(Debug, Args)]
pub struct ConfigArgs {
    /// Configuration operation.
    #[command(subcommand)]
    pub command: ConfigCommand,
}

/// Configuration subcommands.
#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Print the effective value of a key.
    Get {
        /// Key name: alias, port, download_dir, pin, discovery.
        key: String,
    },
    /// Set a key in the configuration file.
    Set {
        /// Key name: alias, port, download_dir, pin, discovery.
        key: String,
        /// New value.
        value: String,
    },
    /// Print the configuration file path.
    Path,
    /// Open the configuration file in $VISUAL/$EDITOR (or vi).
    Edit,
}

/// Arguments for `localsend peers`.
#[derive(Debug, Args)]
pub struct PeersArgs {
    /// Peer operation.
    #[command(subcommand)]
    pub command: PeersCommand,
}

/// Peer subcommands.
#[derive(Debug, Subcommand)]
pub enum PeersCommand {
    /// List peers discovered so far.
    List,
    /// Forget a peer for this process.
    Forget {
        /// Peer fingerprint or alias.
        id: String,
    },
}

/// Keys accepted in the configuration file.
pub const CONFIG_KEYS: [&str; 5] = ["alias", "port", "download_dir", "pin", "discovery"];

/// On-disk configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    /// Device name shown to peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// Listening port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Download directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_dir: Option<PathBuf>,
    /// Receive PIN.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
    /// Whether discovery is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery: Option<bool>,
}

/// Values read from the environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvConfig {
    /// `LOCALSEND_ALIAS`.
    pub alias: Option<String>,
    /// `LOCALSEND_PORT`.
    pub port: Option<u16>,
    /// `LOCALSEND_DOWNLOAD_DIR` or `LOCALSEND_DESTINATION`.
    pub download_dir: Option<PathBuf>,
    /// `LOCALSEND_PIN`.
    pub pin: Option<String>,
    /// `LOCALSEND_DISCOVERY`.
    pub discovery: Option<bool>,
}

impl EnvConfig {
    /// Read the environment.
    pub fn from_env() -> Self {
        Self::from_lookup(|key| env::var(key).ok())
    }

    /// Read from an arbitrary lookup, primarily for tests.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let value = |key: &str| lookup(key).filter(|v| !v.is_empty());

        let download_dir = value("LOCALSEND_DOWNLOAD_DIR")
            .or_else(|| value("LOCALSEND_DESTINATION"))
            .map(PathBuf::from);
        let port = value("LOCALSEND_PORT").and_then(|v| v.trim().parse::<u16>().ok());
        let discovery = value("LOCALSEND_DISCOVERY").and_then(|v| parse_bool(&v));

        Self {
            alias: value("LOCALSEND_ALIAS"),
            port,
            download_dir,
            pin: value("LOCALSEND_PIN"),
            discovery,
        }
    }
}

/// Command-line overrides for configuration values.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overrides {
    /// `--alias` when a command offers it.
    pub alias: Option<String>,
    /// `--port` when a command offers it.
    pub port: Option<u16>,
    /// `--dir`.
    pub download_dir: Option<PathBuf>,
    /// `--pin`.
    pub pin: Option<String>,
}

/// Built-in fallbacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Defaults {
    /// Host name.
    pub alias: String,
    /// `~/Downloads`.
    pub download_dir: PathBuf,
}

/// Effective settings after precedence resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Device name.
    pub alias: String,
    /// Listening port.
    pub port: u16,
    /// Download directory.
    pub download_dir: PathBuf,
    /// Receive PIN.
    pub pin: Option<String>,
    /// Whether discovery is enabled.
    pub discovery: bool,
}

impl Settings {
    /// Load the configuration file, environment and defaults.
    pub fn load(overrides: Overrides) -> Result<Self> {
        let file = load_or_init()?;
        let env = EnvConfig::from_env();
        let defaults = defaults()?;
        let mut settings = Self::resolve(&file, &env, &overrides, &defaults);
        // Config values and `--dir=~/x` are not shell-expanded.
        if let Ok(rest) = settings.download_dir.clone().strip_prefix("~") {
            settings.download_dir = base_dirs()?.home_dir().join(rest);
        }
        Ok(settings)
    }

    /// Resolve precedence: flag > environment > file > defaults.
    pub fn resolve(
        file: &FileConfig,
        env: &EnvConfig,
        overrides: &Overrides,
        defaults: &Defaults,
    ) -> Self {
        let alias = overrides
            .alias
            .clone()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| env.alias.clone().filter(|value| !value.trim().is_empty()))
            .or_else(|| file.alias.clone().filter(|value| !value.trim().is_empty()))
            .unwrap_or_else(|| defaults.alias.clone());

        let port = overrides
            .port
            .or(env.port)
            .or(file.port)
            .unwrap_or(DEFAULT_PORT);

        let download_dir = overrides
            .download_dir
            .clone()
            .filter(|value| !value.as_os_str().is_empty())
            .or_else(|| env.download_dir.clone())
            .or_else(|| file.download_dir.clone())
            .unwrap_or_else(|| defaults.download_dir.clone());

        let pin = overrides
            .pin
            .clone()
            .or_else(|| env.pin.clone())
            .or_else(|| file.pin.clone())
            .filter(|value| !value.is_empty());

        let discovery = env.discovery.or(file.discovery).unwrap_or(true);

        Self {
            alias,
            port,
            download_dir,
            pin,
            discovery,
        }
    }
}

/// Parse a boolean command-line or environment value.
pub fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// A parsed `--to` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedTarget {
    /// A direct socket address.
    Addr(SocketAddr),
    /// A peer fingerprint or alias.
    Peer(String),
}

/// Parse `ip[:port]` as a direct address, anything else as a peer selector.
pub fn parse_target(value: &str) -> ParsedTarget {
    let value = value.trim();
    if let Ok(addr) = value.parse::<SocketAddr>() {
        return ParsedTarget::Addr(addr);
    }
    if let Ok(ip) = value.parse::<IpAddr>() {
        return ParsedTarget::Addr(SocketAddr::new(ip, DEFAULT_PORT));
    }
    if let Some(inner) = value
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        && let Ok(ip) = inner.parse::<IpAddr>()
    {
        return ParsedTarget::Addr(SocketAddr::new(ip, DEFAULT_PORT));
    }
    ParsedTarget::Peer(value.to_owned())
}

fn base_dirs() -> Result<BaseDirs> {
    BaseDirs::new().ok_or_else(|| CliError::runtime("could not determine the home directory"))
}

/// Path of the configuration file.
pub fn config_path() -> Result<PathBuf> {
    Ok(base_dirs()?
        .config_dir()
        .join(CONFIG_APP_DIR)
        .join(CONFIG_FILE_NAME))
}

/// Path of the identity/data directory.
pub fn data_dir() -> Result<PathBuf> {
    Ok(base_dirs()?.data_dir().join(CONFIG_APP_DIR))
}

/// Write the commented template if the configuration file does not exist yet.
pub fn ensure_template(path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    write_private(path, CONFIG_TEMPLATE)?;
    Ok(())
}

/// Write configuration data with owner-only permissions on Unix.
fn write_private(path: &Path, contents: &str) -> Result<()> {
    fs::write(path, contents)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut permissions = fs::metadata(path)?.permissions();
        permissions.set_mode(0o600);
        fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

/// Load the configuration file, creating the template on first run.
pub fn load_or_init() -> Result<FileConfig> {
    let path = config_path()?;
    ensure_template(&path)?;
    let text = fs::read_to_string(&path)?;
    Ok(toml::from_str(&text)?)
}

/// Serialize a configuration file, retaining a short header comment.
pub fn write_config(file: &FileConfig) -> Result<()> {
    let path = config_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut text = String::from("# LocalSend CLI configuration.\n\n");
    text.push_str(&toml::to_string(file)?);
    write_private(&path, &text)?;
    Ok(())
}

/// Built-in defaults, probing the host name and home directory.
pub fn defaults() -> Result<Defaults> {
    let home = base_dirs()?.home_dir().to_path_buf();
    Ok(Defaults {
        alias: default_alias(),
        download_dir: home.join("Downloads"),
    })
}

fn default_alias() -> String {
    if let Some(name) = env::var("HOSTNAME").ok().filter(|v| !v.trim().is_empty()) {
        return name.trim().to_owned();
    }
    if let Ok(raw) = fs::read_to_string("/etc/hostname")
        && let Some(line) = raw.lines().map(str::trim).find(|line| !line.is_empty())
    {
        return line.to_owned();
    }
    if let Ok(output) = std::process::Command::new("uname").arg("-n").output()
        && output.status.success()
        && let Ok(text) = String::from_utf8(output.stdout)
    {
        let name = text.trim();
        if !name.is_empty() {
            return name.to_owned();
        }
    }
    "localsend".to_owned()
}

/// Effective value for `config get`.
pub fn get_key(settings: &Settings, key: &str) -> Result<String> {
    match key {
        "alias" => Ok(settings.alias.clone()),
        "port" => Ok(settings.port.to_string()),
        "download_dir" => Ok(settings.download_dir.display().to_string()),
        "pin" => settings
            .pin
            .clone()
            .ok_or_else(|| CliError::runtime("pin is not set")),
        "discovery" => Ok(settings.discovery.to_string()),
        other => Err(unknown_key(other)),
    }
}

/// Apply `config set` to an in-memory file configuration.
pub fn set_key(file: &mut FileConfig, key: &str, value: &str) -> Result<()> {
    match key {
        "alias" => {
            if value.trim().is_empty() {
                return Err(CliError::usage("alias must not be empty"));
            }
            file.alias = Some(value.to_owned());
        }
        "port" => {
            let port = value
                .trim()
                .parse::<u16>()
                .map_err(|_| CliError::usage(format!("invalid port: {value}")))?;
            file.port = Some(port);
        }
        "download_dir" => {
            if value.is_empty() {
                return Err(CliError::usage("download_dir must not be empty"));
            }
            file.download_dir = Some(PathBuf::from(value));
        }
        "pin" => {
            file.pin = if value.is_empty() {
                None
            } else {
                Some(value.to_owned())
            };
        }
        "discovery" => {
            let discovery = parse_bool(value)
                .ok_or_else(|| CliError::usage(format!("invalid boolean: {value}")))?;
            file.discovery = Some(discovery);
        }
        other => return Err(unknown_key(other)),
    }
    Ok(())
}

fn unknown_key(key: &str) -> CliError {
    CliError::usage(format!(
        "unknown config key '{key}' (expected one of: {})",
        CONFIG_KEYS.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::collections::HashMap;

    fn test_defaults() -> Defaults {
        Defaults {
            alias: "default-host".to_owned(),
            download_dir: PathBuf::from("/default/Downloads"),
        }
    }

    fn test_env(pairs: &[(&str, &str)]) -> EnvConfig {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        EnvConfig::from_lookup(|key| map.get(key).cloned())
    }

    fn full_file() -> FileConfig {
        FileConfig {
            alias: Some("file-host".to_owned()),
            port: Some(1111),
            download_dir: Some(PathBuf::from("/file/Downloads")),
            pin: Some("111111".to_owned()),
            discovery: Some(false),
        }
    }

    #[test]
    fn template_parses_as_empty_config() {
        let file: FileConfig = toml::from_str(CONFIG_TEMPLATE).expect("template is valid toml");
        assert_eq!(file, FileConfig::default());
    }

    #[test]
    fn flags_override_env_file_and_defaults() {
        let env = test_env(&[
            ("LOCALSEND_ALIAS", "env-host"),
            ("LOCALSEND_PORT", "2222"),
            ("LOCALSEND_DOWNLOAD_DIR", "/env/Downloads"),
            ("LOCALSEND_PIN", "222222"),
            ("LOCALSEND_DISCOVERY", "false"),
        ]);
        let overrides = Overrides {
            alias: Some("cli-host".to_owned()),
            port: Some(3333),
            download_dir: Some(PathBuf::from("/cli/Downloads")),
            pin: Some("333333".to_owned()),
        };
        let settings = Settings::resolve(&full_file(), &env, &overrides, &test_defaults());
        assert_eq!(settings.alias, "cli-host");
        assert_eq!(settings.port, 3333);
        assert_eq!(settings.download_dir, PathBuf::from("/cli/Downloads"));
        assert_eq!(settings.pin.as_deref(), Some("333333"));
        assert!(!settings.discovery);
    }

    #[test]
    fn env_overrides_file_and_defaults() {
        let env = test_env(&[
            ("LOCALSEND_ALIAS", "env-host"),
            ("LOCALSEND_PORT", "2222"),
            ("LOCALSEND_DESTINATION", "/env/Downloads"),
            ("LOCALSEND_PIN", "222222"),
        ]);
        let settings =
            Settings::resolve(&full_file(), &env, &Overrides::default(), &test_defaults());
        assert_eq!(settings.alias, "env-host");
        assert_eq!(settings.port, 2222);
        assert_eq!(settings.download_dir, PathBuf::from("/env/Downloads"));
        assert_eq!(settings.pin.as_deref(), Some("222222"));
    }

    #[test]
    fn file_overrides_defaults() {
        let settings = Settings::resolve(
            &full_file(),
            &EnvConfig::default(),
            &Overrides::default(),
            &test_defaults(),
        );
        assert_eq!(settings.alias, "file-host");
        assert_eq!(settings.port, 1111);
        assert_eq!(settings.download_dir, PathBuf::from("/file/Downloads"));
        assert_eq!(settings.pin.as_deref(), Some("111111"));
        assert!(!settings.discovery);
    }

    #[test]
    fn defaults_apply_when_nothing_is_set() {
        let settings = Settings::resolve(
            &FileConfig::default(),
            &EnvConfig::default(),
            &Overrides::default(),
            &test_defaults(),
        );
        assert_eq!(settings.alias, "default-host");
        assert_eq!(settings.port, DEFAULT_PORT);
        assert_eq!(settings.download_dir, PathBuf::from("/default/Downloads"));
        assert_eq!(settings.pin, None);
        assert!(settings.discovery);
    }

    #[test]
    fn empty_env_values_are_ignored() {
        let env = test_env(&[("LOCALSEND_ALIAS", ""), ("LOCALSEND_PIN", "")]);
        let settings = Settings::resolve(
            &FileConfig::default(),
            &env,
            &Overrides::default(),
            &test_defaults(),
        );
        assert_eq!(settings.alias, "default-host");
        assert_eq!(settings.pin, None);
    }

    #[test]
    fn text_and_paths_conflict() {
        let error = Cli::try_parse_from([
            "localsend",
            "send",
            "--to",
            "peer",
            "--text",
            "hi",
            "file.txt",
        ])
        .unwrap_err();
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn send_requires_text_or_path() {
        let error = Cli::try_parse_from(["localsend", "send", "--to", "peer"]).unwrap_err();
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn send_accepts_text_without_paths() {
        let cli = Cli::try_parse_from(["localsend", "send", "--to", "peer", "--text", "hi"])
            .expect("valid command");
        match cli.command {
            Some(Command::Send(args)) => {
                assert_eq!(args.text.as_deref(), Some("hi"));
                assert!(args.paths.is_empty());
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parses_direct_addresses() {
        assert_eq!(
            parse_target("127.0.0.1:9000"),
            ParsedTarget::Addr("127.0.0.1:9000".parse().unwrap())
        );
        assert_eq!(
            parse_target("127.0.0.1"),
            ParsedTarget::Addr(SocketAddr::from(([127, 0, 0, 1], DEFAULT_PORT)))
        );
        assert_eq!(
            parse_target("[::1]:9000"),
            ParsedTarget::Addr("[::1]:9000".parse().unwrap())
        );
        assert_eq!(
            parse_target("::1"),
            ParsedTarget::Addr(SocketAddr::new(
                IpAddr::V6("::1".parse().unwrap()),
                DEFAULT_PORT
            ))
        );
        assert_eq!(
            parse_target("[::1]"),
            ParsedTarget::Addr(SocketAddr::new(
                IpAddr::V6("::1".parse().unwrap()),
                DEFAULT_PORT
            ))
        );
    }

    #[test]
    fn parses_peer_selectors() {
        assert_eq!(
            parse_target("MacBook"),
            ParsedTarget::Peer("MacBook".to_owned())
        );
        assert_eq!(
            parse_target("AB:CD:EF:01"),
            ParsedTarget::Peer("AB:CD:EF:01".to_owned())
        );
        assert_eq!(
            parse_target("  desktop  "),
            ParsedTarget::Peer("desktop".to_owned())
        );
    }

    #[test]
    fn sets_and_reads_config_keys() {
        let mut file = FileConfig::default();
        set_key(&mut file, "alias", "test").unwrap();
        set_key(&mut file, "port", "6000").unwrap();
        set_key(&mut file, "discovery", "no").unwrap();
        set_key(&mut file, "pin", "1234").unwrap();
        assert_eq!(file.alias.as_deref(), Some("test"));
        assert_eq!(file.port, Some(6000));
        assert_eq!(file.discovery, Some(false));
        set_key(&mut file, "pin", "").unwrap();
        assert_eq!(file.pin, None);

        assert!(set_key(&mut file, "port", "nope").is_err());
        assert!(set_key(&mut file, "nope", "x").is_err());

        let settings = Settings::resolve(
            &file,
            &EnvConfig::default(),
            &Overrides::default(),
            &test_defaults(),
        );
        assert_eq!(get_key(&settings, "alias").unwrap(), "test");
        assert_eq!(get_key(&settings, "port").unwrap(), "6000");
        assert_eq!(get_key(&settings, "discovery").unwrap(), "false");
        assert_eq!(get_key(&settings, "pin").unwrap_err().code(), 1);
    }
}
