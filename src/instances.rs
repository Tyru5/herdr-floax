//! Session inventory, navigation, and the instance picker.
//!
//! A session supervisor holds an OS file lock for the lifetime of the login
//! shell. Old files are harmless: an unlocked record is not a live session.
//! Pane ownership is recorded separately and validated against Herdr's panes.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::{is_preset, Config, Mode};
use crate::{io_err, keybindings, watch};

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Record {
    workspace_id: String,
    cwd: String,
    backend: String,
    /// The login shell's process. 0 in records from before Floax 0.7.
    #[serde(default)]
    pid: i32,
    /// The preset this session runs (`1` to `4`); empty for the shell.
    #[serde(default)]
    preset: String,
    /// That preset's command, for the picker.
    #[serde(default)]
    command: String,
}

/// Published by the popup host, or the picker in a popup, while it runs
/// (see `claim_popup`).
#[derive(Debug, Deserialize, Serialize)]
struct PopupRecord {
    workspace_id: String,
    /// The open popup is the picker rather than a shell view.
    #[serde(default)]
    picker: bool,
    /// The preset the view shows; empty for the shell.
    #[serde(default)]
    preset: String,
}

#[derive(Clone, Debug)]
struct Instance {
    workspace_id: String,
    workspace_label: String,
    /// Split-mode view pane.
    pane_id: Option<String>,
    /// A popup-mode view is open, possibly hidden in its workspace.
    popup: bool,
    cwd: String,
    backend: String,
    /// The preset it runs, with its command; both empty for the shell.
    preset: String,
    command: String,
    workspace_exists: bool,
    /// tmux session hosting this root's shell.
    session: String,
    /// Every tmux window in this root's family (its own session plus sessions
    /// created from inside it), when there is more than one. Empty otherwise.
    windows: Vec<Window>,
}

/// One tmux window on the Floax tmux server.
#[derive(Clone, Debug, PartialEq)]
struct Window {
    session_id: String,
    session_name: String,
    window_id: String,
    index: u32,
    name: String,
    cwd: String,
    /// The window a client currently shows.
    active: bool,
    /// `HERDR_FLOAX_ROOT` of the window's session: the root session it was
    /// created from (see floating-shell.sh).
    root: Option<String>,
}

const TMUX_SOCKET: &str = "herdr-floax";
const ROOT_VAR: &str = "HERDR_FLOAX_ROOT";
const WINDOW_FORMAT: &str = "#{session_id}\t#{session_name}\t#{window_id}\t#{window_index}\t#{window_active}\t#{session_attached}\t#{pane_current_path}\t#{window_name}";

// Fixed FNV-1a encoding, rather than a process- or Rust-version-dependent hash.
fn key(text: &str) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn state_dir() -> io::Result<PathBuf> {
    let socket = std::env::var("HERDR_SOCKET_PATH").map_err(io_err)?;
    let metadata = fs::metadata(&socket)?;
    // A new server at the same socket path must not inherit old workspace IDs.
    let scope = key(&format!("{socket}:{}:{}", metadata.dev(), metadata.ino()));
    let root = std::env::var("HERDR_PLUGIN_STATE_DIR").map_err(io_err)?;
    let dir = PathBuf::from(root).join("instances").join(scope);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn session_name(dir: &Path, workspace: &str) -> String {
    format!("floax-{}", key(&format!("{}:{workspace}", dir.display())))
}

/// What a session, its view, and its locks are kept under: a workspace's
/// shell, or one of the workspace's presets.
fn slot(workspace: &str, preset: &str) -> String {
    if preset.is_empty() {
        workspace.into()
    } else {
        format!("{workspace}#{preset}")
    }
}

/// The preset this process belongs to: `HERDR_FLOAX_PRESET`, passed by the
/// action that opened its view. Empty for the shell.
pub fn env_preset() -> String {
    std::env::var("HERDR_FLOAX_PRESET")
        .ok()
        .filter(|preset| is_preset(preset))
        .unwrap_or_default()
}

/// The slot this process belongs to.
pub fn env_slot() -> io::Result<String> {
    let workspace = std::env::var("HERDR_WORKSPACE_ID").map_err(io_err)?;
    Ok(slot(&workspace, &env_preset()))
}

fn unset_preset(preset: &str) -> io::Error {
    io_err(format!(
        "Preset {preset} is not set. Add `preset_{preset} = <command>` to floax.conf."
    ))
}

pub fn session_key() -> io::Result<String> {
    Ok(session_name(&state_dir()?, &env_slot()?))
}

pub fn session_backend() -> io::Result<String> {
    let workspace = env_slot()?;
    let dir = state_dir()?;
    let backend =
        match read_record::<Record>(&dir.join(format!("session-{}.json", key(&workspace))))? {
            Some((record, true)) => record.backend,
            // The first shell exited, but other tmux windows keep the session up.
            Some((record, false))
                if record.backend == "tmux"
                    && tmux(&[
                        "has-session",
                        "-t",
                        &format!("={}", session_name(&dir, &workspace)),
                    ])
                    .is_some() =>
            {
                record.backend
            }
            _ => String::new(),
        };
    Ok(backend)
}

/// Runs a command on the Floax tmux server. `None` when tmux is missing,
/// the server is down, or the command fails: tmux state is best effort.
fn tmux(args: &[&str]) -> Option<String> {
    let out = Command::new("tmux")
        .args(["-L", TMUX_SOCKET])
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse_windows(text: &str) -> Vec<Window> {
    text.lines()
        .filter_map(|line| {
            let mut f = line.splitn(8, '\t');
            let session_id = f.next()?.into();
            let session_name = f.next()?.into();
            let window_id = f.next()?.into();
            let index = f.next()?.parse().ok()?;
            let active = f.next()? == "1";
            let attached = f.next()?.parse::<u32>().ok()? > 0;
            Some(Window {
                session_id,
                session_name,
                window_id,
                index,
                active: active && attached,
                cwd: f.next()?.into(),
                name: f.next()?.into(),
                root: None,
            })
        })
        .collect()
}

fn tmux_windows() -> Vec<Window> {
    let Some(text) = tmux(&["list-windows", "-a", "-F", WINDOW_FORMAT]) else {
        return Vec::new();
    };
    let mut windows = parse_windows(&text);
    let mut roots: Vec<(String, Option<String>)> = Vec::new();
    for window in &mut windows {
        // Root sessions are identified by name; only look up the others.
        if window.session_name.starts_with("floax-") {
            continue;
        }
        if let Some((_, root)) = roots.iter().find(|(id, _)| *id == window.session_id) {
            window.root = root.clone();
            continue;
        }
        let root =
            tmux(&["show-environment", "-t", &window.session_id, ROOT_VAR]).and_then(|out| {
                out.trim()
                    .strip_prefix(&format!("{ROOT_VAR}="))
                    .map(String::from)
            });
        roots.push((window.session_id.clone(), root.clone()));
        window.root = root;
    }
    windows
}

/// The root session's windows first, then sessions created from it.
fn family(windows: &[Window], root: &str) -> Vec<Window> {
    let mut family: Vec<Window> = windows
        .iter()
        .filter(|w| w.session_name == root || w.root.as_deref() == Some(root))
        .cloned()
        .collect();
    family.sort_by(|a, b| {
        (a.session_name != root, &a.session_name, a.index).cmp(&(
            b.session_name != root,
            &b.session_name,
            b.index,
        ))
    });
    family
}

fn lock(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    // Keep WouldBlock recognizable: a concurrent toggle is not a failure.
    file.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::WouldBlock,
            "Another Floax action is running for this workspace. Try again.",
        ),
        TryLockError::Error(error) => error,
    })?;
    Ok(file)
}

/// The shell a session runs: Herdr's `terminal.default_shell`, then
/// `$SHELL`, then `/bin/sh`, the order Herdr uses for its own panes.
fn resolve_shell(
    config: Option<&toml::Table>,
    shell: Option<String>,
    home: Option<&str>,
) -> String {
    let configured = config
        .and_then(|config| config.get("terminal")?.get("default_shell")?.as_str())
        .map(str::trim)
        .filter(|shell| !shell.is_empty())
        .map(|shell| match (shell.strip_prefix("~/"), home) {
            (Some(rest), Some(home)) => format!("{}/{rest}", home.trim_end_matches('/')),
            _ => shell.to_string(),
        });
    configured
        .or(shell.filter(|shell| !shell.is_empty()))
        .unwrap_or_else(|| "/bin/sh".into())
}

fn login_shell() -> String {
    resolve_shell(
        keybindings::herdr_config().ok().as_ref(),
        std::env::var("SHELL").ok(),
        std::env::var("HOME").ok().as_deref(),
    )
}

/// Runs *inside* dtach/abduco/tmux, so its lock survives view dismissal.
pub fn session_shell(backend: &str) -> io::Result<()> {
    let workspace_id = std::env::var("HERDR_WORKSPACE_ID").map_err(io_err)?;
    let preset = env_preset();
    let command = match preset.as_str() {
        "" => String::new(),
        preset => Config::load()
            .preset(preset)
            .map(String::from)
            .ok_or_else(|| unset_preset(preset))?,
    };
    let path = format!("session-{}.json", key(&slot(&workspace_id, &preset)));
    let mut file = lock(&state_dir()?.join(path))?;
    // A preset runs in the login shell too, so it finds what the shell would.
    let mut shell = Command::new(login_shell());
    shell.arg("-l");
    if !command.is_empty() {
        shell.args(["-c", &command]);
    }
    let mut shell = shell.spawn()?;
    let record = Record {
        workspace_id: workspace_id.clone(),
        cwd: std::env::current_dir()?.to_string_lossy().into_owned(),
        backend: backend.into(),
        pid: shell.id() as i32,
        preset,
        command,
    };
    file.set_len(0)?;
    file.write_all(serde_json::to_string(&record)?.as_bytes())?;
    file.flush()?;
    // A preset's command has no prompt to return to.
    if record.preset.is_empty() {
        watch::spawn(record.pid, move |done| finished(&workspace_id, &done));
    }
    let status = shell.wait()?;
    // Release before process::exit; stale files never count as running.
    drop(file);
    std::process::exit(status.code().unwrap_or(1));
}

