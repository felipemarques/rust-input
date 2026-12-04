use crate::capture_test::TestCaptureArgs;
use crate::emulation_test::TestEmulationArgs;
use clap::{Parser, Subcommand, ValueEnum};
use notify::event::ModifyKind;
use notify::{EventKind, RecommendedWatcher, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env::{self, VarError};
use std::fmt::Display;
use std::fs;
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::{collections::HashSet, io};
use thiserror::Error;
use toml;
use toml_edit::{self, DocumentMut};

use rustinput_cli::CliArgs;
use rustinput_ipc::{DEFAULT_PORT, EdgeLink, FileOptions, Position, Span, Theme, layout::Layout};

use input_event::scancode::{
    self,
    Linux::{KeyLeftAlt, KeyLeftCtrl, KeyLeftMeta, KeyLeftShift},
};

use shadow_rs::shadow;

shadow!(build);

/// Local build's 8-byte ASCII short commit hash, suitable for use
/// in [`rustinput_proto::ProtoEvent::Hello`]. Pads with `'?'` if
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
const CERT_FILE_NAME: &str = "rustinput.pem";
/// files sent by themselves larger than this many MB ask first, see
/// [`FileOptions::ask_above_mb`]
const ASK_BEFORE_RECEIVING_MB: u64 = 1024;

fn default_path() -> Result<PathBuf, VarError> {
    #[cfg(unix)]
    let default_path = {
        let xdg_config_home =
            env::var("XDG_CONFIG_HOME").unwrap_or(format!("{}/.config", env::var("HOME")?));
        format!("{xdg_config_home}/rustinput/")
    };

    #[cfg(not(unix))]
    let default_path = {
        let app_data =
            env::var("LOCALAPPDATA").unwrap_or(format!("{}/.config", env::var("USERPROFILE")?));
        format!("{app_data}\\rustinput\\")
    };
    Ok(PathBuf::from(default_path))
}

/// Writes `contents` to a new file next to `path` and renames it over
/// `path`: never through a hard link someone put at `path` (the daemon may
/// run as SYSTEM in the folder of its user), and never half a file.
fn write_replacing(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".new");
    let new = path.with_file_name(name);
    let _ = fs::remove_file(&new);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&new)?;
    f.write_all(contents)?;
    f.sync_all()?;
    drop(f);
    #[cfg(unix)]
    if let Ok(meta) = fs::metadata(path) {
        // the file that is replaced keeps its permissions
        let _ = fs::set_permissions(&new, meta.permissions());
    }
    fs::rename(&new, path)
}

