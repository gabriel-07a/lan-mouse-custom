use crate::capture_test::TestCaptureArgs;
use crate::doctor::DoctorArgs;
use crate::emulation_test::TestEmulationArgs;
use clap::{Parser, Subcommand, ValueEnum};
use notify::{EventKind, RecommendedWatcher, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env::{self, VarError};
use std::fmt::Display;
use std::fs::{self, File};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::{collections::HashSet, io};
use thiserror::Error;
use toml;
use toml_edit::{self, DocumentMut};

use crate::devices::{Device, DeviceSource};
use lan_mouse_cli::CliArgs;
use lan_mouse_ipc::{DEFAULT_PORT, DirectionPolicy, Position};

/// Default sensitivity of the absolute-pointer injection, in percent.
///
/// 100 % maps one pointer count to one logical pixel (screen-relative, so the
/// mapping does not depend on resolution or monitor scale); the mirrored
/// libinput acceleration supplies the velocity-dependent boost.  Lower it for
/// a slower cursor, raise it for a faster one; values are clamped to 10..=500.
pub const DEFAULT_ABSOLUTE_POINTER_SENSITIVITY: u16 = 100;

use input_event::scancode::{
    self,
    Linux::{KeyLeftAlt, KeyLeftCtrl, KeyLeftMeta, KeyLeftShift},
};

use shadow_rs::shadow;

shadow!(build);

/// Local build's 8-byte ASCII short commit hash, suitable for use
/// in [`lan_mouse_proto::ProtoEvent::Hello`]. Pads with `'?'` if
/// shadow_rs returns an unexpected length so the field is always
/// well-formed on the wire.
pub fn local_commit() -> [u8; 8] {
    let bytes = build::SHORT_COMMIT.as_bytes();
    let mut out = [b'?'; 8];
    let n = bytes.len().min(8);
    out[..n].copy_from_slice(&bytes[..n]);
    out
}

const CONFIG_FILE_NAME: &str = "config.toml";
const CERT_FILE_NAME: &str = "lan-mouse.pem";

pub(crate) fn default_path() -> Result<PathBuf, VarError> {
    #[cfg(unix)]
    let default_path = {
        // The XDG spec says relative base directories must be ignored, and a
        // relative XDG_CONFIG_HOME would silently make the config location
        // depend on the current working directory (reset would then refuse to
        // touch it because it is not absolute).
        let xdg_config_home = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .ok_or(VarError::NotPresent)?;
        xdg_config_home.join("lan-mouse")
    };

    #[cfg(not(unix))]
    let default_path = {
        let app_data = env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::var_os("USERPROFILE").map(|home| PathBuf::from(home).join(".config")))
            .ok_or(VarError::NotPresent)?;
        app_data.join("lan-mouse")
    };
    Ok(default_path)
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
struct ConfigToml {
    capture_backend: Option<CaptureBackend>,
    emulation_backend: Option<EmulationBackend>,
    /// sensitivity of input received from peers through the absolute pointer,
    /// in percent (100 = screen-relative 1:1; the mirrored pointer acceleration
    /// supplies the velocity-dependent boost)
    absolute_pointer_sensitivity: Option<u16>,
    port: Option<u16>,
    /// UDP discovery/broadcast port (defaults to 4245)
    discovery_port: Option<u16>,
    release_bind: Option<Vec<scancode::Linux>>,
    /// batch window for pointer motion events in milliseconds (0 disables)
    motion_batch_ms: Option<u64>,
    /// how long a send may wait for a (re)connection before giving up, in ms
    connect_grace_ms: Option<u64>,
    /// clipboard synchronization settings
    clipboard: Option<ClipboardConfig>,
    /// keep Num Lock in sync with connected machines (Caps Lock always is);
    /// defaults to true
    sync_num_lock: Option<bool>,
    /// what a drag (button held) does at the edge to another PC: "hold"
    /// (default) or "cross"
    drag_across: Option<lan_mouse_ipc::DragAcross>,
    /// Windows: send the motion with the system pointer acceleration
    /// ("Enhance pointer precision") instead of raw counts; off by default
    windows_pointer_acceleration: Option<bool>,
    /// keep the Wi-Fi radios of both PCs awake with a tiny constant traffic
    /// while a peer is connected; defaults to true
    keep_wifi_awake: Option<bool>,
    cert_path: Option<PathBuf>,
    clients: Option<Vec<TomlClient>>,
    /// known devices with identity and permission policies (config v2)
    devices: Option<Vec<TomlDevice>>,
    authorized_fingerprints: Option<HashMap<String, String>>,
    /// fingerprints that must never connect again (survives pairing and
    /// address rules), written when a device is revoked; entries may expire
    denied_fingerprints: Option<Vec<TomlDenied>>,
    /// address ranges that may connect without an authorization prompt,
    /// with the permissions granted to devices adopted through them
    address_rules: Option<Vec<TomlAddressRule>>,
    /// legacy full-access address allowlist (still written for older peers)
    trusted_ips: Option<Vec<String>>,
    /// refuse incoming connections entirely (kiosk mode); outgoing links keep
    /// working
    accept_incoming: Option<bool>,
}

#[derive(Clone, Serialize, Deserialize, Debug, Default, Eq, PartialEq)]
struct ClipboardConfig {
    enabled: Option<bool>,
    max_text_bytes: Option<usize>,
    max_html_bytes: Option<usize>,
    max_image_bytes: Option<usize>,
    max_snapshot_bytes: Option<usize>,
    /// copied files and folders (default 64 MiB)
    max_files_bytes: Option<usize>,
}

/// Hard caps for the configurable clipboard limits.
///
/// The platform backends never produce a single representation larger than
/// 16 MiB, while the transfer receiver allocates the whole declared size up
/// front. A hand-edited config value above these caps must not turn a hostile
/// or corrupted clipboard offer into a multi-gigabyte allocation.
const MAX_CLIPBOARD_REPRESENTATION_BYTES: usize = 16 * 1024 * 1024;
const MAX_CLIPBOARD_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;
/// Copied files are received into memory before they are written out.
const MAX_CLIPBOARD_FILES_BYTES: usize = 512 * 1024 * 1024;

impl ClipboardConfig {
    fn limits(&self) -> input_clipboard::Limits {
        let default = input_clipboard::Limits::default();
        input_clipboard::Limits {
            max_text: self
                .max_text_bytes
                .unwrap_or(default.max_text)
                .min(MAX_CLIPBOARD_REPRESENTATION_BYTES),
            max_html: self
                .max_html_bytes
                .unwrap_or(default.max_html)
                .min(MAX_CLIPBOARD_REPRESENTATION_BYTES),
            max_image: self
                .max_image_bytes
                .unwrap_or(default.max_image)
                .min(MAX_CLIPBOARD_REPRESENTATION_BYTES),
            max_snapshot: self
                .max_snapshot_bytes
                .unwrap_or(default.max_snapshot)
                .min(MAX_CLIPBOARD_SNAPSHOT_BYTES),
            max_files: self
                .max_files_bytes
                .unwrap_or(default.max_files)
                .min(MAX_CLIPBOARD_FILES_BYTES),
        }
    }

    fn enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, Eq, PartialEq)]