/// A command finished in `workspace_id`'s shell. Shows a toast unless
/// someone is looking at the shell: its view is open in the focused
/// workspace.
fn finished(workspace_id: &str, done: &watch::Finished) {
    // Read now, so a changed floax.conf applies to running sessions.
    let cfg = Config::load();
    if !cfg.notify || done.ran.as_secs() < cfg.notify_after {
        return;
    }
    let Ok(dir) = state_dir() else { return };
    let list = api(&["workspace", "list"]).ok();
    let workspace = list
        .as_ref()
        .and_then(|list| list["workspaces"].as_array())
        .and_then(|all| all.iter().find(|w| w["workspace_id"] == workspace_id));
    let open = matches!(
        read_record::<ViewRecord>(&view_path(&dir, workspace_id)),
        Ok(Some((_, true)))
    );
    if open && workspace.is_some_and(|w| w["focused"] == true) {
        return;
    }
    let label = workspace
        .and_then(|w| w["label"].as_str())
        .filter(|label| !label.is_empty())
        .unwrap_or(workspace_id);
    notify(&watch::message(done, label));
}

fn herdr_bin() -> String {
    std::env::var("HERDR_BIN_PATH").unwrap_or_else(|_| "herdr".into())
}

/// Runs a Herdr CLI command. The inner `Err` is Herdr's error object, for
/// callers that handle specific error codes.
fn call(args: &[&str]) -> io::Result<Result<Value, Value>> {
    let out = Command::new(herdr_bin()).args(args).output()?;
    // Herdr prints results to stdout and errors to stderr, both as JSON.
    let json = if out.status.success() {
        &out.stdout
    } else {
        &out.stderr
    };
    let value: Value = serde_json::from_slice(json).map_err(|error| {
        io_err(format!(
            "Herdr {}: {error}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        ))
    })?;
    if let Some(error) = value.get("error") {
        return Ok(Err(error.clone()));
    }
    if !out.status.success() {
        return Err(io_err(format!("Herdr {}: {}", args.join(" "), value)));
    }
    value
        .get("result")
        .cloned()
        .map(Ok)
        .ok_or_else(|| io_err("Herdr response has no result"))
}

fn api(args: &[&str]) -> io::Result<Value> {
    call(args)?.map_err(|error| io_err(format!("Herdr {}: {error}", args.join(" "))))
}

/// Shows a Herdr toast. Best effort: it reports another failure.
pub fn notify(message: &str) {
    let _ = api(&["notification", "show", "herdr-floax", "--body", message]);
}

/// `(major, minor, patch)` from `herdr --version` output such as
/// `herdr 0.9.5` or `herdr 0.9.6-preview.1`.
fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    let version = text.split_whitespace().nth(1)?;
    let mut parts = version.split(['-', '+']).next()?.split('.');
    let mut next = || parts.next()?.parse().ok();
    Some((next()?, next()?, next()?))
}

/// Whether views open as Herdr popups. `auto` uses popups from Herdr 0.7.4,
/// which added them.
fn use_popup(cfg: &Config) -> bool {
    match cfg.mode {
        Mode::Popup => true,
        Mode::Split => false,
        Mode::Auto => Command::new(herdr_bin())
            .arg("--version")
            .output()
            .ok()
            .and_then(|out| parse_version(&String::from_utf8_lossy(&out.stdout)))
            .is_some_and(|version| version >= (0, 7, 4)),
    }
}

/// Held by the popup host, or the picker in a popup, for its lifetime. While
/// locked, a Floax popup is open (possibly hidden in its workspace), so a
/// busy popup slot is ours.
pub fn claim_popup(workspace: &str, preset: &str, picker: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(state_dir()?.join("popup.json"))?;
    // Block rather than fail: a popup closed to make room for this one may
    // still be exiting.
    file.lock()?;
    file.set_len(0)?;
    (&file).write_all(
        serde_json::to_string(&PopupRecord {
            workspace_id: workspace.into(),
            picker,
            preset: preset.into(),
        })?
        .as_bytes(),
    )?;
    Ok(file)
}

/// The open Floax popup, shell view or picker, if any.
fn floax_popup(dir: &Path) -> io::Result<Option<PopupRecord>> {
    Ok(match read_record::<PopupRecord>(&dir.join("popup.json"))? {
        Some((record, true)) => Some(record),
        _ => None,
    })
}

/// The slot whose Floax view popup is open, if any.
fn popup_slot(dir: &Path) -> io::Result<Option<String>> {
    Ok(floax_popup(dir)?
        .filter(|record| !record.picker)
        .map(|record| slot(&record.workspace_id, &record.preset)))
}

/// Closes the open popup. Herdr's CLI has no command for `popup.close`.
fn close_popup() -> io::Result<()> {
    let socket = std::env::var("HERDR_SOCKET_PATH").map_err(io_err)?;
    let mut stream = UnixStream::connect(socket)?;
    stream.write_all(b"{\"id\":\"herdr-floax\",\"method\":\"popup.close\",\"params\":{}}\n")?;
    let mut line = String::new();
    io::BufReader::new(stream).read_line(&mut line)?;
    let response: Value = serde_json::from_str(&line).map_err(io_err)?;
    match response.get("error") {
        None => Ok(()),
        Some(error) if error["code"] == "popup_not_open" => Ok(()),
        Some(error) => Err(io_err(format!("Herdr popup.close: {error}"))),
    }
}

/// What a new view shows, and how.
#[derive(Clone, Copy, Default)]
struct Open<'a> {
    workspace: &'a str,
    /// Empty for the workspace's shell.
    preset: &'a str,
    /// Where a new session starts. Empty when unknown.
    cwd: &'a str,
    /// A tmux session to show instead of the root session.
    attach: Option<&'a str>,
    /// A popup filling the terminal area, for resize mode.
    resizing: bool,
    /// A running shell changes to `cwd` (see `follow_input`).
    follow: bool,
}

/// Opens the Floax popup for `open.workspace`, which must be the focused
/// workspace: Herdr shows a popup only in the workspace active when it opened.
/// A popup cannot change size once open, so while `resizing` it fills the
/// terminal area and the host draws the box being resized inside it.
fn show_popup(cfg: &Config, dir: &Path, open: &Open) -> io::Result<()> {
    let Open {
        workspace,
        preset,
        cwd,
        attach,
        resizing,
        follow,
    } = *open;
    let (w, h) = if resizing {
        (100, 100)
    } else {
        cfg.shown_size(true)
    };
    let (width, height) = (format!("{w}%"), format!("{h}%"));
    // Popup processes get no HERDR_WORKSPACE_ID; pass it explicitly.
    let workspace_env = format!("HERDR_WORKSPACE_ID={workspace}");
    // Omitted when unknown, so the popup host falls back to the context.
    let cwd_env = (!cwd.is_empty()).then(|| format!("HERDR_FLOAX_CWD={cwd}"));
    let attach_env = attach.map(|session| format!("HERDR_FLOAX_ATTACH={session}"));
    let resizing_env = resizing.then(|| "HERDR_FLOAX_RESIZING=1".to_string());
    let follow_env = follow.then(|| "HERDR_FLOAX_FOLLOW=1".to_string());
    let preset_env = (!preset.is_empty()).then(|| format!("HERDR_FLOAX_PRESET={preset}"));
    let mut args = vec![
        "plugin",
        "pane",
        "open",
        "--plugin",
        "herdr-floax",
        "--entrypoint",
        "popup",
        "--placement",
        "popup",
        "--width",
        &width,
        "--height",
        &height,
        "--env",
        &workspace_env,
    ];
    for env in [
        &cwd_env,
        &attach_env,
        &resizing_env,
        &follow_env,
        &preset_env,
    ]
    .into_iter()
    .flatten()
    {
        args.extend(["--env", env]);
    }
    open_popup(dir, &args)
}

/// Replaces the open popup with one at the saved size (or filling the area
/// while `resizing`). Run detached by the popup host, which this closes; the
/// detached session keeps the shell running.
pub fn reopen_popup(resizing: bool) -> io::Result<()> {
    let workspace = std::env::var("HERDR_WORKSPACE_ID").map_err(io_err)?;
    let cwd = std::env::var("HERDR_FLOAX_CWD").unwrap_or_default();
    show_popup(
        &Config::load(),
        &state_dir()?,
        &Open {
            workspace: &workspace,
            preset: &env_preset(),
            cwd: &cwd,
            resizing,
            // Only the toggle follows: the shell stays where the user
            // left it.
            ..Open::default()
        },
    )
}

/// Published by a view host while it runs, so the fullscreen action can
/// signal it.
#[derive(Debug, Deserialize, Serialize)]
struct ViewRecord {
    pid: i32,
}

fn view_path(dir: &Path, slot: &str) -> PathBuf {
    dir.join(format!("view-{}.json", key(slot)))
}