/// how long the file must stay quiet before the configuration is read again
const CHANGE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(150);

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
struct ConfigToml {
    capture_backend: Option<CaptureBackend>,
    emulation_backend: Option<EmulationBackend>,
    port: Option<u16>,
    release_bind: Option<Vec<scancode::Linux>>,
    cert_path: Option<PathBuf>,
    clipboard: Option<bool>,
    clipboard_files: Option<bool>,
    send_copied_files: Option<bool>,
    show_transfers_window: Option<bool>,
    file_manager_menu: Option<bool>,
    /// files sent by themselves larger than this many MB are received only
    /// when the user says so (1024, 0: never asked)
    ask_before_receiving_mb: Option<u64>,
    radial_menu: Option<bool>,
    /// keyboard shortcuts to move between the computers (on by default,
    /// 0.42.0)
    hotkeys: Option<bool>,
    /// the clipboard of this computer goes along with the pointer by itself
    /// (on by default); otherwise only when asked (0.44.0)
    clipboard_along: Option<bool>,
    /// "system", "light" or "dark": a string, so a value this version does
    /// not know does not make the whole file unreadable
    theme: Option<String>,
    /// whether the icon shows in the system tray (on when missing)
    tray_icon: Option<bool>,
    /// the language of the windows, menus and the radial menu ("pt-BR"),
    /// that of the system when missing
    language: Option<String>,
    /// whether RustInput asks GitHub for its latest version; not asked yet
    /// when missing (the window asks)
    check_updates: Option<bool>,
    /// the new version the user was told about with a notification of the
    /// system, so once per version
    update_notified: Option<String>,
    /// the version whose news the window showed last (0.48.0)
    whats_new_seen: Option<String>,
    /// whether the authorized computers see what the clipboard of this one
    /// holds, in their Clipboard tab (on when not set)
    show_clipboard: Option<bool>,
    /// tell the other computers on the network about this one, and look
    /// for them (off by default: it sends the name of this computer to the
    /// network, 0.40.0)
    discovery: Option<bool>,
    /// how many copies the history of the clipboard keeps, in memory only
    /// (30 when not set, 0: none)
    clipboard_history: Option<usize>,
    /// RustInput is paused on this computer: the mouse and keyboard stay
    /// here and no other computer controls it (from the tray icon, the
    /// window or the radial menu)
    paused: Option<bool>,
    /// Windows: for an administrator, the service starts RustInput as
    /// SYSTEM, which also works on the lock screen, the screen to log on and
    /// the prompts of User Account Control (on when not set). The service
    /// reads it (`windows_supervisor`); kept here so it stays in the file.
    login_screen: Option<bool>,
    /// the sound of the other computers plays here (0.52.0, off by default)
    sound_listen: Option<bool>,
    /// the sound of this computer goes to the one that listens (on by
    /// default)
    sound_send: Option<bool>,
    /// the speakers play while the sound goes to another computer (off by
    /// default: they are silent)
    sound_keep_speakers: Option<bool>,
    /// the UDP port the sound arrives on while listening (4243)
    sound_port: Option<u16>,
    /// the sound received goes into a microphone of this computer instead
    /// of its speakers (0.63.0, off by default)
    sound_microphone: Option<bool>,
    /// Windows: the output of the virtual audio cable to play the sound
    /// received into (the first known cable when not set)
    sound_microphone_device: Option<String>,
    /// the microphone of this computer goes with its sound to the one that
    /// listens (0.64.0, off by default)
    sound_send_microphone: Option<bool>,
    /// the microphone to send: a source of the sound server on Linux, the
    /// name Windows shows on Windows (the default microphone when not set)
    sound_send_microphone_device: Option<String>,
    clients: Option<Vec<TomlClient>>,
    authorized_fingerprints: Option<HashMap<String, String>>,
    /// the arrangement of the computers, the same on all of them (see
    /// `rustinput_ipc::layout`)
    layout: Option<Layout>,
    /// the volume of the sound of each computer here, by the fingerprint of
    /// its certificate (0.52.0)
    sound_volumes: Option<HashMap<String, SoundVolume>>,
}

/// the volume of the sound of one computer, where it is heard
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct SoundVolume {
    /// 0 to 100
    pub volume: u8,
    #[serde(default)]
    pub muted: bool,
}