struct TomlClient {
    hostname: Option<String>,
    host_name: Option<String>,
    ips: Option<Vec<IpAddr>>,
    port: Option<u16>,
    position: Option<Position>,
    activate_on_startup: Option<bool>,
    enter_hook: Option<String>,
    leave_hook: Option<String>,
    /// motion scale in percent (100 = unchanged)
    sensitivity: Option<u16>,
    /// pinned SHA-256 fingerprint of the peer certificate
    fingerprint: Option<String>,
    /// how a crossing point maps onto this client's edge (proportional when
    /// absent)
    edge_mapping: Option<lan_mouse_ipc::EdgeMapping>,
    /// when the placement (position, edge_mapping) was last set, Unix ms
    placement_changed_at: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
struct TomlDirectionPolicy {
    #[serde(default)]
    allowed: bool,
    #[serde(default)]
    capabilities: u8,
}

impl From<TomlDirectionPolicy> for DirectionPolicy {
    fn from(policy: TomlDirectionPolicy) -> Self {
        Self {
            allowed: policy.allowed,
            capabilities: lan_mouse_ipc::Capabilities(policy.capabilities),
        }
    }
}

impl From<DirectionPolicy> for TomlDirectionPolicy {
    fn from(policy: DirectionPolicy) -> Self {
        Self {
            allowed: policy.allowed,
            capabilities: policy.capabilities.0,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
struct TomlDevice {
    fingerprint: String,
    name: String,
    #[serde(default)]
    incoming: Option<TomlDirectionPolicy>,
    #[serde(default)]
    outgoing: Option<TomlDirectionPolicy>,
    #[serde(default)]
    source: Option<String>,
}

impl From<TomlDevice> for Device {
    fn from(device: TomlDevice) -> Self {
        Self {
            fingerprint: device.fingerprint,
            name: device.name,
            incoming: device.incoming.map(Into::into).unwrap_or_default(),
            outgoing: device.outgoing.map(Into::into).unwrap_or_default(),
            source: device
                .source
                .as_deref()
                .map(DeviceSource::parse)
                .unwrap_or_default(),
        }
    }
}

impl From<Device> for TomlDevice {
    fn from(device: Device) -> Self {
        Self {
            fingerprint: device.fingerprint,
            name: device.name,
            incoming: Some(device.incoming.into()),
            outgoing: Some(device.outgoing.into()),
            source: Some(device.source.as_str().to_string()),
        }
    }
}

/// A revoked fingerprint on disk.
///
/// The old format was a plain string list; both shapes are accepted so
/// existing configs keep working, and permanent entries are still written as
/// plain strings for older binaries.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(untagged)]
enum TomlDenied {
    Plain(String),
    Detailed {
        fingerprint: String,
        #[serde(default)]
        expires: Option<u64>,
        #[serde(default)]
        reason: Option<String>,
    },
}

impl TomlDenied {
    fn into_record(self) -> Option<crate::devices::DeniedRecord> {
        let (fingerprint, expires, reason) = match self {
            Self::Plain(fingerprint) => (fingerprint, None, None),
            Self::Detailed {
                fingerprint,
                expires,
                reason,
            } => (fingerprint, expires, reason),
        };
        match crate::crypto::normalize_fingerprint(&fingerprint) {
            Some(fingerprint) => Some(crate::devices::DeniedRecord::until(
                fingerprint,
                expires,
                reason,
            )),
            None => {
                log::warn!("ignoring malformed denied fingerprint: {fingerprint}");
                None
            }
        }
    }
}

impl From<crate::devices::DeniedRecord> for TomlDenied {
    fn from(record: crate::devices::DeniedRecord) -> Self {
        if record.expires.is_none() && record.reason.is_none() {
            Self::Plain(record.fingerprint)
        } else {
            Self::Detailed {
                fingerprint: record.fingerprint,
                expires: record.expires,
                reason: record.reason,
            }
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
struct TomlAddressRule {
    address: String,
    #[serde(default)]
    incoming: Option<TomlDirectionPolicy>,
    #[serde(default)]
    outgoing: Option<TomlDirectionPolicy>,
}

impl TomlAddressRule {
    fn into_rule(self) -> Option<crate::trusted::AddressRule> {
        let net = match crate::trusted::TrustedNet::parse(&self.address) {
            Some(net) => net,
            None => {
                log::warn!("ignoring malformed address rule: {}", self.address);
                return None;
            }
        };
        Some(crate::trusted::AddressRule::new(
            net,
            self.incoming
                .map(Into::into)
                .unwrap_or_else(lan_mouse_ipc::DirectionPolicy::allow_all),
            self.outgoing
                .map(Into::into)
                .unwrap_or_else(lan_mouse_ipc::DirectionPolicy::allow_all),
        ))
    }
}

impl From<&crate::trusted::AddressRule> for TomlAddressRule {
    fn from(rule: &crate::trusted::AddressRule) -> Self {
        Self {
            address: rule.net.to_string(),
            incoming: Some(rule.incoming.into()),
            outgoing: Some(rule.outgoing.into()),
        }
    }
}

impl ConfigToml {
    fn new(path: &Path) -> Result<ConfigToml, ConfigError> {
        let config = fs::read_to_string(path)?;
        Ok(toml::from_str::<_>(&config)?)
    }
}

#[derive(Parser, Debug)]
#[command(author, version=build::CLAP_LONG_VERSION, about, long_about = None)]
struct Args {
    /// the listen port for lan-mouse
    #[arg(short, long)]
    port: Option<u16>,

    /// non-default config file location
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// batch window for pointer motion events in milliseconds (0 disables)
    #[arg(long)]
    motion_batch_ms: Option<u64>,

    /// how long an input event may wait for a (re)connection before the
    /// capture is released, in milliseconds (0 disables the grace period)
    #[arg(long)]
    connect_grace_ms: Option<u64>,

    /// disable clipboard synchronization
    #[arg(long)]
    no_clipboard: bool,

    /// capture backend override
    #[arg(long)]
    capture_backend: Option<CaptureBackend>,

    /// emulation backend override
    #[arg(long)]
    emulation_backend: Option<EmulationBackend>,

    /// path to non-default certificate location
    #[arg(long)]
    cert_path: Option<PathBuf>,

    /// move this user's stored devices, permissions, certificates, audit log
    /// and portal consent tokens to a timestamped backup (reversible), then
    /// exit; use --purge to delete them permanently instead
    #[arg(long)]
    reset_config: bool,

    /// with `--reset-config`: only print the paths that would be moved/removed
    #[arg(long, requires = "reset_config")]
    dry_run: bool,

    /// with `--reset-config`: permanently delete the data instead of moving it
    /// to a `lan-mouse.bak-*` backup
    #[arg(long, requires = "reset_config")]
    purge: bool,

    /// subcommands
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Clone, Debug, Eq, PartialEq)]
pub enum Command {
    /// test input emulation
    TestEmulation(TestEmulationArgs),
    /// test input capture
    TestCapture(TestCaptureArgs),
    /// Lan Mouse commandline interface
    Cli(CliArgs),
    /// diagnose input backends, config and connectivity
    Doctor(DoctorArgs),
    /// run in daemon mode
    Daemon,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
pub enum CaptureBackend {
    #[cfg(libei_capture)]
    #[serde(rename = "input-capture-portal")]
    InputCapturePortal,
    #[cfg(layer_shell_capture)]
    #[serde(rename = "layer-shell")]
    LayerShell,
    #[cfg(x11_capture)]
    #[serde(rename = "x11")]
    X11,
    #[cfg(windows)]
    #[serde(rename = "windows")]
    Windows,
    #[cfg(target_os = "macos")]
    #[serde(rename = "macos")]
    MacOs,
    #[serde(rename = "dummy")]
    Dummy,
}

impl Display for CaptureBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(libei_capture)]
            CaptureBackend::InputCapturePortal => write!(f, "input-capture-portal"),
            #[cfg(layer_shell_capture)]
            CaptureBackend::LayerShell => write!(f, "layer-shell"),
            #[cfg(x11_capture)]
            CaptureBackend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            CaptureBackend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            CaptureBackend::MacOs => write!(f, "MacOS"),
            CaptureBackend::Dummy => write!(f, "dummy"),
        }
    }
}

impl From<CaptureBackend> for input_capture::Backend {
    fn from(backend: CaptureBackend) -> Self {
        match backend {
            #[cfg(libei_capture)]
            CaptureBackend::InputCapturePortal => Self::InputCapturePortal,
            #[cfg(layer_shell_capture)]
            CaptureBackend::LayerShell => Self::LayerShell,
            #[cfg(x11_capture)]
            CaptureBackend::X11 => Self::X11,
            #[cfg(windows)]
            CaptureBackend::Windows => Self::Windows,
            #[cfg(target_os = "macos")]
            CaptureBackend::MacOs => Self::MacOs,
            CaptureBackend::Dummy => Self::Dummy,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
pub enum EmulationBackend {
    #[cfg(wlroots_emulation)]
    #[serde(rename = "wlroots")]
    Wlroots,
    #[cfg(libei_emulation)]
    #[serde(rename = "libei")]
    Libei,
    #[cfg(rdp_emulation)]
    #[serde(rename = "xdp")]
    Xdp,
    #[cfg(x11_emulation)]
    #[serde(rename = "x11")]
    X11,
    #[cfg(windows)]
    #[serde(rename = "windows")]
    Windows,
    #[cfg(target_os = "macos")]
    #[serde(rename = "macos")]
    MacOs,
    #[serde(rename = "dummy")]
    Dummy,
}

impl From<EmulationBackend> for input_emulation::Backend {
    fn from(backend: EmulationBackend) -> Self {
        match backend {
            #[cfg(wlroots_emulation)]
            EmulationBackend::Wlroots => Self::Wlroots,
            #[cfg(libei_emulation)]
            EmulationBackend::Libei => Self::Libei,
            #[cfg(rdp_emulation)]
            EmulationBackend::Xdp => Self::Xdp,
            #[cfg(x11_emulation)]
            EmulationBackend::X11 => Self::X11,
            #[cfg(windows)]
            EmulationBackend::Windows => Self::Windows,
            #[cfg(target_os = "macos")]
            EmulationBackend::MacOs => Self::MacOs,
            EmulationBackend::Dummy => Self::Dummy,
        }
    }
}

impl Display for EmulationBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(wlroots_emulation)]
            EmulationBackend::Wlroots => write!(f, "wlroots"),
            #[cfg(libei_emulation)]
            EmulationBackend::Libei => write!(f, "libei"),
            #[cfg(rdp_emulation)]
            EmulationBackend::Xdp => write!(f, "xdg-desktop-portal"),
            #[cfg(x11_emulation)]
            EmulationBackend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            EmulationBackend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            EmulationBackend::MacOs => write!(f, "macos"),
            EmulationBackend::Dummy => write!(f, "dummy"),
        }
    }
}

#[derive(Debug)]
pub struct Config {
    /// command line arguments
    args: Args,
    /// path to the certificate file used
    cert_path: PathBuf,
    /// path to the config file used
    config_path: PathBuf,
    /// path to config directory (parent of above)
    config_dir: PathBuf,
    /// the (optional) toml config and it's path
    config_toml: Option<ConfigToml>,
    /// Parse error of config.toml at startup, if it could not be loaded.
    /// Reported by the doctor and exposed to the frontends instead of silently
    /// running with defaults that look like a pristine installation.
    load_error: Option<String>,
    // filesystem watcher
    watcher: notify::RecommendedWatcher,
    // channel for filesystem events
    watch_rx: tokio::sync::mpsc::Receiver<Result<notify::Event, notify::Error>>,
}

pub struct ConfigClient {
    pub ips: HashSet<IpAddr>,
    pub hostname: Option<String>,
    pub port: u16,
    pub pos: Position,
    pub active: bool,
    pub enter_hook: Option<String>,
    pub leave_hook: Option<String>,
    /// motion scale in percent (100 = unchanged)
    pub sensitivity: u16,
    /// pinned SHA-256 fingerprint of the peer certificate, if known
    pub fingerprint: Option<String>,
    /// how a crossing point maps onto this client's edge
    pub edge_mapping: lan_mouse_ipc::EdgeMapping,
    /// when the placement was last set (Unix ms)
    pub placement_changed_at: Option<u64>,
}

impl From<TomlClient> for ConfigClient {
    fn from(toml: TomlClient) -> Self {
        let active = toml.activate_on_startup.unwrap_or(false);
        let enter_hook = toml.enter_hook;
        let leave_hook = toml.leave_hook;
        let sensitivity = toml.sensitivity.unwrap_or(100).clamp(10, 500);
        let hostname = toml.hostname;
        let ips = HashSet::from_iter(toml.ips.into_iter().flatten());
        let port = toml.port.unwrap_or(DEFAULT_PORT);
        let pos = toml.position.unwrap_or_default();
        let fingerprint = toml.fingerprint.and_then(|fp| {
            let normalized = crate::crypto::normalize_fingerprint(&fp);
            if normalized.is_none() {
                log::warn!("ignoring malformed fingerprint in config: {fp}");
            }
            normalized
        });
        Self {
            ips,
            hostname,
            port,
            pos,
            active,
            enter_hook,
            leave_hook,
            sensitivity,
            fingerprint,
            edge_mapping: toml.edge_mapping.unwrap_or_default(),
            placement_changed_at: toml.placement_changed_at,
        }
    }
}

impl From<ConfigClient> for TomlClient {
    fn from(client: ConfigClient) -> Self {
        let hostname = client.hostname;
        let host_name = None;
        let mut ips = client.ips.into_iter().collect::<Vec<_>>();
        ips.sort();
        let ips = Some(ips);
        let port = if client.port == DEFAULT_PORT {
            None
        } else {
            Some(client.port)
        };
        let position = Some(client.pos);
        let activate_on_startup = if client.active { Some(true) } else { None };
        let enter_hook = client.enter_hook;
        let leave_hook = client.leave_hook;
        let sensitivity = if client.sensitivity == 100 {
            None
        } else {
            Some(client.sensitivity)
        };
        let fingerprint = client.fingerprint;
        let edge_mapping = (client.edge_mapping != lan_mouse_ipc::EdgeMapping::default())
            .then_some(client.edge_mapping);
        Self {
            hostname,
            host_name,
            ips,
            port,
            position,
            activate_on_startup,
            enter_hook,
            leave_hook,
            sensitivity,
            fingerprint,
            edge_mapping,
            placement_changed_at: client.placement_changed_at,
        }
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error(transparent)]
    Toml(#[from] toml::de::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Var(#[from] VarError),
    #[error(transparent)]
    Watcher(#[from] notify::Error),
}

const DEFAULT_RELEASE_KEYS: [scancode::Linux; 4] =
    [KeyLeftCtrl, KeyLeftShift, KeyLeftMeta, KeyLeftAlt];

/// Default batching window for pointer motion events. 2 ms caps the
/// motion packet rate at ~500/s while staying below the latency of a
/// typical wireless mouse. `0` disables coalescing.
const DEFAULT_MOTION_BATCH_MS: u64 = 2;

/// How long a single input event may block on a broken connection before
/// the capture is released. Keeps the grab during short Wi-Fi hiccups
/// instead of bouncing the cursor back to the local screen immediately.
const DEFAULT_CONNECT_GRACE_MS: u64 = 400;

/// Load config.toml, backing up an unparsable file.
///
/// Returning defaults for a corrupt file keeps the service startable, but the
/// next save would overwrite whatever the user could still repair by hand, so
/// the raw bytes are copied to a sibling config.toml.corrupt-<timestamp> file
/// first. The original is left untouched.
fn load_config(path: &Path) -> (Option<ConfigToml>, Option<String>) {
    match ConfigToml::new(path) {
        Ok(config) => (Some(config), None),
        Err(e) => {
            let message = e.to_string();
            log::warn!("{path:?}: {message}");
            log::warn!("Continuing without config file ...");
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs())
                .unwrap_or_default();
            if let Some(backup) = backup_corrupt_config(path, timestamp) {
                log::warn!(
                    "the unparsable config was backed up to {backup:?}; the original file is kept"
                );
            }
            (None, Some(message))
        }
    }
}

/// Copy an unparsable config file to a timestamped sibling.
///
/// A numeric suffix keeps repeated starts in the same second from overwriting
/// an earlier backup.
fn backup_corrupt_config(path: &Path, timestamp: u64) -> Option<PathBuf> {
    if !path.is_file() {
        return None;
    }
    let parent = path.parent()?;
    let base = format!("{CONFIG_FILE_NAME}.corrupt-{timestamp}");
    let mut candidate = parent.join(&base);
    let mut suffix = 1u32;
    while candidate.exists() {
        candidate = parent.join(format!("{base}-{suffix}"));
        suffix = suffix.checked_add(1)?;
    }
    match fs::copy(path, &candidate) {
        Ok(_) => Some(candidate),
        Err(e) => {
            log::warn!("could not back up the unparsable config: {e}");
            None
        }
    }
}

/// Atomically replace the config file.
///
/// The new contents are written to a sibling temporary file and renamed over
/// the destination, so a crash, full disk or power loss can never leave a
/// truncated config behind (which would make the next start fall back to
/// defaults and lose every configured device on the following save).
fn write_config_atomic(path: &Path, contents: &str) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the config path has no parent directory",
        )
    })?;
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(CONFIG_FILE_NAME);
    let tmp = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));
    let result = (|| -> io::Result<()> {
        let mut file = File::create(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Keep the mode of the file being replaced; a new file gets the
            // usual 0644 (the private key lives in its own certificate file).
            let mode = fs::metadata(path)
                .map(|meta| meta.permissions().mode())
                .unwrap_or(0o644);
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        // Best effort: make the rename itself durable.
        #[cfg(unix)]
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Whether one config-file client entry asks for an automatic connection on
/// startup.
///
/// Only the explicit activate_on_startup flag counts: the runtime active state
/// is deliberately never persisted, so quitting/crashing while connected
/// cannot make the next start reconnect by itself.
fn client_requests_startup(
    client: &TomlClient,
    fingerprint: Option<&str>,
    hostname: Option<&str>,
    ips: &HashSet<IpAddr>,
) -> bool {
    let fingerprint_matches = match (client.fingerprint.as_deref(), fingerprint) {
        (Some(configured), Some(current)) => crate::crypto::normalize_fingerprint(configured)
            .is_some_and(|normalized| normalized.eq_ignore_ascii_case(current)),
        _ => false,
    };
    let hostname_matches = hostname.is_some_and(|current| {
        client.hostname.as_deref() == Some(current) || client.host_name.as_deref() == Some(current)
    });
    let ip_matches = client
        .ips
        .as_ref()
        .is_some_and(|configured_ips| configured_ips.iter().any(|ip| ips.contains(ip)));
    (fingerprint_matches || hostname_matches || ip_matches)
        && client.activate_on_startup.unwrap_or(false)
}

impl Config {
    pub fn new() -> Result<Self, ConfigError> {
        let args = Args::parse();

        // `--reset-config` must run before any filesystem setup: it must not
        // create the config directory it is about to remove (or just cleared).
        if args.reset_config {
            match crate::reset::run(crate::reset::ResetOptions {
                dry_run: args.dry_run,
                purge: args.purge,
            }) {
                Ok(()) => std::process::exit(0),
                Err(error) => {
                    eprintln!("lan-mouse: {error}");
                    std::process::exit(1);
                }
            }
        }

        // --config <file> overrules default location. Resolve a relative path
        // now: the watcher and the atomic replace both need an absolute path
        // (and watching an empty parent directory fails on every platform).
        let config_path = match args.config.clone() {
            Some(path) if path.is_relative() => env::current_dir()?.join(path),
            Some(path) => path,
            None => default_path()?.join(CONFIG_FILE_NAME),
        };
        // A user-supplied --config value like "/" has no parent; report it as
        // an invalid path instead of panicking.
        let config_dir = config_path
            .parent()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid config path: {}", config_path.display()),
                )
            })?
            .to_path_buf();

        // Ensure the config directory exists and write a default config file
        // if none is present. Runs on every Config::new(), regardless of which
        // entry path (GUI main, spawned daemon, CLI, test commands) we're on,
        // so a fresh Mac never hits "No such file or directory" on config.toml
        // and notify::Watcher (which requires the dir to exist on macOS
        // FSEvents and some Linux backends) has a concrete path to watch.
        fs::create_dir_all(&config_dir)?;
        if !config_path.exists() {
            let default_toml = toml::to_string_pretty(&ConfigToml::default())
                .expect("default ConfigToml serialization cannot fail");
            fs::write(&config_path, default_toml)?;
        }

        let (config_toml, load_error) = load_config(&config_path);

        // --cert-path <file> overrules default location; a relative path in
        // the config file is resolved against the config directory so the
        // certificate does not depend on the daemon's working directory.
        let cert_path = match args.cert_path.clone() {
            Some(path) if path.is_relative() => env::current_dir()?.join(path),
            Some(path) => path,
            None => config_toml
                .as_ref()
                .and_then(|c| c.cert_path.clone())
                .map(|path| {
                    if path.is_relative() {
                        config_dir.join(path)
                    } else {
                        path
                    }
                })
                .unwrap_or(default_path()?.join(CERT_FILE_NAME)),
        };

        let (tx, watch_rx) = tokio::sync::mpsc::channel(16);
        let watcher = RecommendedWatcher::new(
            move |res| {
                let _ = tx.blocking_send(res);
            },
            notify::Config::default(),
        )?;
        let mut config = Config {
            args,
            cert_path,
            config_path,
            config_dir,
            config_toml,
            load_error,
            watcher,
            watch_rx,
        };
        config.watch()?;
        Ok(config)
    }

    /// Load `config_path` without parsing the command line (the test binary's
    /// own arguments are not lan-mouse arguments). The certificate lives next
    /// to the config file, so every instance gets its own identity.
    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn load_for_test(config_path: &Path) -> Result<Self, ConfigError> {
        let config_dir = config_path
            .parent()
            .expect("test config has a parent directory")
            .to_path_buf();
        let (config_toml, load_error) = load_config(config_path);
        let (tx, watch_rx) = tokio::sync::mpsc::channel(16);
        let watcher = RecommendedWatcher::new(
            move |res| {
                let _ = tx.blocking_send(res);
            },
            notify::Config::default(),
        )?;
        let mut config = Config {
            args: Args::parse_from(["lan-mouse"]),
            cert_path: config_dir.join(CERT_FILE_NAME),
            config_path: config_path.to_path_buf(),
            config_dir,
            config_toml,
            load_error,
            watcher,
            watch_rx,
        };
        config.watch()?;
        Ok(config)
    }

    fn watch(&mut self) -> Result<(), notify::Error> {
        self.watcher
            .watch(&self.config_dir, notify::RecursiveMode::NonRecursive)?;
        Ok(())
    }

    fn unwatch(&mut self) -> Result<(), notify::Error> {
        self.watcher.unwatch(&self.config_dir)?;
        Ok(())
    }

    pub async fn changed(&mut self) -> Result<(), notify::Error> {
        loop {
            let Some(event) = self.watch_rx.recv().await else {
                // The watcher is gone; without it no change can be detected.
                log::debug!("config watcher channel closed");
                return Ok(());
            };
            let event = match event {
                Ok(event) => event,
                Err(e) => {
                    log::warn!("config watcher error: {e}");
                    continue;
                }
            };
            // Compare by file name: the watcher only covers the config
            // directory (non-recursive) and the atomic-write temp file has a
            // different name, so this cannot match an unrelated file. Exact
            // path equality is unreliable across platforms (short/long paths,
            // case, prefix forms).
            let config_name = self.config_path.file_name();
            let relevant_path = event
                .paths
                .iter()
                .any(|path| path.file_name() == config_name);
            // Accept every Modify flavour: Windows reports writes as
            // Modify(Any)/Data while editors that save atomically report
            // Create/Name events. The content comparison in read_from_disk
            // keeps our own saves from triggering a reload.
            if !relevant_path
                || !matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                )
            {
                continue;
            }
            // Editors save by replacing the file, so the Remove event can be
            // delivered before the new file exists. Treat that as a transient
            // condition: reporting it would make the service tear down and
            // re-create every client for a config that did not actually change.
            match self.read_from_disk() {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    log::debug!("config file is being replaced: {e}");
                }
                Err(e) => log::warn!("could not re-read the config file: {e}"),
            }
        }
    }

    /// the command to run
    pub fn command(&self) -> Option<Command> {
        self.args.command.clone()
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// public key fingerprints authorized for connection
    /// addresses (IP or CIDR) allowed to connect without a prompt
    pub fn trusted_ips(&self) -> Vec<String> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.trusted_ips.clone())
            .unwrap_or_default()
    }

    pub fn authorized_fingerprints(&self) -> HashMap<String, String> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.authorized_fingerprints.clone())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(fp, description)| {
                // Canonical form: a fingerprint written by hand with different
                // casing/spacing must still match the one from the handshake.
                let normalized = crate::crypto::normalize_fingerprint(&fp);
                if normalized.is_none() && !fp.is_empty() {
                    log::warn!("ignoring malformed authorized fingerprint: {fp}");
                }
                normalized.map(|fp| (fp, description))
            })
            .collect()
    }

    /// Known devices with their permission policies.
    ///
    /// Configs without a `[[devices]]` table (everything written before the
    /// permission model existed) are migrated in memory so old installs keep
    /// working: every authorized fingerprint becomes a device with full
    /// access in both directions (the previous behavior), and links that
    /// carry a pinned fingerprint but are not authorized become
    /// outgoing-only devices.
    pub(crate) fn devices(&self) -> Vec<Device> {
        if let Some(devices) = self
            .config_toml
            .as_ref()
            .and_then(|config| config.devices.clone())
        {
            return devices
                .into_iter()
                .filter_map(|device| {
                    let normalized = crate::crypto::normalize_fingerprint(&device.fingerprint);
                    if normalized.is_none() {
                        log::warn!(
                            "ignoring device with malformed fingerprint: {}",
                            device.fingerprint
                        );
                    }
                    normalized.map(|fingerprint| Device {
                        fingerprint,
                        name: device.name,
                        incoming: device.incoming.map(Into::into).unwrap_or_default(),
                        outgoing: device.outgoing.map(Into::into).unwrap_or_default(),
                        source: device
                            .source
                            .as_deref()
                            .map(DeviceSource::parse)
                            .unwrap_or_default(),
                    })
                })
                .collect();
        }

        // Legacy migration.
        let mut devices: HashMap<String, Device> = HashMap::new();
        for (fingerprint, name) in self.authorized_fingerprints() {
            devices.insert(
                fingerprint.clone(),
                Device {
                    fingerprint,
                    name,
                    incoming: DirectionPolicy::allow_all(),
                    outgoing: DirectionPolicy::allow_all(),
                    source: DeviceSource::Legacy,
                },
            );
        }
        for client in self.clients() {
            let Some(fingerprint) = client.fingerprint else {
                continue;
            };
            let name = client
                .hostname
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| fingerprint.clone());
            devices.entry(fingerprint.clone()).or_insert(Device {
                fingerprint,
                name,
                // Not in `authorized_fingerprints`: the peer cannot connect
                // inbound, but this machine may still control it.
                incoming: DirectionPolicy::deny(),
                outgoing: DirectionPolicy::allow_all(),
                source: DeviceSource::Legacy,
            });
        }
        let mut devices = devices.into_values().collect::<Vec<_>>();
        devices.sort_by(|a, b| a.fingerprint.cmp(&b.fingerprint));
        devices
    }

    /// Persist the device table (config v2).
    pub(crate) fn set_devices(&mut self, devices: Vec<Device>) {
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        let mut devices = devices;
        devices.sort_by(|a, b| a.fingerprint.cmp(&b.fingerprint));
        self.config_toml.as_mut().expect("config").devices =
            Some(devices.into_iter().map(TomlDevice::from).collect());
    }

    /// Revoked fingerprints with their optional expiry.
    pub(crate) fn denied_devices(&self) -> Vec<crate::devices::DeniedRecord> {
        self.config_toml
            .as_ref()
            .and_then(|config| config.denied_fingerprints.clone())
            .unwrap_or_default()
            .into_iter()
            .filter_map(TomlDenied::into_record)
            .collect()
    }

    /// Auto-authorizing address rules with their permission policies.
    ///
    /// Configs that predate the permission model only have `trusted_ips`;
    /// those become full-access rules so the previous behavior is kept.
    pub(crate) fn address_rules(&self) -> Vec<crate::trusted::AddressRule> {
        if let Some(rules) = self
            .config_toml
            .as_ref()
            .and_then(|config| config.address_rules.clone())
        {
            return rules
                .into_iter()
                .filter_map(TomlAddressRule::into_rule)
                .collect();
        }
        crate::trusted::legacy_rules(&self.trusted_ips())
    }

    /// Persist the address rules.
    ///
    /// `trusted_ips` is dual-written for older binaries, which only know the
    /// full-access allowlist and ignore `[[address_rules]]`.
    pub(crate) fn set_address_rules(&mut self, rules: Vec<crate::trusted::AddressRule>) {
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        let legacy = rules.iter().map(|rule| rule.net.to_string()).collect();
        {
            let config = self.config_toml.as_mut().expect("config");
            config.address_rules =
                (!rules.is_empty()).then(|| rules.iter().map(TomlAddressRule::from).collect());
        }
        self.set_trusted_ips(legacy);
    }

    /// path to certificate
    pub fn cert_path(&self) -> &Path {
        &self.cert_path
    }

    /// optional input-capture backend override
    pub fn capture_backend(&self) -> Option<CaptureBackend> {
        self.args
            .capture_backend
            .or(self.config_toml.as_ref().and_then(|c| c.capture_backend))
    }

    /// optional input-emulation backend override
    pub fn emulation_backend(&self) -> Option<EmulationBackend> {
        self.args
            .emulation_backend
            .or(self.config_toml.as_ref().and_then(|c| c.emulation_backend))
    }

    /// Whether incoming connections/control are accepted at all.
    ///
    /// `false` is the kiosk mode: this machine can still drive the peers it is
    /// configured for, but nobody can connect to it or control it.
    pub fn accept_incoming(&self) -> bool {
        self.config_toml
            .as_ref()
            .and_then(|config| config.accept_incoming)
            .unwrap_or(true)
    }

    /// the port to use (initially)
    pub fn port(&self) -> u16 {
        self.args
            .port
            .or(self.config_toml.as_ref().and_then(|c| c.port))
            .unwrap_or(DEFAULT_PORT)
    }

    /// Sensitivity of input received from peers through the absolute pointer,
    /// in percent. 100 = screen-relative 1:1 (mirrored acceleration adds the
    /// speed-dependent boost).
    pub fn absolute_pointer_sensitivity(&self) -> u16 {
        self.config_toml
            .as_ref()
            .and_then(|c| c.absolute_pointer_sensitivity)
            .unwrap_or(DEFAULT_ABSOLUTE_POINTER_SENSITIVITY)
            .clamp(10, 500)
    }

    /// UDP port used for discovery announcements/scans.
    pub fn discovery_port(&self) -> u16 {
        self.config_toml
            .as_ref()
            .and_then(|config| config.discovery_port)
            .unwrap_or(crate::discovery::DEFAULT_DISCOVERY_PORT)
    }

    /// list of configured clients
    pub fn clients(&self) -> Vec<ConfigClient> {
        self.config_toml
            .as_ref()
            .map(|c| c.clients.clone())
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .map(From::<TomlClient>::from)
            .collect()
    }

    /// Whether the config file explicitly asks this peer to be connected on
    /// startup (only activate_on_startup = true counts; runtime state is not
    /// persisted).
    pub fn activate_on_startup_for(
        &self,
        fingerprint: Option<&str>,
        hostname: Option<&str>,
        ips: &HashSet<IpAddr>,
    ) -> bool {
        self.config_toml
            .as_ref()
            .and_then(|c| c.clients.as_ref())
            .is_some_and(|clients| {
                clients
                    .iter()
                    .any(|client| client_requests_startup(client, fingerprint, hostname, ips))
            })
    }

    /// release bind for returning control to the host
    pub fn release_bind(&self) -> Vec<scancode::Linux> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.release_bind.clone())
            .unwrap_or(Vec::from_iter(DEFAULT_RELEASE_KEYS.iter().cloned()))
    }

    /// batching window for pointer motion events (0 disables coalescing)
    pub fn motion_batch_ms(&self) -> u64 {
        self.args
            .motion_batch_ms
            .or(self.config_toml.as_ref().and_then(|c| c.motion_batch_ms))
            .unwrap_or(DEFAULT_MOTION_BATCH_MS)
    }

    /// how long a send may wait for a (re)connection before giving up
    pub fn connect_grace_ms(&self) -> u64 {
        self.args
            .connect_grace_ms
            .or(self.config_toml.as_ref().and_then(|c| c.connect_grace_ms))
            .unwrap_or(DEFAULT_CONNECT_GRACE_MS)
    }

    /// Keyboard locks kept in sync with connected machines
    /// ([`lan_mouse_proto::lock_bits`]).
    pub fn lock_sync_mask(&self) -> u8 {
        let num = self
            .config_toml
            .as_ref()
            .and_then(|c| c.sync_num_lock)
            .unwrap_or(true);
        lan_mouse_proto::lock_bits::CAPS
            | if num {
                lan_mouse_proto::lock_bits::NUM
            } else {
                0
            }
    }

    /// whether clipboard synchronization is enabled at startup
    pub fn clipboard_enabled(&self) -> bool {
        if self.args.no_clipboard {
            return false;
        }
        self.config_toml
            .as_ref()
            .and_then(|c| c.clipboard.as_ref())
            .is_none_or(ClipboardConfig::enabled)
    }

    /// persist the clipboard toggle in the config file
    pub fn set_clipboard_enabled(&mut self, enabled: bool) {
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        let config = self.config_toml.as_mut().expect("config");
        let clipboard = config.clipboard.get_or_insert_with(Default::default);
        clipboard.enabled = Some(enabled);
    }

    /// clipboard size limits
    pub fn clipboard_limits(&self) -> input_clipboard::Limits {
        self.config_toml
            .as_ref()
            .and_then(|c| c.clipboard.as_ref())
            .map(ClipboardConfig::limits)
            .unwrap_or_default()
    }

    /// set configured clients
    pub fn set_clients(&mut self, clients: Vec<ConfigClient>) {
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        self.config_toml.as_mut().expect("config").clients =
            Some(clients.into_iter().map(|c| c.into()).collect::<Vec<_>>());
    }

    /// set the trusted address allowlist
    pub fn set_trusted_ips(&mut self, trusted: Vec<String>) {
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        self.config_toml.as_mut().expect("config").trusted_ips = if trusted.is_empty() {
            None
        } else {
            Some(trusted)
        };
    }

    /// set authorized keys
    pub fn set_authorized_keys(&mut self, fingerprints: HashMap<String, String>) {
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        self.config_toml
            .as_mut()
            .expect("config")
            .authorized_fingerprints = Some(fingerprints);
    }

    /// set the revoked fingerprint list
    pub(crate) fn set_denied_devices(&mut self, denied: Vec<crate::devices::DeniedRecord>) {
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        self.config_toml
            .as_mut()
            .expect("config")
            .denied_fingerprints = if denied.is_empty() {
            None
        } else {
            Some(denied.into_iter().map(TomlDenied::from).collect())
        };
    }

    pub fn read_from_disk(&mut self) -> Result<bool, io::Error> {
        log::info!("reading config from {:?}", self.config_path);

        let current_config = fs::read_to_string(&self.config_path)?;
        let current_config = match current_config.parse::<DocumentMut>() {
            Ok(c) => c,
            Err(e) => {
                log::warn!("{:?} {e}", self.config_path());
                return Ok(false);
            }
        };
        let mut changed = false;
        match toml_edit::de::from_document::<ConfigToml>(current_config) {
            Ok(current_config) => {
                changed = self
                    .config_toml
                    .as_ref()
                    .is_none_or(|c| c != &current_config);
                self.config_toml.replace(current_config);
            }
            Err(e) => log::warn!("{:?} {e}", self.config_path()),
        };
        if changed {
            log::info!("config changed");
        } else {
            log::info!("config unchanged");
        }
        Ok(changed)
    }

    pub fn write_back(&mut self) -> Result<(), io::Error> {
        log::info!("writing config to {:?}", self.config_path);
        /* the new config */
        let new_config = self.config_toml.clone().unwrap_or_default();
        let new_config = toml_edit::ser::to_string_pretty(&new_config).expect("config");

        /*
         * TODO merge with current config file to preserve comments
         * => eventually we might want to split this up into clients configured
         * via the config file and clients managed through the GUI / frontend.
         * The latter should be saved to $XDG_DATA_HOME instead of $XDG_CONFIG_HOME,
         * and clients configured through .config could be made permanent.
         * For now we just override the config file.
         */

        let _ = self.unwatch();
        /* write new config to file */
        let result = write_config_atomic(&self.config_path, &new_config);
        // Re-arm the watcher even when the write failed: a transient disk error
        // must not silently disable live config reloads for the rest of the
        // process lifetime.
        if let Err(e) = self.watch() {
            log::warn!("could not re-arm the config file watcher: {e}");
        }
        result
    }

    /// Parse error of the config file at startup, if it could not be loaded.
    ///
    /// The service keeps running with defaults in that case; diagnostics show
    /// the cause instead of a misleading "fresh installation" picture.
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Persist the listen port.
    ///
    /// Called by the service after a successful port change; the default port
    /// is stored as absent so the file only contains explicit overrides.
    pub fn set_port(&mut self, port: u16) {
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        self.config_toml.as_mut().expect("config").port = if port == DEFAULT_PORT {
            None
        } else {
            Some(port)
        };
    }

    /// What a drag that reaches the edge to another PC does.
    pub fn drag_across(&self) -> lan_mouse_ipc::DragAcross {
        self.config_toml
            .as_ref()
            .and_then(|c| c.drag_across)
            .unwrap_or_default()
    }

    /// Windows: forward the system-accelerated motion (opt-in).
    pub fn windows_pointer_acceleration(&self) -> bool {
        self.config_toml
            .as_ref()
            .and_then(|c| c.windows_pointer_acceleration)
            .unwrap_or(false)
    }

    pub fn set_windows_pointer_acceleration(&mut self, on: bool) {
        self.config_toml
            .get_or_insert_with(Default::default)
            .windows_pointer_acceleration = on.then_some(true);
    }

    /// Keep the Wi-Fi radios awake while a peer is connected (default on).
    pub fn keep_wifi_awake(&self) -> bool {
        self.config_toml
            .as_ref()
            .and_then(|c| c.keep_wifi_awake)
            .unwrap_or(true)
    }

    pub fn set_keep_wifi_awake(&mut self, on: bool) {
        self.config_toml
            .get_or_insert_with(Default::default)
            .keep_wifi_awake = (!on).then_some(false);
    }

    pub fn set_drag_across(&mut self, policy: lan_mouse_ipc::DragAcross) {
        self.config_toml
            .get_or_insert_with(Default::default)
            .drag_across = (policy != lan_mouse_ipc::DragAcross::default()).then_some(policy);
    }

    pub fn set_absolute_pointer_sensitivity(&mut self, percent: u16) {
        let percent = percent.clamp(10, 500);
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        self.config_toml
            .as_mut()
            .expect("config")
            .absolute_pointer_sensitivity =
            (percent != DEFAULT_ABSOLUTE_POINTER_SENSITIVITY).then_some(percent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml: &str) -> ConfigToml {
        toml::from_str(toml).expect("parse config")
    }

    fn toml_client() -> TomlClient {
        TomlClient {
            hostname: Some("peer".into()),
            host_name: None,
            ips: Some(vec![IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2))]),
            port: None,
            position: None,
            activate_on_startup: None,
            enter_hook: None,
            leave_hook: None,
            sensitivity: None,
            fingerprint: None,
            edge_mapping: None,
            placement_changed_at: None,
        }
    }

    fn unique_config_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "lan-mouse-config-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn manual_config(dir: &Path, config_toml: Option<ConfigToml>) -> Config {
        let (tx, watch_rx) = tokio::sync::mpsc::channel(16);
        let watcher = RecommendedWatcher::new(
            move |res| {
                let _ = tx.blocking_send(res);
            },
            notify::Config::default(),
        )
        .expect("watcher");
        Config {
            args: Args::parse_from(["lan-mouse"]),
            cert_path: dir.join(CERT_FILE_NAME),
            config_path: dir.join(CONFIG_FILE_NAME),
            config_dir: dir.to_path_buf(),
            config_toml,
            load_error: None,
            watcher,
            watch_rx,
        }
    }

    #[test]
    fn corrupt_config_is_backed_up_and_the_original_is_kept() {
        let dir = unique_config_dir("corrupt");
        let path = dir.join(CONFIG_FILE_NAME);
        let original = b"port = [not valid toml\n[[clients]\n";
        fs::write(&path, original).expect("write");

        let (config, error) = load_config(&path);
        assert!(config.is_none(), "a corrupt file falls back to defaults");
        assert!(error.is_some());

        let backup = fs::read_dir(&dir)
            .expect("dir")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .find(|name| name.starts_with("config.toml.corrupt-"))
            .expect("a backup is created");
        assert_eq!(
            fs::read(dir.join(&backup)).expect("backup contents"),
            original,
            "the backup keeps the exact bytes"
        );
        assert_eq!(
            fs::read(&path).expect("original contents"),
            original,
            "the original file is left untouched for the user to repair"
        );
        fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn corrupt_config_backups_never_collide() {
        let dir = unique_config_dir("corrupt-names");
        let path = dir.join(CONFIG_FILE_NAME);
        fs::write(&path, b"bad").expect("write");

        let first = backup_corrupt_config(&path, 1_700_000_000).expect("first backup");
        let second = backup_corrupt_config(&path, 1_700_000_000).expect("second backup");
        assert_eq!(first, dir.join("config.toml.corrupt-1700000000"));
        assert_eq!(second, dir.join("config.toml.corrupt-1700000000-1"));
        assert!(path.exists(), "backing up never moves the original");

        fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn a_valid_config_is_never_backed_up() {
        let dir = unique_config_dir("valid");
        let path = dir.join(CONFIG_FILE_NAME);
        fs::write(&path, "port = 4242\n").expect("write");

        let (config, error) = load_config(&path);
        assert!(config.is_some());
        assert!(error.is_none());
        assert_eq!(fs::read_dir(&dir).expect("dir").count(), 1);

        fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn atomic_write_replaces_the_file_and_keeps_its_mode() {
        let dir = unique_config_dir("atomic");
        let path = dir.join(CONFIG_FILE_NAME);
        fs::write(&path, "port = 1\n").expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("mode");
        }

        write_config_atomic(&path, "port = 2\n").expect("atomic write");
        assert_eq!(fs::read_to_string(&path).expect("content"), "port = 2\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).expect("metadata").permissions().mode() & 0o777,
                0o600,
                "the replaced file keeps its permissions"
            );
        }
        assert_eq!(
            fs::read_dir(&dir).expect("dir").count(),
            1,
            "no temporary file is left behind"
        );

        fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn set_port_stores_non_default_ports_only() {
        let dir = unique_config_dir("port");
        let mut config = manual_config(&dir, Some(ConfigToml::default()));
        config.set_port(5000);
        assert_eq!(config.port(), 5000);
        assert_eq!(
            config.config_toml.as_ref().expect("config").port,
            Some(5000)
        );
        config.set_port(DEFAULT_PORT);
        assert_eq!(config.port(), DEFAULT_PORT);
        assert_eq!(
            config.config_toml.as_ref().expect("config").port,
            None,
            "the default port is stored as an absent key"
        );
        fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[tokio::test]
    async fn our_own_save_does_not_look_like_an_external_change() {
        let dir = unique_config_dir("watch");
        let mut config = manual_config(
            &dir,
            Some(ConfigToml {
                port: Some(2),
                ..Default::default()
            }),
        );
        fs::write(config.config_path(), "port = 1\n").expect("write");
        config.watch().expect("watch");

        config.write_back().expect("write config");
        let reloaded =
            tokio::time::timeout(std::time::Duration::from_millis(600), config.changed()).await;
        assert!(
            reloaded.is_err(),
            "our own atomic save must not trigger a config reload"
        );

        // The timeout alone would also pass if the watcher had been lost
        // entirely (the CFG-03 regression). Prove the watcher is still armed:
        // an external write must schedule a reload.
        let mut reloaded = false;
        for _ in 0..3 {
            fs::write(config.config_path(), "port = 3\n").expect("external write");
            match tokio::time::timeout(std::time::Duration::from_secs(3), config.changed()).await {
                Ok(Ok(())) => {
                    reloaded = true;
                    break;
                }
                Ok(Err(e)) => panic!("watcher error: {e}"),
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(300)).await,
            }
        }
        assert!(reloaded, "an external config change must trigger a reload");
        let parsed: ConfigToml =
            toml::from_str(&fs::read_to_string(config.config_path()).expect("config contents"))
                .expect("parse");
        assert_eq!(parsed.port, Some(3));
        fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn shipped_example_config_parses() {
        let config: ConfigToml =
            toml::from_str(include_str!("../config.toml")).expect("example config must parse");
        assert_eq!(config.port, Some(4242));
        assert!(config.release_bind.is_some());
        assert_eq!(config.clients.as_ref().map(Vec::len), Some(2));
        assert_eq!(
            config.authorized_fingerprints.as_ref().map(HashMap::len),
            Some(1)
        );
    }

    #[test]
    fn empty_config_has_no_overrides() {
        let config = parse("");
        assert!(config.port.is_none());
        assert!(config.motion_batch_ms.is_none());
        assert!(config.connect_grace_ms.is_none());
        assert!(config.clients.is_none());
        assert!(config.authorized_fingerprints.is_none());
    }

    #[test]
    fn new_tuning_options_parse() {
        let config = parse("motion_batch_ms = 8\nconnect_grace_ms = 250\n");
        assert_eq!(config.motion_batch_ms, Some(8));
        assert_eq!(config.connect_grace_ms, Some(250));
    }

    #[test]
    fn unknown_config_keys_are_tolerated() {
        let config = parse("some_future_option = true\nmotion_batch_ms = 2\n");
        assert_eq!(config.motion_batch_ms, Some(2));
    }

    #[test]
    fn client_defaults_are_applied() {
        let client: ConfigClient = toml_client().into();
        assert_eq!(client.port, DEFAULT_PORT);
        assert_eq!(client.pos, Position::Left);
        assert!(!client.active);
        assert_eq!(client.ips.len(), 1);
        assert_eq!(client.hostname.as_deref(), Some("peer"));
    }

    #[test]
    fn only_explicit_activate_on_startup_triggers_startup_connection() {
        let mut client = TomlClient {
            hostname: Some("peer".into()),
            host_name: None,
            ips: Some(vec!["10.0.0.7".parse().expect("ip")]),
            port: None,
            position: None,
            activate_on_startup: None,
            enter_hook: None,
            leave_hook: None,
            sensitivity: None,
            fingerprint: None,
            edge_mapping: None,
            placement_changed_at: None,
        };
        let matching_ips = HashSet::from(["10.0.0.7".parse().expect("ip")]);
        // absent flag: never auto-connect, even when the peer matches
        assert!(!client_requests_startup(
            &client,
            None,
            Some("peer"),
            &matching_ips
        ));
        // explicit true: auto-connect
        client.activate_on_startup = Some(true);
        assert!(client_requests_startup(
            &client,
            None,
            Some("peer"),
            &matching_ips
        ));
        // explicit false: never
        client.activate_on_startup = Some(false);
        assert!(!client_requests_startup(
            &client,
            None,
            Some("peer"),
            &matching_ips
        ));
        // no relationship to the peer: no auto-connect
        client.activate_on_startup = Some(true);
        assert!(!client_requests_startup(
            &client,
            None,
            Some("other"),
            &HashSet::from(["10.0.0.9".parse().expect("ip")])
        ));
    }

    #[test]
    fn fingerprint_match_requests_startup_connection() {
        let fingerprint = "ab:cd:ef:01:23:45:67:89:ab:cd:ef:01:23:45:67:89:ab:cd:ef:01:23:45:67:89:ab:cd:ef:01:23:45:67:89";
        let client = TomlClient {
            hostname: None,
            host_name: None,
            ips: None,
            port: None,
            position: None,
            activate_on_startup: Some(true),
            enter_hook: None,
            leave_hook: None,
            sensitivity: None,
            fingerprint: Some(fingerprint.to_string()),
            edge_mapping: None,
            placement_changed_at: None,
        };
        assert!(client_requests_startup(
            &client,
            Some(fingerprint),
            None,
            &HashSet::new()
        ));
    }

    #[test]
    fn activate_on_startup_maps_to_active() {
        let mut toml = toml_client();
        toml.activate_on_startup = Some(true);
        toml.port = Some(5000);
        toml.position = Some(Position::Right);
        let client: ConfigClient = toml.into();
        assert!(client.active);
        assert_eq!(client.port, 5000);
        assert_eq!(client.pos, Position::Right);
    }

    #[test]
    fn default_config_roundtrips_through_toml() {
        let serialized = toml::to_string_pretty(&ConfigToml::default()).expect("serialize");
        let parsed: ConfigToml = toml::from_str(&serialized).expect("reparse");
        assert!(parsed.port.is_none());
        assert!(parsed.clients.is_none());
    }

    #[test]
    fn default_network_constants_are_documented_values() {
        assert_eq!(DEFAULT_MOTION_BATCH_MS, 2);
        assert_eq!(DEFAULT_CONNECT_GRACE_MS, 400);
        assert_eq!(DEFAULT_RELEASE_KEYS.len(), 4);
    }

    #[test]
    fn clipboard_config_parses_and_applies_custom_limits() {
        let config = parse(
            "[clipboard]\nenabled = false\nmax_text_bytes = 10\nmax_html_bytes = 20\nmax_image_bytes = 30\nmax_snapshot_bytes = 40\n",
        );
        let clipboard = config.clipboard.as_ref().expect("clipboard table");
        assert!(!clipboard.enabled());
        let limits = clipboard.limits();
        assert_eq!(limits.max_text, 10);
        assert_eq!(limits.max_html, 20);
        assert_eq!(limits.max_image, 30);
        assert_eq!(limits.max_snapshot, 40);
    }

    #[test]
    fn clipboard_limits_are_clamped_to_wire_sizes() {
        // A hand-edited config could otherwise make the receive path allocate
        // an arbitrary amount of memory for a hostile clipboard offer. TOML
        // integers are i64, so use a value far above the caps rather than
        // usize::MAX (which is not valid TOML).
        let huge = 9_000_000_000_usize;
        let config = parse(&format!(
            "[clipboard]\nmax_text_bytes = {huge}\nmax_html_bytes = {huge}\nmax_image_bytes = {huge}\nmax_snapshot_bytes = {huge}\n"
        ));
        let limits = config.clipboard.as_ref().expect("clipboard").limits();
        assert_eq!(limits.max_text, MAX_CLIPBOARD_REPRESENTATION_BYTES);
        assert_eq!(limits.max_html, MAX_CLIPBOARD_REPRESENTATION_BYTES);
        assert_eq!(limits.max_image, MAX_CLIPBOARD_REPRESENTATION_BYTES);
        assert_eq!(limits.max_snapshot, MAX_CLIPBOARD_SNAPSHOT_BYTES);
        // Explicitly small values are kept (0 still disables a format).
        let config = parse("[clipboard]\nmax_text_bytes = 0\nmax_snapshot_bytes = 1\n");
        let limits = config.clipboard.as_ref().expect("clipboard").limits();
        assert_eq!(limits.max_text, 0);
        assert_eq!(limits.max_snapshot, 1);
    }

    #[test]
    fn clipboard_is_enabled_by_default() {
        assert!(ClipboardConfig::default().enabled());
        let config = parse("[clipboard]\nmax_text_bytes = 10\n");
        let clipboard = config.clipboard.as_ref().expect("clipboard table");
        assert!(clipboard.enabled());
        assert_eq!(clipboard.limits().max_text, 10);
        assert_eq!(
            clipboard.limits().max_image,
            input_clipboard::Limits::default().max_image,
            "unset fields fall back to the defaults"
        );
    }

    #[test]
    fn local_commit_is_eight_bytes() {
        let commit = local_commit();
        assert_eq!(commit.len(), 8);
    }

    #[test]
    fn client_fingerprint_is_normalised_on_load() {
        let mut toml = toml_client();
        toml.fingerprint = Some(
            "AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:\
             aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99"
                .replace(':', "")
                .to_uppercase(),
        );
        let client: ConfigClient = toml.into();
        assert_eq!(
            client.fingerprint.as_deref(),
            Some(
                "aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99:\
                 aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99"
            )
        );
    }

    #[test]
    fn client_fingerprint_survives_a_write_read_roundtrip() {
        let fingerprint = "aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99:\
                           aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99";
        let mut toml = toml_client();
        toml.fingerprint = Some(fingerprint.to_string());
        let serialized = toml_edit::ser::to_string_pretty(&ConfigToml {
            clients: Some(vec![toml]),
            ..Default::default()
        })
        .expect("serialize");
        let parsed: ConfigToml = toml::from_str(&serialized).expect("reparse");
        let client: ConfigClient = parsed.clients.unwrap().remove(0).into();
        assert_eq!(client.fingerprint.as_deref(), Some(fingerprint));
    }

    #[test]
    fn malformed_client_fingerprint_is_dropped() {
        let mut toml = toml_client();
        toml.fingerprint = Some("not-a-fingerprint".into());
        let client: ConfigClient = toml.into();
        assert_eq!(client.fingerprint, None, "typos must not pin a key");
    }

    #[test]
    fn denied_fingerprints_parse_and_serialize() {
        // Legacy shape: plain fingerprint strings.
        let config = parse("denied_fingerprints = [\"aa\", \"bb\"]\n");
        let denied = config.denied_fingerprints.clone().expect("denied entries");
        assert_eq!(denied.len(), 2);
        assert!(matches!(&denied[0], TomlDenied::Plain(_)));
        let serialized = toml_edit::ser::to_string_pretty(&config).expect("serialize");
        assert!(serialized.contains("denied_fingerprints"));

        // New shape: entries with expiry and reason.
        let config = parse(
            "[[denied_fingerprints]]\nfingerprint = \"cc\"\nexpires = 1900000000\nreason = \"kiosk\"\n",
        );
        let denied = config.denied_fingerprints.clone().expect("denied entries");
        match &denied[0] {
            TomlDenied::Detailed {
                fingerprint,
                expires,
                reason,
            } => {
                assert_eq!(fingerprint, "cc");
                assert_eq!(*expires, Some(1_900_000_000));
                assert_eq!(reason.as_deref(), Some("kiosk"));
            }
            TomlDenied::Plain(_) => panic!("expected detailed entry"),
        }
    }

    #[test]
    fn device_table_parses_with_independent_direction_policies() {
        let config = parse(
            r#"
[[devices]]
fingerprint = "aa:bb"
name = "laptop"

[devices.incoming]
allowed = true
capabilities = 3

[devices.outgoing]
allowed = false
capabilities = 0
"#,
        );
        let device: Device = config
            .devices
            .expect("devices")
            .into_iter()
            .next()
            .expect("one device")
            .into();
        assert_eq!(device.name, "laptop");
        assert!(device.incoming.allowed);
        assert!(device.incoming.allows(lan_mouse_ipc::Capabilities::POINTER));
        assert!(
            device
                .incoming
                .allows(lan_mouse_ipc::Capabilities::KEYBOARD)
        );
        assert!(
            !device
                .incoming
                .allows(lan_mouse_ipc::Capabilities::CLIPBOARD)
        );
        assert!(!device.outgoing.allowed);
        assert_eq!(device.source, DeviceSource::Manual);
    }

    #[test]
    fn device_policies_roundtrip_through_toml() {
        let device = Device {
            fingerprint: "aa:bb".into(),
            name: "desktop".into(),
            incoming: DirectionPolicy {
                allowed: true,
                capabilities: lan_mouse_ipc::Capabilities::CLIPBOARD,
            },
            outgoing: DirectionPolicy::deny(),
            source: DeviceSource::Pairing,
        };
        let toml = TomlDevice::from(device.clone());
        let config = ConfigToml {
            devices: Some(vec![toml]),
            ..Default::default()
        };
        let serialized = toml::to_string_pretty(&config).expect("serialize");
        let parsed: ConfigToml = toml::from_str(&serialized).expect("reparse");
        let roundtripped: Device = parsed
            .devices
            .expect("devices")
            .into_iter()
            .next()
            .expect("one device")
            .into();
        assert_eq!(roundtripped, device);
    }

    #[test]
    fn address_rule_table_parses_with_permissions() {
        let config = parse(
            r#"
[[address_rules]]
address = "10.0.0.0/24"

[address_rules.incoming]
allowed = true
capabilities = 5

[address_rules.outgoing]
allowed = false
capabilities = 0
"#,
        );
        let rule = config
            .address_rules
            .expect("address rules")
            .into_iter()
            .next()
            .expect("one rule")
            .into_rule()
            .expect("valid rule");
        assert_eq!(rule.net.to_string(), "10.0.0.0/24");
        assert!(rule.incoming.allowed);
        assert!(rule.incoming.allows(lan_mouse_ipc::Capabilities::POINTER));
        assert!(rule.incoming.allows(lan_mouse_ipc::Capabilities::CLIPBOARD));
        assert!(!rule.incoming.allows(lan_mouse_ipc::Capabilities::KEYBOARD));
        assert!(!rule.outgoing.allowed);
    }

    #[test]
    fn address_rules_default_to_full_access_when_policies_are_omitted() {
        let config = parse(
            r#"
[[address_rules]]
address = "192.168.1.50"
"#,
        );
        let rule = config
            .address_rules
            .expect("address rules")
            .into_iter()
            .next()
            .expect("one rule")
            .into_rule()
            .expect("valid rule");
        assert_eq!(rule.incoming, DirectionPolicy::allow_all());
        assert_eq!(rule.outgoing, DirectionPolicy::allow_all());
    }

    #[test]
    fn address_rules_roundtrip_through_toml() {
        let rule = crate::trusted::AddressRule::new(
            crate::trusted::TrustedNet::parse("10.0.0.0/24").expect("cidr"),
            DirectionPolicy {
                allowed: true,
                capabilities: lan_mouse_ipc::Capabilities::KEYBOARD,
            },
            DirectionPolicy::deny(),
        );
        let config = ConfigToml {
            address_rules: Some(vec![TomlAddressRule::from(&rule)]),
            ..Default::default()
        };
        let serialized = toml::to_string_pretty(&config).expect("serialize");
        let parsed: ConfigToml = toml::from_str(&serialized).expect("reparse");
        let roundtripped = parsed
            .address_rules
            .expect("address rules")
            .into_iter()
            .next()
            .expect("one rule")
            .into_rule()
            .expect("valid rule");
        assert_eq!(roundtripped, rule);
    }
}

#[cfg(test)]
mod absolute_pointer_sensitivity_tests {
    #[test]
    fn windows_pointer_acceleration_round_trips_through_the_setter() {
        let env = lan_mouse_test_support::env::TestEnv::new("windows-accel-setter");
        let path = env.write("config.toml", "");
        let mut config = Config::load_for_test(&path).expect("config");
        assert!(!config.windows_pointer_acceleration());
        config.set_windows_pointer_acceleration(true);
        assert!(config.windows_pointer_acceleration());
        config.set_windows_pointer_acceleration(false);
        assert!(!config.windows_pointer_acceleration());
    }

    #[test]
    fn windows_pointer_acceleration_is_opt_in() {
        let off: ConfigToml = toml::from_str("").expect("parse");
        assert_eq!(off.windows_pointer_acceleration, None);
        let on: ConfigToml = toml::from_str("windows_pointer_acceleration = true").expect("parse");
        assert_eq!(on.windows_pointer_acceleration, Some(true));
    }

    use super::*;

    #[test]
    fn default_is_neutral() {
        assert_eq!(DEFAULT_ABSOLUTE_POINTER_SENSITIVITY, 100);
    }

    #[test]
    fn config_toml_roundtrips_the_setting() {
        let toml: ConfigToml = toml::from_str("absolute_pointer_sensitivity = 250").expect("parse");
        assert_eq!(toml.absolute_pointer_sensitivity, Some(250));
        let text = toml::to_string(&toml).expect("serialize");
        assert!(
            text.contains("absolute_pointer_sensitivity = 250"),
            "serialized config must keep the value: {text}"
        );
    }

    #[test]
    fn clamping_keeps_values_in_a_usable_range() {
        let clamp = |percent: u16| percent.clamp(10, 500);
        assert_eq!(clamp(0), 10);
        assert_eq!(clamp(5), 10);
        assert_eq!(clamp(100), 100);
        assert_eq!(clamp(500), 500);
        assert_eq!(clamp(999), 500);
    }
}