/// Records this process as `slot`'s view for its lifetime. A popup
/// reopened at a new size starts before the one it replaces exits, so this
/// waits for that one's record in the background.
pub fn claim_view(slot: &str) {
    let Ok(path) = state_dir().map(|dir| view_path(&dir, slot)) else {
        return;
    };
    std::thread::spawn(move || {
        for _ in 0..50 {
            if let Ok(mut file) = lock(&path) {
                let record = serde_json::to_string(&ViewRecord {
                    pid: std::process::id() as i32,
                });
                if file.set_len(0).is_ok() {
                    let _ = file.write_all(record.unwrap_or_default().as_bytes());
                }
                // Held until the process exits.
                std::mem::forget(file);
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
}

/// The `herdr-floax.fullscreen` action: toggles the open view of this
/// workspace, or opens one fullscreen. Inside a popup the host handles the
/// binding itself, so this runs for split views and the CLI.
pub fn fullscreen() -> io::Result<()> {
    let dir = state_dir()?;
    let workspace = match std::env::var("HERDR_WORKSPACE_ID") {
        Ok(workspace) => workspace,
        Err(_) => text(&api(&["pane", "current"])?["pane"], "workspace_id")?.into(),
    };
    // Pressed in a preset's split view, it is that view's; else the shell's.
    let preset = api(&["pane", "current"])
        .ok()
        .and_then(|current| pane_preset(&current["pane"], &dir))
        .unwrap_or_default();
    let slot = slot(&workspace, &preset);
    let split = || -> io::Result<Option<Value>> {
        let result = api(&["pane", "list", "--workspace", &workspace])?;
        Ok(floating_pane(array(&result, "panes")?, &dir, &preset))
    };
    // A split view publishes its record from a thread just after it opens,
    // so a press right after opening waits briefly for it.
    let mut waits = 0;
    loop {
        if let Some((record, true)) = read_record::<ViewRecord>(&view_path(&dir, &slot))? {
            // SAFETY: kill only sends a signal; the record's lock shows the
            // process is still the view that wrote it.
            if unsafe { libc::kill(record.pid, libc::SIGUSR1) } == 0 {
                // A split view the user focused away from is no longer
                // zoomed; show it, as the toggle does. A popup in this
                // workspace takes the binding itself, so this is a split
                // view or the CLI.
                if let Some(pane) = split()? {
                    if pane["focused"] != true {
                        focus_pane(text(&pane, "pane_id")?)?;
                    }
                }
                return Ok(());
            }
        }
        waits += 1;
        if waits > 10 || (waits == 1 && split()?.is_none()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    toggle_with(true, &preset)
}

/// The `herdr-floax.toggle` action, or `herdr-floax.preset-N` when `preset`
/// is `N`.
pub fn toggle(preset: &str) -> io::Result<()> {
    if !preset.is_empty() && !is_preset(preset) {
        return Err(io_err(format!("There is no preset {preset}")));
    }
    toggle_with(false, preset)
}

/// Runs a `plugin pane open --placement popup` command. Herdr allows one
/// popup per server. A Floax popup (a shell view left open, hidden, in
/// another workspace, or the picker or popup host this replaces) makes the
/// open fail with ui_busy. Close it (a shell's session survives) and retry
/// until Herdr frees the slot. ui_busy also means Settings, copy mode, or
/// another popup or dialog is up; never close those. popup.close names no
/// popup, so a Floax popup replaced by another in the instant between check
/// and close is the one case this cannot rule out.
fn open_popup(dir: &Path, args: &[&str]) -> io::Result<()> {
    let busy = || io_err("Another Herdr popup or dialog is open. Close it and try again.");
    let mut closed = false;
    // Polls after our popup's host exited, while Herdr frees the slot.
    let mut after_exit = 0;
    for _ in 0..40 {
        match call(args)? {
            Ok(_) => return Ok(()),
            Err(error) if error["code"] == "ui_busy" => {
                let ours = floax_popup(dir)?.is_some();
                if !closed {
                    if !ours {
                        return Err(busy());
                    }
                    close_popup()?;
                    closed = true;
                } else if !ours {
                    after_exit += 1;
                    if after_exit > 4 {
                        return Err(busy());
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(io_err(format!("Herdr plugin pane open: {error}"))),
        }
    }
    Err(busy())
}

fn array<'a>(result: &'a Value, field: &str) -> io::Result<&'a Vec<Value>> {
    result[field]
        .as_array()
        .ok_or_else(|| io_err(format!("Herdr response has no {field} list")))
}

fn text<'a>(value: &'a Value, field: &str) -> io::Result<&'a str> {
    value[field]
        .as_str()
        .ok_or_else(|| io_err(format!("Herdr response has no {field}")))
}

/// The preset `pane` shows (empty for the shell), when it is a Floax split
/// view: one whose recorded identity still matches.
fn pane_preset(pane: &Value, dir: &Path) -> Option<String> {
    let id = pane["pane_id"].as_str()?;
    let bytes = fs::read(dir.join(format!("pane-{}.json", key(id)))).ok()?;
    let saved: Value = serde_json::from_slice(&bytes).ok()?;
    (saved["pane_id"] == pane["pane_id"] && saved["terminal_id"] == pane["terminal_id"])
        .then(|| saved["preset"].as_str().unwrap_or_default().to_string())
}

/// Every Floax split view among `panes`, with the preset it shows.
fn floating_panes(panes: &[Value], dir: &Path) -> Vec<(Value, String)> {
    panes
        .iter()
        .filter_map(|pane| Some((pane.clone(), pane_preset(pane, dir)?)))
        .collect()
}

/// `preset`'s split view among `panes`, which are one workspace's.
fn floating_pane(panes: &[Value], dir: &Path, preset: &str) -> Option<Value> {
    floating_panes(panes, dir)
        .into_iter()
        .find(|(_, shown)| shown == preset)
        .map(|(pane, _)| pane)
}

fn remember_pane(pane: &Value, dir: &Path, preset: &str) -> io::Result<()> {
    let id = text(pane, "pane_id")?;
    // Store stable identity only. Labels, cwd, and focus can all change.
    let mut pending = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(
        &mut pending,
        &json!({
            "pane_id": id,
            "terminal_id": text(pane, "terminal_id")?,
            "preset": preset,
        }),
    )?;
    // Concurrent registration and inventory reads see either complete version.
    pending
        .persist(dir.join(format!("pane-{}.json", key(id))))
        .map_err(|error| error.error)?;
    Ok(())
}

pub fn register_view() -> io::Result<()> {
    let id = std::env::var("HERDR_PANE_ID").map_err(io_err)?;
    let result = api(&["pane", "get", &id])?;
    remember_pane(&result["pane"], &state_dir()?, &env_preset())
}

/// A record and whether its writer still holds the lock.
fn read_record<T: DeserializeOwned>(path: &Path) -> io::Result<Option<(T, bool)>> {
    let mut file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    // Shared, so concurrent readers never mistake each other for the writer,
    // which holds an exclusive lock.
    let locked = match file.try_lock_shared() {
        Ok(()) => false, // Unlocked means the writer exited.
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(error)) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    // The supervisor may be between acquiring its lock and publishing JSON.
    Ok(serde_json::from_slice(&bytes).ok().map(|r| (r, locked)))
}

fn inventory(
    dir: &Path,
    workspaces: &[Value],
    panes: &[Value],
    windows: &[Window],
) -> io::Result<Vec<Instance>> {
    let views = floating_panes(panes, dir);
    let popup = popup_slot(dir)?;
    let mut instances = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if !path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("session-"))
        {
            continue;
        }
        let Some((record, locked)) = read_record::<Record>(&path)? else {
            continue;
        };
        let slot = slot(&record.workspace_id, &record.preset);
        let session = session_name(dir, &slot);
        let family = if record.backend == "tmux" {
            family(windows, &session)
        } else {
            Vec::new()
        };
        // A tmux session outlives its first shell while other windows remain.
        if !locked && !family.iter().any(|w| w.session_name == session) {
            continue;
        }
        let workspace = workspaces
            .iter()
            .find(|w| w["workspace_id"] == record.workspace_id);
        let pane = views
            .iter()
            .find(|(p, preset)| {
                p["workspace_id"] == record.workspace_id && *preset == record.preset
            })
            .map(|(pane, _)| pane);
        instances.push(Instance {
            workspace_label: workspace
                .and_then(|w| w["label"].as_str())
                .filter(|label| !label.is_empty())
                .unwrap_or(&record.workspace_id)
                .into(),
            pane_id: pane.and_then(|p| p["pane_id"].as_str()).map(String::from),
            popup: popup.as_ref() == Some(&slot),
            workspace_exists: workspace.is_some(),
            workspace_id: record.workspace_id,
            cwd: record.cwd,
            backend: record.backend,
            preset: record.preset,
            command: record.command,
            session,
            windows: if family.len() > 1 { family } else { Vec::new() },
        });
    }
    // A workspace's shell, then its presets.
    instances.sort_by(|a, b| {
        (&a.workspace_label, &a.workspace_id, &a.preset).cmp(&(
            &b.workspace_label,
            &b.workspace_id,
            &b.preset,
        ))
    });
    Ok(instances)
}

fn load_inventory() -> io::Result<Vec<Instance>> {
    let workspaces = api(&["workspace", "list"])?;
    let panes = api(&["pane", "list"])?;
    let dir = state_dir()?;
    // Only tmux sessions have windows; skip the tmux calls otherwise.
    let windows = if tmux_records(&dir) {
        tmux_windows()
    } else {
        Vec::new()
    };
    inventory(
        &dir,
        array(&workspaces, "workspaces")?,
        array(&panes, "panes")?,
        &windows,
    )
}

fn tmux_records(dir: &Path) -> bool {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            entry.file_name().to_string_lossy().starts_with("session-")
                && fs::read(entry.path())
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Record>(&bytes).ok())
                    .is_some_and(|r| r.backend == "tmux")
        })
}

fn focus_pane(id: &str) -> io::Result<()> {
    let result = api(&["plugin", "pane", "focus", id])?;
    // Herdr 0.9.5 plugin focus changes app state but not the attached clients'
    // visible workspace/tab. Explicit tab focus propagates that navigation.
    api(&[
        "tab",
        "focus",
        text(&result["plugin_pane"]["pane"], "tab_id")?,
    ])?;
    api(&["pane", "zoom", id, "--on"])?;
    Ok(())
}

