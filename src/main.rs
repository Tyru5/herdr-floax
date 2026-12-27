//! herdr-floax — a floating scratch shell for herdr, à la tmux-floax.
//!
//! Two display modes share one session model (see `config::Mode`):
//!
//! - Popup (Herdr 0.7.4+, the default when available): Herdr's native
//!   session-modal popup floats over the live workspace. The host handles the
//!   toggle, instances, and fullscreen keys itself (`popup.rs`), because a
//!   popup receives every key, including Herdr's prefix.
//! - Split (older Herdr, or `mode = split`): one persistent Herdr pane, opened
//!   as a zoomed split by the toggle action, draws a centered, sized box
//!   hosting the shell PTY. Herdr's `overlay`/`zoomed` placements are torn
//!   down when the invoking action finishes, so the box is drawn here, over a
//!   solid backdrop rather than the user's live panes (README "Limitations").
//!   Herdr intercepts its prefix key before this pane, so the toggle keeps
//!   working while the shell is focused.
//!
//! `view.rs` hosts the shell in both modes: a vt100 emulator draws it under
//! Floax's chrome, with a resize button (top-left) and a fullscreen button
//! (top-right). Keys are raw stdin passthrough: bytes go to the embedded
//! shell verbatim (no lossy key-event translation), so vim, REPLs, paste, and
//! modifier chords all behave.
//!
//! The embedded program is scripts/floating-shell.sh (a login shell wrapped in
//! a per-workspace dtach/abduco/tmux session when available), so the session
//! survives the view closing on dismiss and re-attaches on reopen.

mod config;
mod instances;
mod keybindings;
mod output;
mod popup;
mod ui;
mod view;
mod watch;

use std::io::Write;

use portable_pty::CommandBuilder;
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{disable_raw_mode, LeaveAlternateScreen};

fn io_err(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(std::io::stdout(), LeaveAlternateScreen);
}

/// The embedded program, scripts/floating-shell.sh, started in the
/// requested directory with this process's environment.
fn shell_command() -> CommandBuilder {
    let root = std::env::var("HERDR_PLUGIN_ROOT").unwrap_or_else(|_| ".".into());
    let mut cmd = CommandBuilder::new("bash");
    cmd.arg(format!("{root}/scripts/floating-shell.sh"));
    for (k, v) in std::env::vars() {
        cmd.env(k, v);
    }
    cmd.env("TERM", "xterm-256color");
    if let Ok(d) = std::env::var("HERDR_FLOAX_CWD") {
        if !d.is_empty() && std::path::Path::new(&d).is_dir() {
            cmd.cwd(d);
        }
    }
    cmd
}

/// The picker shows a navigation helper's stderr, so print the plain
/// message rather than main's `Error: Custom { .. }`.
fn helper_exit(result: std::io::Result<()>) -> std::io::Result<()> {
    if let Err(error) = result {
        // The picker may have closed its end of the pipe; never panic on it.
        let _ = write!(std::io::stderr(), "{error}");
        std::process::exit(1);
    }
    Ok(())
}

fn main() -> std::io::Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("--install-keybindings") => return keybindings::install(),
        // Actions have no visible output, so surface failures as a toast.
        // With a preset's number, that preset's window instead of the shell's.
        Some("--toggle") => {
            let preset = std::env::args().nth(2).unwrap_or_default();
            return instances::toggle(&preset).inspect_err(|e| instances::notify(&e.to_string()));
        }
        Some("--popup") => return view::run(true),
        Some("--fullscreen") => {
            return instances::fullscreen().inspect_err(|e| instances::notify(&e.to_string()))
        }
        // Detached from the popup it replaces, so only a toast can report.
        Some("--reopen") => {
            let resizing = std::env::args().nth(2).as_deref() == Some("resize");
            return instances::reopen_popup(resizing)
                .inspect_err(|e| instances::notify(&e.to_string()));
        }
        Some("--instances-open") => {
            return instances::open_picker().inspect_err(|e| instances::notify(&e.to_string()))
        }
        Some("--instances") => return instances::picker(),
        Some("--finish-navigation") => {
            let target = std::env::args()
                .nth(2)
                .ok_or_else(|| io_err("Missing destination pane"))?;
            return helper_exit(instances::finish_navigation(&target));
        }
        Some("--finish-popup-navigation") => {
            let arg = |n| std::env::args().nth(n).unwrap_or_default();
            return helper_exit(instances::finish_popup_navigation(
                &arg(2),
                &arg(3),
                &arg(4),
                &arg(5),
            ));
        }
        Some("--session-key") => {
            println!("{}", instances::session_key()?);
            return Ok(());
        }
        Some("--session-backend") => {
            println!("{}", instances::session_backend()?);
            return Ok(());
        }
        Some("--session-shell") => {
            let backend = std::env::args().nth(2).unwrap_or_else(|| "plain".into());
            return instances::session_shell(&backend);
        }
        Some(other) => return Err(io_err(format!("Unknown argument: {other}"))),
        None => {}
    }
    view::run(false)
}