impl Default for SoundVolume {
    fn default() -> Self {
        Self {
            volume: 100,
            muted: false,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
struct TomlClient {
    hostname: Option<String>,
    host_name: Option<String>,
    ips: Option<Vec<IpAddr>>,
    port: Option<u16>,
    position: Option<Position>,
    /// the part of the edge at `position` that leads to the client, from 0.0
    /// (top or left end) to 1.0, the whole edge when missing
    edge: Option<[f64; 2]>,
    /// the part of the edge of the client it leads to, the whole edge when
    /// missing
    peer_edge: Option<[f64; 2]>,
    activate_on_startup: Option<bool>,
    enter_hook: Option<String>,
    leave_hook: Option<String>,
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
    /// the listen port for rustinput
    #[arg(short, long)]
    port: Option<u16>,

    /// non-default config file location
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// capture backend override
    #[arg(long)]
    capture_backend: Option<CaptureBackend>,

    /// emulation backend override
    #[arg(long)]
    emulation_backend: Option<EmulationBackend>,

    /// path to non-default certificate location
    #[arg(long)]
    cert_path: Option<PathBuf>,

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
    /// RustInput commandline interface
    Cli(CliArgs),
    /// send files and folders to the connected devices, where they go to the
    /// clipboard ready to be pasted (the "Copy to RustInput" menu item)
    SendFiles {
        /// files and folders to send
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// where the mouse and keyboard are, and the computers
    Status {
        /// a line of JSON for a custom module of Waybar at every change
        #[arg(long)]
        waybar: bool,
    },
    /// the mouse and keyboard to a computer: its number (as for the keyboard
    /// shortcuts, AltGr + right Shift + number) or its name
    Go { computer: String },
    /// the mouse and keyboard back to this computer
    Home,
    /// a server of the Model Context Protocol on stdin and stdout, for an AI
    /// agent on this computer: `claude mcp add rustinput -- rustinput mcp`
    Mcp,
    /// run in daemon mode
    Daemon {
        /// the daemon at the screen to log on (LightDM, 1.1.0): only the
        /// mouse and the keyboard, on the display it is given, without the
        /// clipboard, files, sound, hooks and updates. The root script of
        /// `rustinput login-screen enable` starts it.
        #[arg(long)]
        login_screen: bool,
    },
    /// the screen to log on, on Linux with LightDM (1.1.0): the mouse and
    /// keyboard of the other computers work there already
    LoginScreen {
        #[command(subcommand)]
        action: crate::login_screen::Action,
    },
    /// Checks a file downloaded from a release (0.61.0): `sums` (its
    /// SHA256SUMS) signed by the release key as `signature`, and the line of
    /// `name` in it the SHA-256 of `file`. update-rustinput.ps1 asks the
    /// installed RustInput, as Windows PowerShell 5.1 has no Ed25519.
    VerifyRelease {
        sums: PathBuf,
        signature: PathBuf,
        file: PathBuf,
        name: String,
        /// also require the signed checksums to be those of this release
        /// (they must list its Debian package, whose name has the version)
        #[arg(long = "release-version")]
        release_version: Option<String>,
    },
    /// run as the Windows service "RustInput", which Windows starts: it keeps
    /// the daemon running in the session of the user at the screen, with the
    /// administrator rights of that user (installed by the installer or by
    /// update-rustinput.ps1)
    #[cfg(windows)]
    WindowsService,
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

/// the subcommand of the command line, without reading or making any
/// configuration
pub fn command_only() -> Option<Command> {
    Args::parse().command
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
    /// notices changes made to the file by hand; none when the system had
    /// no watcher to give (the limit of inotify instances reached, say):
    /// RustInput runs on and reads such changes when it starts again
    watcher: Option<notify::RecommendedWatcher>,
    // channel for filesystem events
    watch_rx: tokio::sync::mpsc::Receiver<Result<notify::Event, notify::Error>>,
}

pub struct ConfigClient {
    pub ips: HashSet<IpAddr>,
    pub hostname: Option<String>,
    pub port: u16,
    pub pos: Position,
    pub link: EdgeLink,
    pub active: bool,
    pub enter_hook: Option<String>,
    pub leave_hook: Option<String>,
}

impl From<TomlClient> for ConfigClient {
    fn from(toml: TomlClient) -> Self {
        let active = toml.activate_on_startup.unwrap_or(false);
        let enter_hook = toml.enter_hook;
        let leave_hook = toml.leave_hook;
        let hostname = toml.hostname;
        let ips = HashSet::from_iter(toml.ips.into_iter().flatten());
        let port = toml.port.unwrap_or(DEFAULT_PORT);
        let pos = toml.position.unwrap_or_default();
        let span = |part: Option<[f64; 2]>| part.map_or(Span::FULL, |[lo, hi]| Span::new(lo, hi));
        let link = EdgeLink {
            own: span(toml.edge),
            peer: span(toml.peer_edge),
        };
        Self {
            ips,
            hostname,
            port,
            pos,
            link,
            active,
            enter_hook,
            leave_hook,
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
        // only when not the whole edge
        let part = |span: Span| (!span.is_full()).then_some([span.lo, span.hi]);
        let edge = part(client.link.own);
        let peer_edge = part(client.link.peer);
        let activate_on_startup = if client.active { Some(true) } else { None };
        let enter_hook = client.enter_hook;
        let leave_hook = client.leave_hook;
        Self {
            hostname,
            host_name,
            ips,
            port,
            position,
            edge,
            peer_edge,
            activate_on_startup,
            enter_hook,
            leave_hook,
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

impl Config {
    pub fn new() -> Result<Self, ConfigError> {
        let args = Args::parse();

        // --config <file> overrules default location
        let config_path = args
            .config
            .clone()
            .unwrap_or(default_path()?.join(CONFIG_FILE_NAME));
        let config_dir = config_path
            .parent()
            .expect("config directory")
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

        let config_toml = match ConfigToml::new(&config_path) {
            Err(e) => {
                log::warn!("{config_path:?}: {e}");
                log::warn!("Continuing without config file ...");
                None
            }
            Ok(c) => Some(c),
        };

        // --cert-path <file> overrules default location. As SYSTEM the one
        // of the configuration is not taken: any program of the user could
        // write it there and have SYSTEM create a file anywhere.
        #[cfg(windows)]
        let from_config = !crate::lock::runs_as_system();
        #[cfg(not(windows))]
        let from_config = true;
        if !from_config && config_toml.as_ref().is_some_and(|c| c.cert_path.is_some()) {
            log::warn!("cert_path of {config_path:?} is not used: RustInput runs as SYSTEM");
        }
        let cert_path = args
            .cert_path
            .clone()
            .or(config_toml
                .as_ref()
                .filter(|_| from_config)
                .and_then(|c| c.cert_path.clone()))
            .unwrap_or(default_path()?.join(CERT_FILE_NAME));

        // a command that asks the running RustInput something and ends does
        // not watch the configuration
        let watches = !matches!(
            args.command,
            Some(
                Command::Cli(_)
                    | Command::SendFiles { .. }
                    | Command::Status { .. }
                    | Command::Go { .. }
                    | Command::Home
                    | Command::Mcp
            )
        );
        let (tx, watch_rx) = tokio::sync::mpsc::channel(16);
        let watcher = watches
            .then(|| {
                RecommendedWatcher::new(
                    move |res| {
                        let _ = tx.blocking_send(res);
                    },
                    notify::Config::default(),
                )
                .inspect_err(|e| {
                    log::warn!(
                        "changes made to {config_path:?} by hand are noticed only when \
                         RustInput starts again: no watcher for it ({e})"
                    )
                })
                .ok()
            })
            .flatten();
        let mut config = Config {
            args,
            cert_path,
            config_path,
            config_dir,
            config_toml,
            watcher,
            watch_rx,
        };
        if let Err(e) = config.watch() {
            log::warn!("changes made to the configuration by hand are not noticed: {e}");
            config.watcher = None;
        }
        Ok(config)
    }

    fn watch(&mut self) -> Result<(), notify::Error> {
        if let Some(watcher) = &mut self.watcher {
            watcher.watch(&self.config_dir, notify::RecursiveMode::NonRecursive)?;
        }
        Ok(())
    }

    fn unwatch(&mut self) -> Result<(), notify::Error> {
        if let Some(watcher) = &mut self.watcher {
            watcher.unwatch(&self.config_dir)?;
        }
        Ok(())
    }

    pub async fn changed(&mut self) -> Result<(), notify::Error> {
        if self.watcher.is_none() {
            return std::future::pending().await;
        }
        loop {
            let Some(event) = self.watch_rx.recv().await else {
                return std::future::pending().await;
            };
            let event = match event {
                Ok(event) => event,
                Err(e) => {
                    log::warn!("watching the configuration: {e}");
                    continue;
                }
            };
            if !(event.paths.contains(&self.config_path)
                && matches!(
                    event.kind,
                    // an editor that saves a new file and renames it over
                    // the old one (as the daemon now does) gives a rename
                    EventKind::Create(_)
                        | EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Name(_))
                        | EventKind::Remove(_)
                ))
            {
                continue;
            }
            // a write is several events: let it finish, then read once
            tokio::time::sleep(CHANGE_DEBOUNCE).await;
            while self.watch_rx.try_recv().is_ok() {}
            // an empty file is a write that has begun, not a configuration
            if fs::metadata(&self.config_path).is_ok_and(|m| m.len() == 0) {
                log::debug!("{:?} is empty, ignoring", self.config_path);
                continue;
            }
            if self.read_from_disk()? {
                return Ok(());
            }
        }
    }

    /// whether this is the daemon at the screen to log on
    /// (`daemon --login-screen`): the features that are not the mouse and
    /// the keyboard are off, whatever the configuration says
    pub fn login_screen(&self) -> bool {
        matches!(
            self.args.command,
            Some(Command::Daemon { login_screen: true })
        )
    }

    /// the command to run
    pub fn command(&self) -> Option<Command> {
        self.args.command.clone()
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// public key fingerprints authorized for connection
    pub fn authorized_fingerprints(&self) -> HashMap<String, String> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.authorized_fingerprints.clone())
            .unwrap_or_default()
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

    /// the port to use (initially)
    pub fn port(&self) -> u16 {
        self.args
            .port
            .or(self.config_toml.as_ref().and_then(|c| c.port))
            .unwrap_or(DEFAULT_PORT)
    }

    /// list of configured clients
    pub fn clients(&self) -> Vec<ConfigClient> {
        let login_screen = self.login_screen();
        self.config_toml
            .as_ref()
            .map(|c| c.clients.clone())
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .map(From::<TomlClient>::from)
            .map(|mut client: ConfigClient| {
                // no command of the user runs at the screen to log on
                if login_screen {
                    client.enter_hook = None;
                    client.leave_hook = None;
                }
                client
            })
            .collect()
    }

    /// whether the clipboard is synchronized with the connected devices
    pub fn clipboard(&self) -> bool {
        if self.login_screen() {
            return false;
        }
        self.config_toml
            .as_ref()
            .and_then(|c| c.clipboard)
            .unwrap_or(true)
    }

    /// whether copied files are sent along with the clipboard
    pub fn clipboard_files(&self) -> bool {
        if self.login_screen() {
            return false;
        }
        self.config_toml
            .as_ref()
            .and_then(|c| c.clipboard_files)
            .unwrap_or(true)
    }

    /// What happens to copied files. Without `send_copied_files` they only
    /// go to the other devices with "Copy to RustInput" in the file manager:
    /// sending everything copied while working with files would be too much.
    pub fn file_options(&self) -> FileOptions {
        let c = self.config_toml.as_ref();
        FileOptions {
            available: self.clipboard() && self.clipboard_files(),
            send_copied: c.and_then(|c| c.send_copied_files).unwrap_or(false),
            show_window: c.and_then(|c| c.show_transfers_window).unwrap_or(true),
            file_manager_menu: c.and_then(|c| c.file_manager_menu).unwrap_or(true),
            ask_above_mb: c
                .and_then(|c| c.ask_before_receiving_mb)
                .unwrap_or(ASK_BEFORE_RECEIVING_MB),
        }
    }

    /// whether holding Ctrl+Alt shows the radial menu (on by default)
    pub fn radial_menu(&self) -> bool {
        if self.login_screen() {
            return false;
        }
        self.config_toml
            .as_ref()
            .and_then(|c| c.radial_menu)
            .unwrap_or(true)
    }

    /// whether the keyboard shortcuts to move between the computers are on
    /// (`hotkeys`, on by default)
    pub fn hotkeys(&self) -> bool {
        self.config_toml
            .as_ref()
            .and_then(|c| c.hotkeys)
            .unwrap_or(true)
    }

    /// whether the clipboard of this computer goes along with the pointer by
    /// itself (`clipboard_along`, on by default)
    pub fn clipboard_along(&self) -> bool {
        self.config_toml
            .as_ref()
            .and_then(|c| c.clipboard_along)
            .unwrap_or(true)
    }

    pub fn set_clipboard_along(&mut self, along: bool) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.clipboard_along = Some(along);
    }

    /// whether the sound of the other computers plays here (`sound_listen`)
    pub fn sound_listen(&self) -> bool {
        if self.login_screen() {
            return false;
        }
        self.config_toml
            .as_ref()
            .and_then(|c| c.sound_listen)
            .unwrap_or(false)
    }

    /// whether the sound of this computer goes to the one that listens
    /// (`sound_send`, on by default)
    pub fn sound_send(&self) -> bool {
        if self.login_screen() {
            return false;
        }
        self.config_toml
            .as_ref()
            .and_then(|c| c.sound_send)
            .unwrap_or(true)
    }

    /// whether the speakers play while the sound goes to another computer
    /// (`sound_keep_speakers`)
    pub fn sound_keep_speakers(&self) -> bool {
        self.config_toml
            .as_ref()
            .and_then(|c| c.sound_keep_speakers)
            .unwrap_or(false)
    }

    /// whether the sound received goes into a microphone of this computer
    /// (`sound_microphone`)
    pub fn sound_microphone(&self) -> bool {
        if self.login_screen() {
            return false;
        }
        self.config_toml
            .as_ref()
            .and_then(|c| c.sound_microphone)
            .unwrap_or(false)
    }

    /// the output of the virtual audio cable on Windows
    /// (`sound_microphone_device`)
    pub fn sound_microphone_device(&self) -> Option<String> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.sound_microphone_device.clone())
            .filter(|d| !d.trim().is_empty())
    }

    /// whether the microphone of this computer goes with its sound
    /// (`sound_send_microphone`, off by default)
    pub fn sound_send_microphone(&self) -> bool {
        if self.login_screen() {
            return false;
        }
        self.config_toml
            .as_ref()
            .and_then(|c| c.sound_send_microphone)
            .unwrap_or(false)
    }

    /// the microphone to send (`sound_send_microphone_device`)
    pub fn sound_send_microphone_device(&self) -> Option<String> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.sound_send_microphone_device.clone())
            .filter(|d| !d.trim().is_empty())
    }

    /// the UDP port of the sound (`sound_port`, 4243)
    pub fn sound_port(&self) -> u16 {
        self.config_toml
            .as_ref()
            .and_then(|c| c.sound_port)
            .unwrap_or(crate::sound::DEFAULT_PORT)
    }

    /// the volume of the computer with the certificate `fingerprint`
    pub fn sound_volume(&self, fingerprint: &str) -> SoundVolume {
        self.config_toml
            .as_ref()
            .and_then(|c| c.sound_volumes.as_ref())
            .and_then(|v| v.get(fingerprint).copied())
            .unwrap_or_default()
    }

    pub fn set_sound_listen(&mut self, on: bool) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.sound_listen = Some(on);
    }

    pub fn set_sound_send(&mut self, on: bool) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.sound_send = Some(on);
    }

    pub fn set_sound_keep_speakers(&mut self, on: bool) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.sound_keep_speakers = Some(on);
    }