/// Opens `open`'s split view beside pane `target`, in the pane's workspace.
fn open_floating(target: &str, dir: &Path, open: &Open) -> io::Result<String> {
    let cwd_env = format!("HERDR_FLOAX_CWD={}", open.cwd);
    let attach_env = open
        .attach
        .map(|session| format!("HERDR_FLOAX_ATTACH={session}"));
    let follow_env = open.follow.then(|| "HERDR_FLOAX_FOLLOW=1".to_string());
    let preset_env =
        (!open.preset.is_empty()).then(|| format!("HERDR_FLOAX_PRESET={}", open.preset));
    let mut args = vec![
        "plugin",
        "pane",
        "open",
        "--plugin",
        "herdr-floax",
        "--entrypoint",
        "floating",
        "--placement",
        "split",
        "--direction",
        "right",
        "--target-pane",
        target,
        "--env",
        &cwd_env,
        "--focus",
    ];
    for env in [&attach_env, &follow_env, &preset_env]
        .into_iter()
        .flatten()
    {
        args.extend(["--env", env]);
    }
    let result = api(&args)?;
    let pane = &result["plugin_pane"]["pane"];
    remember_pane(pane, dir, open.preset)?;
    Ok(text(pane, "pane_id")?.into())
}

/// Whether `slot`'s session outlives its view: it runs in dtach, abduco, or
/// tmux rather than as a plain shell.
fn detachable(dir: &Path, slot: &str) -> io::Result<bool> {
    Ok(
        read_record::<Record>(&dir.join(format!("session-{}.json", key(slot))))?
            .is_some_and(|(record, _)| record.backend != "plain"),
    )
}

/// Shells whose prompt can take a `cd`, besides the configured login shell.
const SHELLS: [&str; 10] = [
    "sh", "bash", "zsh", "fish", "dash", "ksh", "mksh", "tcsh", "csh", "ash",
];

/// Whether `command`, a process name such as `-zsh`, is a shell.
fn is_shell(command: &str, login_shell: &str) -> bool {
    let name = |text: &str| -> String {
        let base = text.trim().rsplit('/').next().unwrap_or_default();
        base.trim_start_matches('-').to_string()
    };
    let command = name(command);
    !command.is_empty() && (SHELLS.contains(&command.as_str()) || command == name(login_shell))
}

/// Whether process `pid` holds its terminal: a shell at its prompt, rather
/// than one waiting for a command to finish.
fn at_prompt(pid: i32) -> bool {
    let out = Command::new("ps")
        .args(["-o", "tpgid=,pgid=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else { return false };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut ids = text.split_whitespace().map(str::parse::<i32>);
    matches!((ids.next(), ids.next()), (Some(Ok(terminal)), Some(Ok(group))) if terminal > 0 && terminal == group)
}

/// Process `pid`'s working directory: from `/proc` on Linux, else `lsof`.
fn process_cwd(pid: i32) -> Option<PathBuf> {
    if let Ok(cwd) = fs::read_link(format!("/proc/{pid}/cwd")) {
        return Some(cwd);
    }
    let out = Command::new("lsof")
        .args(["-a", "-d", "cwd", "-Fn", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|line| line.strip_prefix('n'))
        .map(PathBuf::from)
}

/// The keys that move a shell in `current` to `target`; `None` when it is
/// already there or the path cannot be typed safely. The leading space
/// keeps the line out of the history of shells set up to skip such lines.
fn follow_keys(current: &Path, target: &Path) -> Option<Vec<u8>> {
    let text = target.to_str()?;
    if !target.is_absolute() || text.chars().any(char::is_control) {
        return None;
    }
    let resolved = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    if resolved(current) == resolved(target) {
        return None;
    }
    Some(format!(" cd '{}'\r", text.replace('\'', "'\\''")).into_bytes())
}

/// `follow_cwd`: the keys a view types into its workspace's running shell so
/// it changes to the directory the toggle was pressed in. `None` unless the
/// shell is waiting at its prompt somewhere else: a running command, an
/// editor, or a REPL must never be typed into. A new session starts in that
/// directory anyway.
pub fn follow_input() -> Option<Vec<u8>> {
    let target = std::env::var("HERDR_FLOAX_CWD").ok()?;
    // A preset's command is not a shell to type into.
    if !Path::new(&target).is_dir() || !env_preset().is_empty() {
        return None;
    }
    let workspace = std::env::var("HERDR_WORKSPACE_ID").ok()?;
    let dir = state_dir().ok()?;
    let path = dir.join(format!("session-{}.json", key(&workspace)));
    let (record, locked) = read_record::<Record>(&path).ok()??;
    let current = match record.backend.as_str() {
        // The window the view will show: tmux knows what runs there.
        "tmux" => {
            let session = std::env::var("HERDR_FLOAX_ATTACH")
                .ok()
                .filter(|session| !session.is_empty())
                .unwrap_or_else(|| format!("={}", session_name(&dir, &workspace)));
            let out = tmux(&[
                "display-message",
                "-p",
                "-t",
                &format!("{session}:"),
                "#{pane_current_command}\t#{pane_current_path}",
            ])?;
            let (command, cwd) = out.trim_end_matches('\n').split_once('\t')?;
            if !is_shell(command, &login_shell()) {
                return None;
            }
            PathBuf::from(cwd)
        }
        "dtach" | "abduco" if locked && record.pid > 0 && at_prompt(record.pid) => {
            process_cwd(record.pid)?
        }
        // A plain shell does not outlive its view; older records have no
        // process to check.
        _ => return None,
    };
    follow_keys(&current, Path::new(&target))
}

/// `open_fullscreen`: the fullscreen action with no view to signal. It
/// only opens a view, fullscreen; a view it could not signal, such as one
/// started before Floax had fullscreen, is left alone.
fn toggle_with(open_fullscreen: bool, preset: &str) -> io::Result<()> {
    let old_view =
        || io_err("This Floax window cannot go fullscreen. Hide and reopen it, then try again.");
    let dir = state_dir()?;
    let current = api(&["pane", "current"])?;
    let workspace = std::env::var("HERDR_WORKSPACE_ID")
        .unwrap_or(text(&current["pane"], "workspace_id")?.into());
    // Serialize rapid toggles so two actions cannot both decide to create.
    // A second press while the first is still working does nothing.
    let this = slot(&workspace, preset);
    let _guard = match lock(&dir.join(format!("toggle-{}", key(&this)))) {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
        guard => guard?,
    };
    // An open popup is dismissed in either mode. While it shows, its host
    // handles the toggle key, so normally only the CLI reaches this.
    if popup_slot(&dir)?.as_deref() == Some(this.as_str()) {
        return if open_fullscreen {
            Err(old_view())
        } else {
            close_popup()
        };
    }
    let result = api(&["pane", "list", "--workspace", &workspace])?;
    let panes = array(&result, "panes")?;
    let split = floating_pane(panes, &dir, preset);
    // A view that is open can still be dismissed.
    if split.is_none() && !preset.is_empty() && Config::load().preset(preset).is_none() {
        return Err(unset_preset(preset));
    }
    if !open_fullscreen {
        return show_or_hide(&dir, &workspace, preset, &current, panes, split.as_ref());
    }
    if split.is_some() {
        return Err(old_view());
    }
    // Saved before the open, since the view reads it as it starts; put
    // back if the open fails, so later opens are not fullscreen.
    let path =
        crate::config::Saved::path().ok_or_else(|| io_err("HERDR_PLUGIN_STATE_DIR is unset"))?;
    let before = crate::config::Saved::load_from(Some(&path));
    let full = crate::config::Saved {
        fullscreen: true,
        ..before.clone()
    };
    full.store(&path)?;
    let result = show_or_hide(&dir, &workspace, preset, &current, panes, None);
    // Unless another view saved a change meanwhile.
    if result.is_err() && crate::config::Saved::load_from(Some(&path)) == full {
        let _ = before.store(&path);
    }
    result
}

/// Opens, focuses, or dismisses the view of `workspace`'s shell, or of its
/// `preset`: `split` is that view when it is a split. Run under the toggle
/// lock.
fn show_or_hide(
    dir: &Path,
    workspace: &str,
    preset: &str,
    current: &Value,
    panes: &[Value],
    split: Option<&Value>,
) -> io::Result<()> {
    let this = slot(workspace, preset);
    // A plain shell lives only as long as its view, so a split view hosting
    // one keeps working as a split; a popup could not take over its session.
    let plain = split.is_some()
        && read_record::<Record>(&dir.join(format!("session-{}.json", key(&this))))?
            .is_some_and(|(record, locked)| locked && record.backend == "plain");
    let cfg = Config::load();
    let open = Open {
        workspace,
        preset,
        // Only a shell has a prompt to type a `cd` at.
        follow: cfg.follow_cwd && preset.is_empty(),
        ..Open::default()
    };
    if !plain && use_popup(&cfg) {
        // A split view left by split mode or Floax 0.4 becomes a popup. When
        // invoked from it, closing it is the dismissal.
        if let Some(pane) = split {
            let id = text(pane, "pane_id")?;
            if current["pane"]["pane_id"] == pane["pane_id"] {
                return api(&["plugin", "pane", "close", id]).map(drop);
            }
        }
        let cwd = panes
            .iter()
            .find(|p| p["focused"] == true)
            .and_then(|p| p["cwd"].as_str())
            .unwrap_or("");
        show_popup(&cfg, dir, &Open { cwd, ..open })?;
        // Close the split view only once the popup has replaced it, so a
        // failed open leaves it in place. Its session survives the close.
        if let Some(pane) = split {
            api(&["plugin", "pane", "close", text(pane, "pane_id")?])?;
        }
        return Ok(());
    }
    if let Some(pane) = split {
        let id = text(pane, "pane_id")?;
        if pane["focused"] == true {
            api(&["plugin", "pane", "close", id])?;
        } else {
            focus_pane(id)?;
        }
    } else {
        // The workspace's other Floax views, such as a preset's while this
        // opens the shell: never the pane to split.
        let others = floating_panes(panes, dir);
        let mut free = panes.iter().filter(|p| {
            !others
                .iter()
                .any(|(other, _)| other["pane_id"] == p["pane_id"])
        });
        let target = free
            .clone()
            .find(|p| p["focused"] == true)
            .or_else(|| free.next())
            .ok_or_else(|| io_err("Workspace has no target pane"))?;
        // This view takes their place, as one popup replaces another. A
        // plain shell would end with its view, so that one stays.
        for (pane, shown) in &others {
            if detachable(dir, &slot(workspace, shown))? {
                api(&["plugin", "pane", "close", text(pane, "pane_id")?])?;
            }
        }
        let cwd = target["cwd"].as_str().unwrap_or("");
        let id = open_floating(text(target, "pane_id")?, dir, &Open { cwd, ..open })?;
        focus_pane(&id)?;
    }
    Ok(())
}

pub fn open_picker() -> io::Result<()> {
    let dir = state_dir()?;
    let cfg = Config::load();
    if use_popup(&cfg) {
        let (w, h) = cfg.shown_size(true);
        let (width, height) = (format!("{w}%"), format!("{h}%"));
        // Popup processes get no HERDR_WORKSPACE_ID. The picker returns to
        // this workspace to show a navigation error.
        let workspace_env = std::env::var("HERDR_WORKSPACE_ID")
            .ok()
            .map(|workspace| format!("HERDR_WORKSPACE_ID={workspace}"));
        let mut args = vec![
            "plugin",
            "pane",
            "open",
            "--plugin",
            "herdr-floax",
            "--entrypoint",
            "instances",
            "--placement",
            "popup",
            "--width",
            &width,
            "--height",
            &height,
        ];
        if let Some(env) = &workspace_env {
            args.extend(["--env", env]);
        }
        // Opened from the popup host, this closes the host to free the slot.
        return open_popup(&dir, &args);
    }
    // A Floax popup, which split mode still reveals, would cover the split.
    if floax_popup(&dir)?.is_some() {
        close_popup()?;
    }
    let result = api(&[
        "plugin",
        "pane",
        "open",
        "--plugin",
        "herdr-floax",
        "--entrypoint",
        "instances",
        "--placement",
        "split",
        "--direction",
        "right",
        "--focus",
    ])?;
    focus_pane(text(&result["plugin_pane"]["pane"], "pane_id")?)
}

/// Shows `window` in every tmux client attached to this root's family. A
/// workspace has at most one view, so in practice that is one client.
fn show_window(fresh: &Instance, window: &Window) -> io::Result<()> {
    tmux(&["select-window", "-t", &window.window_id])
        .ok_or_else(|| io_err("Window has closed. Press r to refresh."))?;
    let clients = tmux(&["list-clients", "-F", "#{client_name}\t#{session_name}"]);
    for line in clients.as_deref().unwrap_or_default().lines() {
        let Some((client, session)) = line.split_once('\t') else {
            continue;
        };
        let in_family =
            session == fresh.session || fresh.windows.iter().any(|w| w.session_name == session);
        if in_family && session != window.session_name {
            tmux(&["switch-client", "-c", client, "-t", &window.session_id]);
        }
    }
    Ok(())
}

/// `picker_in_popup`: the picker runs in a popup, so it has no pane.
fn navigate(instance: &Instance, window: Option<&Window>, picker_in_popup: bool) -> io::Result<()> {
    // Refresh before acting: the selected session or its view may have exited.
    let fresh = load_inventory()?
        .into_iter()
        .find(|i| i.workspace_id == instance.workspace_id && i.preset == instance.preset)
        .ok_or_else(|| io_err("Session has exited. Press r to refresh."))?;
    if !fresh.workspace_exists {
        return Err(io_err(
            "Workspace was closed. This session cannot be reattached here.",
        ));
    }
    let window = match window {
        Some(w) => Some(
            fresh
                .windows
                .iter()
                .find(|f| f.window_id == w.window_id)
                .ok_or_else(|| io_err("Window has closed. Press r to refresh."))?,
        ),
        None => None,
    };
    if let Some(window) = window {
        show_window(&fresh, window)?;
    }
    // A new view attaches the root session unless told otherwise.
    let attach = window
        .filter(|w| w.session_name != fresh.session)
        .map(|w| w.session_id.as_str());
    // An existing view, split pane or popup, is revealed whichever mode is
    // configured; the mode only decides how a new view opens.
    let target = if let Some(id) = fresh.pane_id.clone() {
        id
    } else {
        // Lock before leaving the picker's workspace, so a failure here
        // still shows in the picker.
        let dir = state_dir()?;
        let this = slot(&fresh.workspace_id, &fresh.preset);
        let _guard = lock(&dir.join(format!("toggle-{}", key(&this))))?;
        // A toggle could have opened or closed a view while we were refreshing.
        let result = api(&["pane", "list", "--workspace", &fresh.workspace_id])?;
        let panes = array(&result, "panes")?;
        let popup = popup_slot(&dir)?.as_deref() == Some(this.as_str());
        let cfg = Config::load();
        let open = Open {
            workspace: &fresh.workspace_id,
            preset: &fresh.preset,
            cwd: &fresh.cwd,
            attach,
            ..Open::default()
        };
        if let Some(pane) = floating_pane(panes, &dir, &fresh.preset) {
            text(&pane, "pane_id")?.into()
        } else if picker_in_popup {
            // The picker holds Herdr's one popup slot. Closing it to open the
            // session's popup ends this process, so a helper does both.
            return run_helper(&[
                "--finish-popup-navigation",
                &fresh.workspace_id,
                &fresh.cwd,
                attach.unwrap_or_default(),
                &fresh.preset,
            ]);
        } else if popup || use_popup(&cfg) {
            // A popup shows only in the workspace active when it opened. An
            // open Floax popup reappears when its workspace is focused again.
            api(&["workspace", "focus", &fresh.workspace_id])?;
            if !popup {
                show_popup(&cfg, &dir, &open)?;
            }
            // The picker exits next, which closes its split under the popup.
            return Ok(());
        } else {
            // Never another Floax view, such as the workspace's shell
            // while this opens one of its presets.
            let target = panes
                .iter()
                .find(|pane| pane_preset(pane, &dir).is_none())
                .ok_or_else(|| io_err("Workspace has no target pane"))?;
            open_floating(text(target, "pane_id")?, &dir, &open)?
        }
    };
    if picker_in_popup {
        // The picker exits next, which closes its popup over the pane.
        return focus_pane(&target);
    }
    // Herdr kills the picker's entire OS session on close. The helper must
    // survive that close to zoom AFTER split removal clears the tab's zoom.
    run_helper(&["--finish-navigation", &target])
}

/// Runs this binary with `args` in its own OS session, so it survives the
/// picker closing, and waits for it.
fn run_helper(args: &[&str]) -> io::Result<()> {
    let mut command = Command::new(std::env::current_exe()?);
    command.args(args);
    // SAFETY: setsid is async-signal-safe; no allocations or locks after fork.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // Keep the picker alive until the helper closes it. Pipes isolate helper
    // I/O from the dying PTY and let pre-close failures remain visible here.
    let output = command.output()?;
    if !output.status.success() {
        return Err(io_err(String::from_utf8_lossy(&output.stderr)));
    }
    Ok(())
}

pub fn finish_navigation(target: &str) -> io::Result<()> {
    let picker = std::env::var("HERDR_PANE_ID").map_err(io_err)?;
    // A successful close response is the layout-removal barrier. No sleep or
    // process-exit polling: those can race Herdr's asynchronous pane cleanup.
    api(&["plugin", "pane", "close", &picker])?;
    focus_pane(target)
}

/// Opens `workspace`'s popup from a picker in a popup, which `open_popup`
/// closes to free Herdr's popup slot. `attach` is empty for the root
/// session, `preset` for the shell.
pub fn finish_popup_navigation(
    workspace: &str,
    cwd: &str,
    attach: &str,
    preset: &str,
) -> io::Result<()> {
    let dir = state_dir()?;
    // A popup shows only in the workspace active when it opened.
    let result = api(&["workspace", "focus", workspace]).and_then(|_| {
        let open = Open {
            workspace,
            preset,
            cwd,
            attach: (!attach.is_empty()).then_some(attach),
            ..Open::default()
        };
        show_popup(&Config::load(), &dir, &open)
    });
    if let Err(error) = &result {
        // The picker shows the error while it is still open; after it
        // closed, only a toast can. Unsure, show the toast.
        if !floax_popup(&dir).is_ok_and(|popup| popup.is_some_and(|p| p.picker)) {
            notify(&error.to_string());
            return Ok(());
        }
    }
    result
}

/// Ends `instance`'s session with everything running in it, or only
/// `window` of it.
fn end_session(dir: &Path, instance: &Instance, window: Option<&Window>) -> io::Result<()> {
    if let Some(window) = window {
        return tmux(&["kill-window", "-t", &window.window_id])
            .map(drop)
            .ok_or_else(|| io_err("Window has closed. Press r to refresh."));
    }
    if instance.backend == "tmux" {
        // Sessions created from inside it go with it. Either may already
        // be gone.
        let mut children: Vec<&str> = instance
            .windows
            .iter()
            .filter(|w| w.session_name != instance.session)
            .map(|w| w.session_id.as_str())
            .collect();
        children.dedup();
        for session in children {
            tmux(&["kill-session", "-t", session]);
        }
        tmux(&["kill-session", "-t", &format!("={}", instance.session)]);
        return Ok(());
    }
    let this = slot(&instance.workspace_id, &instance.preset);
    let path = dir.join(format!("session-{}.json", key(&this)));
    // Whether the supervisor still runs. Its lock shows the recorded
    // process is still its shell, not a reused process ID.
    let signal = |signal: i32| -> io::Result<bool> {
        match read_record::<Record>(&path)? {
            Some((record, true)) if record.pid > 0 => {
                // SAFETY: kill only sends a signal.
                unsafe { libc::kill(record.pid, signal) };
                Ok(true)
            }
            Some((_, true)) => Err(io_err(
                "This session was started by an older Floax. Exit its shell to end it.",
            )),
            _ => Ok(false),
        }
    };
    // A hangup, as when its terminal closes: the shell ends its jobs.
    if !signal(libc::SIGHUP)? {
        return Ok(());
    }
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(50));
        if !matches!(read_record::<Record>(&path)?, Some((_, true))) {
            return Ok(());
        }
    }
    signal(libc::SIGKILL).map(drop)
}

/// The picker's kill: ends the selected session or window, then returns the
/// inventory without it.
fn kill(instance: &Instance, window: Option<&Window>) -> io::Result<Vec<Instance>> {
    let find = |list: &[Instance]| {
        list.iter()
            .find(|i| i.workspace_id == instance.workspace_id && i.preset == instance.preset)
            .cloned()
    };
    // Refresh before acting: the selection may have exited or changed.
    let fresh = find(&load_inventory()?)
        .ok_or_else(|| io_err("Session has exited. Press r to refresh."))?;
    let window = window
        .map(|w| {
            fresh
                .windows
                .iter()
                .find(|f| f.window_id == w.window_id)
                .ok_or_else(|| io_err("Window has closed. Press r to refresh."))
        })
        .transpose()?;
    end_session(&state_dir()?, &fresh, window)?;
    // The shell takes a moment to go.
    let mut list = load_inventory()?;
    for _ in 0..20 {
        let alive = find(&list).is_some_and(|i| {
            window.is_none_or(|w| i.windows.iter().any(|f| f.window_id == w.window_id))
        });
        if !alive {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
        list = load_inventory()?;
    }
    Ok(list)
}

/// The question the picker asks before `kill`.
fn kill_prompt(instance: &Instance, window: Option<&Window>) -> String {
    let what = match window {
        Some(w) => format!("window {} {}", w.index, w.name),
        None if instance.preset.is_empty() => {
            format!("{}'s floating shell", instance.workspace_label)
        }
        None => format!(
            "{}'s preset {} ({})",
            instance.workspace_label, instance.preset, instance.command
        ),
    };
    format!("End {what} and everything running in it? y ends it · any other key cancels")
}

fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Picker rows: each root, followed by its nested windows.
fn rows(instances: &[Instance]) -> Vec<(usize, Option<usize>)> {
    instances
        .iter()
        .enumerate()
        .flat_map(|(n, i)| {
            std::iter::once((n, None)).chain((0..i.windows.len()).map(move |c| (n, Some(c))))
        })
        .collect()
}

fn window_line(instance: &Instance, child: usize) -> Line<'static> {
    let w = &instance.windows[child];
    let branch = if child + 1 == instance.windows.len() {
        "└─"
    } else {
        "├─"
    };
    // Root-session windows show only their index; other sessions are named.
    let session = if w.session_name == instance.session {
        String::new()
    } else {
        format!("{}:", clean(&w.session_name))
    };
    let active = if w.active { " · active" } else { "" };
    Line::from(vec![
        Span::styled(format!("  {branch} "), Style::default().fg(Color::DarkGray)),
        Span::raw(format!("{session}{} {}", w.index, clean(&w.name))),
        Span::styled(
            format!(" · {}{active}", clean(&w.cwd)),
            Style::default().fg(Color::DarkGray),
        ),
    ])
}

/// `framed`: Herdr already frames a popup, so the picker draws no border.
fn draw_picker(
    frame: &mut Frame,
    instances: &[Instance],
    state: &mut ListState,
    message: &str,
    framed: bool,
    confirming: bool,
) {
    let area = frame.area();
    let title = if confirming {
        " Floax · end session? ".into()
    } else if message.is_empty() {
        format!(" Floax · {} running sessions ", instances.len())
    } else {
        " Floax · refresh needed ".into()
    };
    let block = if framed {
        Block::new()
    } else {
        Block::bordered()
    }
    .title(title)
    .title_bottom(" ↑↓/jk select · Enter jump/reattach · x end · r refresh · Esc close ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let [list, status] = Layout::vertical([Constraint::Min(0), Constraint::Length(2)]).areas(inner);
    let rows: Vec<ListItem> = rows(instances)
        .into_iter()
        .map(|(n, child)| {
            let i = &instances[n];
            if let Some(c) = child {
                return ListItem::new(window_line(i, c));
            }
            let status = if !i.workspace_exists {
                "workspace closed"
            } else if i.pane_id.is_some() || i.popup {
                "open"
            } else {
                "detached"
            };
            let windows = if i.windows.is_empty() {
                String::new()
            } else {
                format!(" · {} windows", i.windows.len())
            };
            let preset = if i.preset.is_empty() {
                String::new()
            } else {
                format!(" · preset {}: {}", clean(&i.preset), clean(&i.command))
            };
            ListItem::new(vec![
                Line::from(format!(
                    "{} [{}]{preset} · {status} · {}{windows}",
                    clean(&i.workspace_label),
                    clean(&i.workspace_id),
                    clean(&i.backend)
                )),
                Line::from(format!("  Launch directory: {}", clean(&i.cwd))),
            ])
        })
        .collect();
    frame.render_stateful_widget(
        List::new(rows)
            .highlight_symbol("> ")
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED)),
        list,
        state,
    );
    let message = if message.is_empty() && instances.is_empty() {
        "No running Floax sessions. Esc closes this list."
    } else {
        message
    };
    frame.render_widget(
        Paragraph::new(clean(message)).wrap(ratatui::widgets::Wrap { trim: false }),
        status,
    );
}