    pub fn set_sound_microphone(&mut self, on: bool) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.sound_microphone = Some(on);
    }

    pub fn set_sound_send_microphone(&mut self, on: bool) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.sound_send_microphone = Some(on);
    }

    pub fn set_sound_volume(&mut self, fingerprint: String, volume: SoundVolume) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.sound_volumes
            .get_or_insert_with(Default::default)
            .insert(fingerprint, volume);
    }

    pub fn set_hotkeys(&mut self, on: bool) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.hotkeys = Some(on);
    }

    /// whether the windows are light, dark or as the system (`theme`)
    pub fn theme(&self) -> Theme {
        let Some(name) = self.config_toml.as_ref().and_then(|c| c.theme.as_deref()) else {
            return Theme::System;
        };
        Theme::from_name(name).unwrap_or_else(|| {
            log::warn!("unknown theme {name:?}, use \"system\", \"light\" or \"dark\"");
            Theme::System
        })
    }

    pub fn set_theme(&mut self, theme: Theme) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.theme = Some(theme.name().to_owned());
    }

    /// whether the icon shows in the system tray (`tray_icon`, on by default)
    pub fn tray_icon(&self) -> bool {
        self.config_toml
            .as_ref()
            .and_then(|c| c.tray_icon)
            .unwrap_or(true)
    }

    pub fn set_tray_icon(&mut self, show: bool) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.tray_icon = Some(show);
    }

    /// the language configured (`language`, "pt-BR"), `None` for the one of
    /// the system
    pub fn language(&self) -> Option<String> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.language.clone())
            .filter(|l| !l.trim().is_empty())
    }

    pub fn set_language(&mut self, language: Option<String>) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.language = language;
    }

    /// whether RustInput asks GitHub for its latest version
    /// (`check_updates`), `None` when the user was not asked yet
    pub fn check_updates(&self) -> Option<bool> {
        if self.login_screen() {
            return Some(false);
        }
        self.config_toml.as_ref().and_then(|c| c.check_updates)
    }

    pub fn set_check_updates(&mut self, check: bool) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.check_updates = Some(check);
    }

    /// whether the authorized computers see what the clipboard of this one
    /// holds (`show_clipboard`, on when not set)
    pub fn show_clipboard(&self) -> bool {
        self.config_toml
            .as_ref()
            .and_then(|c| c.show_clipboard)
            .unwrap_or(true)
    }

    pub fn set_show_clipboard(&mut self, show: bool) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.show_clipboard = Some(show);
    }

    /// whether this computer tells the others on the network about itself
    /// and looks for them (`discovery`, off by default: the user switches it
    /// on, see the privacy policy)
    pub fn discovery(&self) -> bool {
        self.config_toml
            .as_ref()
            .and_then(|c| c.discovery)
            .unwrap_or(false)
    }

    pub fn set_discovery(&mut self, on: bool) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.discovery = Some(on);
    }

    /// The UDP port of the discovery: 4241, or `RUSTINPUT_DISCOVERY_PORT`,
    /// so that tests do not show up on the network.
    pub fn discovery_port(&self) -> u16 {
        std::env::var("RUSTINPUT_DISCOVERY_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(crate::discovery::DISCOVERY_PORT)
    }

    /// how many copies the history of the clipboard keeps
    /// (`clipboard_history`, 0: none), at most 200
    pub fn clipboard_history(&self) -> usize {
        self.config_toml
            .as_ref()
            .and_then(|c| c.clipboard_history)
            .unwrap_or(rustinput_ipc::CLIPBOARD_HISTORY_DEFAULT)
            .min(200)
    }

    /// keeps a history (of the size already set, or the default) or none
    pub fn set_clipboard_history(&mut self, keep: bool) {
        let size = self.clipboard_history();
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.clipboard_history = Some(match (keep, size) {
            (false, _) => 0,
            (true, 0) => rustinput_ipc::CLIPBOARD_HISTORY_DEFAULT,
            (true, size) => size,
        });
    }

    /// the new version the user was told about (`update_notified`)
    pub fn update_notified(&self) -> Option<String> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.update_notified.clone())
    }

    /// the version whose news the window showed last (`whats_new_seen`)
    pub fn whats_new_seen(&self) -> Option<String> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.whats_new_seen.clone())
    }

    pub fn set_whats_new_seen(&mut self, version: String) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.whats_new_seen = Some(version);
    }

    pub fn set_update_notified(&mut self, version: String) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.update_notified = Some(version);
    }

    /// whether RustInput is paused on this computer (`paused`)
    pub fn paused(&self) -> bool {
        self.config_toml
            .as_ref()
            .and_then(|c| c.paused)
            .unwrap_or(false)
    }

    /// pauses RustInput, or lets it go on (`paused` only while paused)
    pub fn set_paused(&mut self, paused: bool) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.paused = paused.then_some(true);
    }

    /// changes what happens to copied files
    pub fn set_file_options(&mut self, options: FileOptions) {
        let c = self.config_toml.get_or_insert_with(Default::default);
        c.send_copied_files = Some(options.send_copied);
        c.show_transfers_window = Some(options.show_window);
        c.file_manager_menu = Some(options.file_manager_menu);
        c.ask_before_receiving_mb = Some(options.ask_above_mb);
    }

    /// release bind for returning control to the host
    pub fn release_bind(&self) -> Vec<scancode::Linux> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.release_bind.clone())
            .unwrap_or(Vec::from_iter(DEFAULT_RELEASE_KEYS.iter().cloned()))
    }

    /// set configured clients
    pub fn set_clients(&mut self, clients: Vec<ConfigClient>) {
        if clients.is_empty() {
            return;
        }
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        self.config_toml.as_mut().expect("config").clients =
            Some(clients.into_iter().map(|c| c.into()).collect::<Vec<_>>());
    }

    /// the arrangement of the computers, empty when there is none
    pub fn layout(&self) -> Layout {
        self.config_toml
            .as_ref()
            .and_then(|c| c.layout.clone())
            .unwrap_or_default()
    }

    pub fn set_layout(&mut self, layout: Layout) {
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        self.config_toml.as_mut().expect("config").layout = Some(layout);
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
        if let Some(p) = self.config_path().parent() {
            fs::create_dir_all(p)?;
        }
        // a config.toml that is a link (to dotfiles) stays one: the file it
        // points to is replaced, never emptied in place where a reader (the
        // watcher of another process) could see it half written
        #[cfg(windows)]
        let target = self.config_path().to_owned();
        #[cfg(not(windows))]
        let target =
            fs::canonicalize(self.config_path()).unwrap_or_else(|_| self.config_path().to_owned());
        write_replacing(&target, new_config.as_bytes())?;

        let _ = self.watch();

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_theme_this_version_does_not_know_keeps_the_file_readable() {
        let c: ConfigToml = toml::from_str("theme = \"purple\"\nport = 4243\n").unwrap();
        assert_eq!(c.port, Some(4243));
        assert_eq!(c.theme.as_deref(), Some("purple"));
        let c: ConfigToml = toml::from_str("theme = \"Dark\"").unwrap();
        assert_eq!(
            c.theme.as_deref().and_then(Theme::from_name),
            Some(Theme::Dark)
        );
    }

    #[test]
    fn replacing_never_leaves_a_half_written_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "port = 1\n").unwrap();
        write_replacing(&path, b"port = 2\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "port = 2\n");
        assert!(!dir.path().join("config.toml.new").exists());
        // a leftover of an interrupted write does not get in the way
        fs::write(dir.path().join("config.toml.new"), "junk").unwrap();
        write_replacing(&path, b"port = 3\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "port = 3\n");
    }

    #[cfg(unix)]
    #[test]
    fn replacing_keeps_permissions_and_links() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles-config.toml");
        fs::write(&real, "port = 1\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.path().join("config.toml");
        symlink(&real, &link).unwrap();
        // what write_back does: the target of the link is replaced
        let target = fs::canonicalize(&link).unwrap();
        write_replacing(&target, b"port = 2\n").unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&link).unwrap(), "port = 2\n");
        let mode = fs::metadata(&real).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