pub fn picker() -> io::Result<()> {
    // Herdr gives popup processes no pane ID.
    let in_popup = std::env::var_os("HERDR_PANE_ID").is_none();
    // Without one from the opener, the popup's invocation context has it.
    let origin = std::env::var("HERDR_WORKSPACE_ID")
        .ok()
        .filter(|workspace| !workspace.is_empty())
        .or_else(|| {
            let context = std::env::var("HERDR_PLUGIN_CONTEXT_JSON").ok()?;
            let context: Value = serde_json::from_str(&context).ok()?;
            context["workspace_id"].as_str().map(String::from)
        });
    // Held until exit, so opening a popup from here may close the picker.
    // Waits for a popup host this replaces to exit, so the list below
    // shows its session as detached.
    // A popup that closes before drawing shows nothing, so use a toast.
    let _claim = in_popup
        .then(|| claim_popup(origin.as_deref().unwrap_or_default(), "", true))
        .transpose()
        .inspect_err(|error| notify(&error.to_string()))?;
    // Outside a popup, Herdr handles the instances binding itself.
    let mut keys = in_popup.then(crate::popup::PickerKeys::load);
    // Keep API failures visible, rather than turning them into an empty count.
    let initial = load_inventory();
    let mut message = initial
        .as_ref()
        .err()
        .map(ToString::to_string)
        .unwrap_or_default();
    let mut instances = initial.unwrap_or_default();
    let mut entries = rows(&instances);
    let mut state = ListState::default().with_selected((!entries.is_empty()).then_some(0));
    // The row `x` was pressed on, until the next key answers.
    let mut confirm: Option<usize> = None;
    ratatui::crossterm::terminal::enable_raw_mode()?;
    ratatui::crossterm::execute!(
        io::stdout(),
        ratatui::crossterm::terminal::EnterAlternateScreen
    )?;
    let result = (|| -> io::Result<()> {
        let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        loop {
            terminal.draw(|f| {
                draw_picker(
                    f,
                    &instances,
                    &mut state,
                    &message,
                    in_popup,
                    confirm.is_some(),
                )
            })?;
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind == KeyEventKind::Release {
                continue;
            }
            if let Some(keys) = keys.as_mut() {
                if keys.closes(&key) {
                    break;
                }
                if keys.armed() {
                    continue;
                }
            }
            if let Some(row) = confirm.take() {
                message.clear();
                if key.code == KeyCode::Char('y') {
                    if let Some(&(n, child)) = entries.get(row) {
                        let i = &instances[n];
                        match kill(i, child.map(|c| &i.windows[c])) {
                            Ok(fresh) => {
                                instances = fresh;
                                entries = rows(&instances);
                                state
                                    .select(entries.len().checked_sub(1).map(|last| row.min(last)));
                            }
                            Err(error) => message = error.to_string(),
                        }
                    }
                }
                continue;
            }
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => break,
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break,
                KeyCode::Down | KeyCode::Char('j') if !entries.is_empty() => {
                    state.select(Some(
                        (state.selected().unwrap_or(0) + 1).min(entries.len() - 1),
                    ));
                }
                KeyCode::Up | KeyCode::Char('k') if !entries.is_empty() => {
                    state.select(Some(state.selected().unwrap_or(0).saturating_sub(1)));
                }
                KeyCode::Char('r') => match load_inventory() {
                    Ok(fresh) => {
                        instances = fresh;
                        entries = rows(&instances);
                        state.select((!entries.is_empty()).then_some(0));
                        message.clear();
                    }
                    Err(error) => message = error.to_string(),
                },
                KeyCode::Char('x') => {
                    if let Some((row, &(n, child))) = state
                        .selected()
                        .and_then(|row| Some((row, entries.get(row)?)))
                    {
                        let i = &instances[n];
                        message = kill_prompt(i, child.map(|c| &i.windows[c]));
                        confirm = Some(row);
                    }
                }
                KeyCode::Enter => {
                    if let Some(&(n, child)) = state.selected().and_then(|n| entries.get(n)) {
                        let i = &instances[n];
                        match navigate(i, child.map(|c| &i.windows[c]), in_popup) {
                            Ok(()) => break,
                            Err(error) => {
                                // Navigation may have left this workspace;
                                // return so the error is visible.
                                if let Some(origin) = &origin {
                                    let _ = api(&["workspace", "focus", origin]);
                                }
                                message = error.to_string();
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    })();
    crate::restore_terminal();
    // Exiting the process closes this temporary split and restores its layout.
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_counts_live_detached_shells_and_survives_renames() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_owned();
        let mut live = lock(&dir.join("session-live.json")).unwrap();
        live.write_all(br#"{"workspace_id":"w2","cwd":"/projects/api","backend":"tmux"}"#)
            .unwrap();
        fs::write(
            dir.join("session-dead.json"),
            br#"{"workspace_id":"w1","cwd":"/old","backend":"tmux"}"#,
        )
        .unwrap();
        let pane = json!({"pane_id":"w2:p3","terminal_id":"term3".repeat(4096),"workspace_id":"w2","label":"renamed"});
        remember_pane(&pane, &dir, "").unwrap();
        let workspaces = vec![json!({"workspace_id":"w2","label":"API"})];
        let open = inventory(&dir, &workspaces, std::slice::from_ref(&pane), &[]).unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].pane_id.as_deref(), Some("w2:p3"));
        assert_eq!(open[0].workspace_label, "API");
        assert_eq!(open[0].cwd, "/projects/api");
        // Registration and the opening action can publish the same view
        // concurrently. Readers must always see a complete pane identity.
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    for _ in 0..200 {
                        remember_pane(&pane, &dir, "").unwrap();
                    }
                });
            }
            for _ in 0..400 {
                let current =
                    inventory(&dir, &workspaces, std::slice::from_ref(&pane), &[]).unwrap();
                assert_eq!(current[0].pane_id.as_deref(), Some("w2:p3"));
            }
        });
        let detached = inventory(&dir, &workspaces, &[], &[]).unwrap();
        assert_eq!(detached.len(), 1);
        assert!(detached[0].pane_id.is_none());
        assert!(!detached[0].popup);
        // A popup view has no pane; its host's claim marks the session open.
        let mut popup = lock(&dir.join("popup.json")).unwrap();
        popup.write_all(br#"{"workspace_id":"w2"}"#).unwrap();
        assert!(inventory(&dir, &workspaces, &[], &[]).unwrap()[0].popup);
        drop(popup);
        assert!(!inventory(&dir, &workspaces, &[], &[]).unwrap()[0].popup);
        // Another reader mid-check must not make a stale record look live.
        let other_reader = File::open(dir.join("popup.json")).unwrap();
        other_reader.try_lock_shared().unwrap();
        assert_eq!(popup_slot(&dir).unwrap(), None);
        drop(other_reader);
        let mut reused_id = pane;
        reused_id["terminal_id"] = json!("different");
        assert!(inventory(&dir, &workspaces, &[reused_id], &[]).unwrap()[0]
            .pane_id
            .is_none());
        drop(live);
        assert!(inventory(&dir, &workspaces, &[], &[]).unwrap().is_empty());
    }

    /// Held by tests that set process-wide environment variables.
    static ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn busy_popup_slot_is_closed_only_when_it_is_floax() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, Mutex};

        let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_owned();
        // Fake Herdr: the popup slot is busy until the `free` file exists.
        let bin = dir.join("herdr");
        fs::write(
            &bin,
            format!(
                "#!/bin/sh\nif [ -f '{0}/free' ]; then echo '{{\"result\":{{\"type\":\"ok\"}}}}'; exit 0; fi\n\
                 echo '{{\"error\":{{\"code\":\"ui_busy\",\"message\":\"busy\"}}}}' >&2; exit 1\n",
                dir.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        // Fake socket: counts popup.close requests and runs `on_close`.
        let socket = dir.join("herdr.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let closes = Arc::new(Mutex::new(0));
        let on_close: Arc<Mutex<Box<dyn FnMut() + Send>>> = Arc::new(Mutex::new(Box::new(|| {})));
        {
            let (closes, on_close) = (Arc::clone(&closes), Arc::clone(&on_close));
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let mut line = String::new();
                    io::BufReader::new(&stream).read_line(&mut line).unwrap();
                    assert!(line.contains("popup.close"));
                    *closes.lock().unwrap() += 1;
                    (on_close.lock().unwrap())();
                    stream
                        .write_all(b"{\"id\":\"x\",\"result\":{\"type\":\"ok\"}}\n")
                        .unwrap();
                }
            });
        }
        std::env::set_var("HERDR_BIN_PATH", &bin);
        std::env::set_var("HERDR_SOCKET_PATH", &socket);
        let open = || {
            let open = Open {
                workspace: "w2",
                cwd: "/tmp",
                ..Open::default()
            };
            show_popup(&Config::default(), &dir, &open)
        };
        let claim = || {
            let mut file = lock(&dir.join("popup.json")).unwrap();
            file.write_all(br#"{"workspace_id":"w1"}"#).unwrap();
            file
        };

        // Another plugin's popup or a Herdr dialog: never closed.
        assert!(open().is_err());
        assert_eq!(*closes.lock().unwrap(), 0);

        // A hidden Floax popup: closed once, then the slot frees.
        let held = Mutex::new(Some(claim()));
        let free = dir.join("free");
        *on_close.lock().unwrap() = Box::new(move || {
            drop(held.lock().unwrap().take());
            fs::write(&free, "").unwrap();
        });
        assert!(open().is_ok());
        assert_eq!(*closes.lock().unwrap(), 1);

        // Our popup closed, but something else keeps the slot busy: one
        // close, then a prompt error rather than retrying for seconds.
        fs::remove_file(dir.join("free")).unwrap();
        let held = Mutex::new(Some(claim()));
        *on_close.lock().unwrap() = Box::new(move || drop(held.lock().unwrap().take()));
        let started = std::time::Instant::now();
        let error = open().unwrap_err();
        assert!(error.to_string().contains("Another Herdr popup"), "{error}");
        assert_eq!(*closes.lock().unwrap(), 2);
        assert!(started.elapsed() < Duration::from_millis(1500));
    }

    #[test]
    fn fullscreen_action_keeps_the_saved_state_when_the_open_fails() {
        use std::os::unix::fs::PermissionsExt;

        let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_owned();
        // Fake Herdr: one workspace with one shell pane; opening fails.
        let bin = dir.join("herdr");
        fs::write(
            &bin,
            "#!/bin/sh\ncase \"$1 $2\" in\n\
             'pane current') echo '{\"result\":{\"pane\":{\"pane_id\":\"w9:p1\",\"workspace_id\":\"w9\"}}}' ;;\n\
             'pane list') echo '{\"result\":{\"panes\":[{\"pane_id\":\"w9:p1\",\"focused\":true,\"cwd\":\"/tmp\"}]}}' ;;\n\
             *) echo '{\"error\":{\"code\":\"boom\",\"message\":\"no\"}}' >&2; exit 1 ;;\n\
             esac\n",
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(dir.join("herdr.sock"), "").unwrap();
        std::env::set_var("HERDR_BIN_PATH", &bin);
        std::env::set_var("HERDR_SOCKET_PATH", dir.join("herdr.sock"));
        std::env::set_var("HERDR_PLUGIN_STATE_DIR", &dir);
        std::env::set_var("HERDR_WORKSPACE_ID", "w9");
        std::env::set_var("HERDR_FLOAX_MODE", "popup");
        let saved = crate::config::Saved {
            width_pct: Some(60),
            height_pct: None,
            fullscreen: false,
        };
        saved.store(&dir.join("view.json")).unwrap();
        assert!(fullscreen().is_err());
        assert_eq!(
            crate::config::Saved::load_from(Some(&dir.join("view.json"))),
            saved
        );
        for var in [
            "HERDR_BIN_PATH",
            "HERDR_SOCKET_PATH",
            "HERDR_PLUGIN_STATE_DIR",
            "HERDR_WORKSPACE_ID",
            "HERDR_FLOAX_MODE",
        ] {
            std::env::remove_var(var);
        }
    }

    #[test]
    fn shell_comes_from_herdr_config_then_the_environment() {
        let table = |text: &str| toml::from_str::<toml::Table>(text).unwrap();
        let configured = table("[terminal]\ndefault_shell = \" ~/bin/fish \"\n");
        assert_eq!(
            resolve_shell(
                Some(&configured),
                Some("/bin/zsh".into()),
                Some("/home/me/")
            ),
            "/home/me/bin/fish"
        );
        // Herdr's own default: empty means `$SHELL`, then `/bin/sh`.
        let empty = table("[terminal]\ndefault_shell = \"\"\n");
        assert_eq!(
            resolve_shell(Some(&empty), Some("/bin/zsh".into()), None),
            "/bin/zsh"
        );
        assert_eq!(resolve_shell(None, Some(String::new()), None), "/bin/sh");
        assert_eq!(resolve_shell(Some(&table("")), None, None), "/bin/sh");
    }

    #[test]
    fn follow_types_a_quoted_cd_only_when_the_directory_differs() {
        let temp = tempfile::tempdir().unwrap();
        let there = temp.path().join("it's here");
        fs::create_dir(&there).unwrap();
        let typed = format!(
            " cd '{}'\r",
            there.display().to_string().replace('\'', "'\\''")
        );
        assert_eq!(follow_keys(temp.path(), &there), Some(typed.into_bytes()));
        // The same directory by another name.
        assert_eq!(follow_keys(&there, &there.join("../it's here")), None);
        assert_eq!(follow_keys(temp.path(), Path::new("relative")), None);
        assert_eq!(
            follow_keys(temp.path(), Path::new("/tmp/a\nrm -rf b")),
            None,
            "a path that would type a second command"
        );
        assert!(is_shell("-zsh", "/bin/sh"));
        assert!(is_shell("nu", "/opt/homebrew/bin/nu"));
        assert!(!is_shell("vim", "/bin/zsh"));
        assert!(!is_shell("", ""));
    }

    #[test]
    fn ending_a_session_hangs_up_its_shell() {
        use std::os::unix::process::ExitStatusExt;

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_owned();
        let path = dir.join(format!("session-{}.json", key("w1")));
        let mut shell = Command::new("sleep").arg("30").spawn().unwrap();
        let mut live = lock(&path).unwrap();
        let record = format!(
            r#"{{"workspace_id":"w1","cwd":"/a","backend":"dtach","pid":{}}}"#,
            shell.id()
        );
        live.write_all(record.as_bytes()).unwrap();
        let instance = inventory(&dir, &[], &[], &[]).unwrap().remove(0);
        // The supervisor releases its lock when its shell exits.
        let supervisor = std::thread::spawn(move || {
            let status = shell.wait().unwrap();
            drop(live);
            status
        });
        end_session(&dir, &instance, None).unwrap();
        assert_eq!(supervisor.join().unwrap().signal(), Some(libc::SIGHUP));
        // Already gone: nothing to do.
        end_session(&dir, &instance, None).unwrap();
        // A session from before records had a process is left running.
        let mut old = lock(&path).unwrap();
        old.set_len(0).unwrap();
        old.write_all(br#"{"workspace_id":"w1","cwd":"/a","backend":"dtach"}"#)
            .unwrap();
        let error = end_session(&dir, &instance, None).unwrap_err();
        assert!(error.to_string().contains("older Floax"), "{error}");
        assert!(kill_prompt(&instance, None).starts_with("End w1's floating shell"));
    }

    #[test]
    fn a_preset_is_a_separate_session_of_its_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_owned();
        assert_eq!(
            (slot("w1", ""), slot("w1", "2")),
            ("w1".into(), "w1#2".into())
        );
        assert_ne!(
            session_name(&dir, &slot("w1", "")),
            session_name(&dir, &slot("w1", "2"))
        );
        let mut shell = lock(&dir.join("session-a.json")).unwrap();
        shell
            .write_all(br#"{"workspace_id":"w1","cwd":"/a","backend":"dtach"}"#)
            .unwrap();
        let mut preset = lock(&dir.join("session-b.json")).unwrap();
        preset
            .write_all(
                br#"{"workspace_id":"w1","cwd":"/a","backend":"dtach","preset":"2","command":"lazygit"}"#,
            )
            .unwrap();
        // Each has its own split view; other panes are neither's.
        let pane = |id: &str| json!({"pane_id": id, "terminal_id": format!("t-{id}"), "workspace_id": "w1"});
        let (first, second) = (pane("w1:p2"), pane("w1:p3"));
        remember_pane(&first, &dir, "").unwrap();
        remember_pane(&second, &dir, "2").unwrap();
        let panes = [pane("w1:p1"), first, second];
        assert_eq!(pane_preset(&panes[0], &dir), None);
        assert_eq!(floating_pane(&panes, &dir, "").unwrap()["pane_id"], "w1:p2");
        assert_eq!(
            floating_pane(&panes, &dir, "2").unwrap()["pane_id"],
            "w1:p3"
        );
        assert!(floating_pane(&panes, &dir, "3").is_none());
        let workspaces = [json!({"workspace_id":"w1","label":"API"})];
        let found = inventory(&dir, &workspaces, &panes, &[]).unwrap();
        let listed: Vec<_> = found
            .iter()
            .map(|i| (i.preset.as_str(), i.command.as_str(), i.pane_id.as_deref()))
            .collect();
        assert_eq!(
            listed,
            [("", "", Some("w1:p2")), ("2", "lazygit", Some("w1:p3"))],
            "the shell first, then the preset"
        );
        // An open popup is one slot's, not the whole workspace's.
        let mut popup = lock(&dir.join("popup.json")).unwrap();
        popup
            .write_all(br#"{"workspace_id":"w1","preset":"2"}"#)
            .unwrap();
        assert_eq!(popup_slot(&dir).unwrap().as_deref(), Some("w1#2"));
        let found = inventory(&dir, &workspaces, &[], &[]).unwrap();
        assert_eq!(
            found.iter().map(|i| i.popup).collect::<Vec<_>>(),
            [false, true]
        );
        assert!(kill_prompt(&found[1], None).starts_with("End API's preset 2 (lazygit)"));
    }

    #[test]
    fn preset_toggle_opens_that_presets_popup_and_never_follows() {
        use std::os::unix::fs::PermissionsExt;

        let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_owned();
        // Fake Herdr: one workspace with one shell pane; opens are recorded.
        let bin = dir.join("herdr");
        fs::write(
            &bin,
            format!(
                "#!/bin/sh\ncase \"$1 $2\" in\n\
                 'pane current') echo '{{\"result\":{{\"pane\":{{\"pane_id\":\"w9:p1\",\"workspace_id\":\"w9\"}}}}}}' ;;\n\
                 'pane list') echo '{{\"result\":{{\"panes\":[{{\"pane_id\":\"w9:p1\",\"focused\":true,\"cwd\":\"/tmp\"}}]}}}}' ;;\n\
                 'plugin pane') echo \"$*\" >> '{}/opened'; echo '{{\"result\":{{\"type\":\"ok\"}}}}' ;;\n\
                 *) echo '{{\"result\":{{\"type\":\"ok\"}}}}' ;;\n\
                 esac\n",
                dir.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(dir.join("herdr.sock"), "").unwrap();
        let vars = [
            ("HERDR_BIN_PATH", bin.clone()),
            ("HERDR_SOCKET_PATH", dir.join("herdr.sock")),
            ("HERDR_PLUGIN_STATE_DIR", dir.clone()),
            ("HERDR_WORKSPACE_ID", "w9".into()),
            ("HERDR_FLOAX_MODE", "popup".into()),
            ("HERDR_FLOAX_FOLLOW_CWD", "on".into()),
            ("HERDR_FLOAX_PRESET_2", "lazygit".into()),
        ];
        for (name, value) in &vars {
            std::env::set_var(name, value);
        }
        let unset = toggle("3").unwrap_err().to_string();
        assert!(unset.contains("Add `preset_3 = <command>`"), "{unset}");
        assert!(toggle("7").is_err(), "there are four presets");
        assert!(!dir.join("opened").exists(), "nothing opens for those");
        toggle("2").unwrap();
        toggle("").unwrap();
        let opened = fs::read_to_string(dir.join("opened")).unwrap();
        let lines: Vec<_> = opened.lines().collect();
        assert_eq!(lines.len(), 2, "{opened}");
        for line in &lines {
            assert!(line.contains("--entrypoint popup"), "{line}");
            assert!(line.contains("HERDR_WORKSPACE_ID=w9"), "{line}");
        }
        assert!(lines[0].contains("HERDR_FLOAX_PRESET=2"), "{opened}");
        assert!(!lines[1].contains("HERDR_FLOAX_PRESET"), "{opened}");
        // Only the shell has a prompt for a `cd`.
        assert!(!lines[0].contains("HERDR_FLOAX_FOLLOW"), "{opened}");
        assert!(lines[1].contains("HERDR_FLOAX_FOLLOW=1"), "{opened}");
        for (name, _) in &vars {
            std::env::remove_var(name);
        }
    }

    #[test]
    fn popups_need_herdr_0_7_4() {
        let supported = |text: &str| parse_version(text).is_some_and(|v| v >= (0, 7, 4));
        assert!(!supported("herdr 0.7.3"));
        assert!(supported("herdr 0.7.4"));
        assert!(
            supported("herdr 0.10.0"),
            "compare numerically, not as text"
        );
        assert!(supported("herdr 0.9.6-preview.1\n"));
        assert!(!supported("not herdr"));
    }

    #[test]
    fn tmux_windows_and_child_sessions_nest_under_their_root() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_owned();
        let root = session_name(&dir, "w1");
        let other = session_name(&dir, "w2");
        let mut live = lock(&dir.join("session-a.json")).unwrap();
        live.write_all(br#"{"workspace_id":"w1","cwd":"/a","backend":"tmux"}"#)
            .unwrap();
        let mut single = lock(&dir.join("session-b.json")).unwrap();
        single
            .write_all(br#"{"workspace_id":"w2","cwd":"/b","backend":"tmux"}"#)
            .unwrap();
        let text = format!(
            "$1\tscratch\t@5\t0\t1\t0\t/s\tzsh\n\
             $0\t{root}\t@1\t1\t1\t1\t/a/src\tvim\n\
             $0\t{root}\t@0\t0\t0\t1\t/a\tzsh\n\
             $2\t{other}\t@7\t0\t1\t1\t/b\tzsh\n\
             $3\tstray\t@8\t0\t1\t0\t/x\tzsh\n\
             malformed line\n"
        );
        let mut windows = parse_windows(&text);
        assert_eq!(windows.len(), 5);
        assert!(
            !windows[0].active,
            "detached sessions show no active window"
        );
        windows[0].root = Some(root.clone());
        windows[4].root = Some("floax-elsewhere".into());
        let found = inventory(&dir, &[], &[], &windows).unwrap();
        let a = found.iter().find(|i| i.workspace_id == "w1").unwrap();
        let ids: Vec<_> = a.windows.iter().map(|w| w.window_id.as_str()).collect();
        assert_eq!(ids, ["@0", "@1", "@5"], "root windows first, then children");
        assert!(a.windows[1].active);
        let b = found.iter().find(|i| i.workspace_id == "w2").unwrap();
        assert!(b.windows.is_empty(), "a lone window is not nested");
        let flat = rows(&found);
        assert_eq!(flat.len(), found.len() + 3);

        // The first shell exited, but tmux keeps the session for other windows.
        drop(live);
        let found = inventory(&dir, &[], &[], &windows).unwrap();
        assert!(found.iter().any(|i| i.workspace_id == "w1"));
        let gone: Vec<_> = windows
            .iter()
            .filter(|w| w.session_name != root)
            .cloned()
            .collect();
        let found = inventory(&dir, &[], &[], &gone).unwrap();
        assert!(!found.iter().any(|i| i.workspace_id == "w1"));
        drop(single);
    }
}
