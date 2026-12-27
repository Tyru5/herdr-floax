//! The view host, for both display modes: it embeds the shell PTY in a
//! vt100 emulator, draws it with the resize (top-left) and fullscreen
//! (top-right) buttons, and routes input. Keys go to the shell as raw bytes;
//! mouse reports hit the buttons or, translated to the shell's coordinates,
//! reach the shell when it asked for them.
//!
//! In split mode the view owns its box, so resizing and fullscreen happen in
//! place. A Herdr popup cannot change size once open, so in popup mode the
//! host saves the new state and a detached helper reopens the popup at the
//! new size; the detached session keeps the shell running. While resizing, the
//! popup fills the terminal area and the box being resized is drawn inside it.

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use portable_pty::{native_pty_system, PtySize};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::layout::Position;
use ratatui::prelude::*;
use serde_json::Value;
use vt100::{MouseProtocolEncoding, MouseProtocolMode};

use crate::config::{clamp_pct, Config, Saved};
use crate::output::{Piece, Scanner};
use crate::popup::{self, Action, Interceptor, Key, PASTE_END, PASTE_START};
use crate::ui::{self, Chrome, Layout};
use crate::{instances, io_err, keybindings};

const SCROLLBACK: usize = 10_000;
const WHEEL_LINES: usize = 3;
/// Percent per arrow key in resize mode.
const STEP: i32 = 5;
/// `follow_cwd`: how long to wait for the session's first output before
/// typing the `cd` anyway. Some shells print nothing on reattach.
const FOLLOW_AFTER: std::time::Duration = std::time::Duration::from_millis(500);

/// Events that wake the render loop.
enum Ev {
    /// The embedded terminal produced output; redraw.
    Output,
    /// Output for the real terminal (see `output.rs`).
    Pass(Vec<u8>),
    /// A reply for the shell, such as a cursor position report.
    Reply(Vec<u8>),
    Input(Vec<u8>),
    /// SIGWINCH: recompute the layout and resize the PTY.
    Winch,
    /// SIGUSR1, from the `herdr-floax.fullscreen` action.
    Fullscreen,
    /// The helper replacing this popup failed; it is still the view.
    ReopenFailed,
    /// `FOLLOW_AFTER` passed.
    Follow,
    /// The embedded program exited (or the PTY hit EOF); quit.
    Exit,
}

/// A mouse report, in SGR encoding, with 0-based coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Mouse {
    button: u16,
    x: u16,
    y: u16,
    release: bool,
}

impl Mouse {
    fn parse(token: &[u8]) -> Option<Self> {
        let body = token.strip_prefix(b"\x1b[<")?;
        let (last, body) = body.split_last()?;
        if !matches!(last, b'M' | b'm') {
            return None;
        }
        let mut fields = std::str::from_utf8(body).ok()?.split(';');
        let mut next = || fields.next()?.parse::<u16>().ok();
        let (button, x, y) = (next()?, next()?, next()?);
        Some(Self {
            button,
            x: x.saturating_sub(1),
            y: y.saturating_sub(1),
            release: *last == b'm',
        })
    }

    fn motion(&self) -> bool {
        self.button & 32 != 0
    }

    fn wheel(&self) -> bool {
        self.button & 64 != 0
    }

    fn press(&self) -> bool {
        !self.release && !self.motion()
    }

    fn at(&self) -> Position {
        Position::new(self.x, self.y)
    }
}

/// Encodes `m`, at `(x, y)` in the shell, the way the shell asked for, if
/// it asked for this kind of event.
fn encode_mouse(m: &Mouse, (x, y): (u16, u16), screen: &vt100::Screen) -> Option<Vec<u8>> {
    let wanted = match screen.mouse_protocol_mode() {
        MouseProtocolMode::None => false,
        MouseProtocolMode::Press => m.press(),
        MouseProtocolMode::PressRelease => !m.motion(),
        MouseProtocolMode::ButtonMotion => !m.motion() || m.button & 3 != 3,
        MouseProtocolMode::AnyMotion => true,
    };
    if !wanted {
        return None;
    }
    let encoding = screen.mouse_protocol_encoding();
    if encoding == MouseProtocolEncoding::Sgr {
        let end = if m.release { 'm' } else { 'M' };
        return Some(format!("\x1b[<{};{};{}{end}", m.button, x + 1, y + 1).into_bytes());
    }
    // The legacy encodings report a release as button 3.
    let button = if m.release {
        (m.button & !3) | 3
    } else {
        m.button
    };
    let mut seq = b"\x1b[M".to_vec();
    for value in [button + 32, x + 33, y + 33] {
        match encoding {
            MouseProtocolEncoding::Utf8 => {
                let c = char::from_u32(u32::from(value))?;
                seq.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            }
            _ => seq.push(u8::try_from(value).ok()?),
        }
    }
    Some(seq)
}

/// Which input modes the real terminal is in, mirrored from the emulator
/// so keys and pastes arrive the way the shell expects.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Modes {
    application_cursor: bool,
    application_keypad: bool,
    bracketed_paste: bool,
    any_motion: bool,
}

impl Modes {
    fn of(screen: &vt100::Screen) -> Self {
        Self {
            application_cursor: screen.application_cursor(),
            application_keypad: screen.application_keypad(),
            bracketed_paste: screen.bracketed_paste(),
            any_motion: screen.mouse_protocol_mode() == MouseProtocolMode::AnyMotion,
        }
    }

    /// Escape sequences that change the terminal from `old` to `self`.
    fn diff(self, old: Option<Self>) -> Vec<u8> {
        let mut out = Vec::new();
        let set = |on: bool| if on { 'h' } else { 'l' };
        if old.map(|o| o.application_cursor) != Some(self.application_cursor) {
            out.extend(format!("\x1b[?1{}", set(self.application_cursor)).bytes());
        }
        if old.map(|o| o.application_keypad) != Some(self.application_keypad) {
            out.extend_from_slice(if self.application_keypad {
                b"\x1b="
            } else {
                b"\x1b>"
            });
        }
        if old.map(|o| o.bracketed_paste) != Some(self.bracketed_paste) {
            out.extend(format!("\x1b[?2004{}", set(self.bracketed_paste)).bytes());
        }
        // Button presses, releases, and drags always reach the host, which
        // needs them for the buttons, in SGR encoding; all motion too when
        // the shell tracks it. Terminals keep one tracking mode, so setting
        // one replaces the other. Resetting either would turn tracking off.
        if old.map(|o| o.any_motion) != Some(self.any_motion) {
            out.extend_from_slice(if self.any_motion {
                b"\x1b[?1003h"
            } else {
                b"\x1b[?1002h"
            });
        }
        if old.is_none() {
            out.extend_from_slice(b"\x1b[?1006h");
        }
        out
    }
}

/// What the mouse button currently pressed belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Grab {
    None,
    /// The shell got the press of `button`, so it gets the drag and
    /// release too.
    Shell {
        button: u16,
    },
    /// The press hit the chrome; ignore until release.
    Chrome,
    /// Dragging the resize button. `offset` is where it was grabbed,
    /// relative to the box corner. A drag that started outside resize mode
    /// applies on release.
    Resize {
        offset: (u16, u16),
        moved: bool,
        from_normal: bool,
    },
}

/// The size and fullscreen state before resize mode, restored by Esc.
type Before = (Option<u16>, Option<u16>, bool);

/// The view's state and the saved state, before a change a popup reopen
/// applies.
type Revert = (Config, Option<Before>, Saved);

struct View {
    popup: bool,
    /// The preset this view shows; empty for the workspace's shell.
    preset: String,
    cfg: Config,
    area: Rect,
    resize: Option<Before>,
    grab: Grab,
    paste: bool,
    interceptor: Interceptor,
    /// A detached helper is replacing this popup.
    reopening: Arc<AtomicBool>,
    /// That helper's pid while it runs, else 0.
    helper: Arc<AtomicI32>,
    /// Where the helper reports failure.
    events: Option<mpsc::Sender<Ev>>,
    /// The state before the change the helper applies, restored if it fails.
    revert: Option<Revert>,
    /// Where the size and fullscreen state are saved (see `Saved`).
    saved: Option<PathBuf>,
    /// The size without a saved one, which resetting goes back to.
    defaults: (Option<u16>, Option<u16>),
    /// The key that left resize mode, whose kitty-protocol release the
    /// shell must not get without its press.
    pending_release: Option<u32>,
}

impl View {
    fn layout(&self) -> Layout {
        match (self.popup, self.resize.is_some()) {
            (true, false) => Layout::toolbar(self.area),
            (popup, true) => Layout::boxed(self.area, self.cfg.size(popup)),
            (false, false) => Layout::boxed(self.area, self.cfg.shown_size(false)),
        }
    }

    fn load(&self) -> Saved {
        Saved::load_from(self.saved.as_deref())
    }

    fn store(&self, saved: &Saved) {
        let Some(path) = &self.saved else { return };
        if let Err(error) = saved.store(path) {
            instances::notify(&format!("Could not save the Floax view size: {error}"));
        }
    }

    /// Popup mode: replace this popup with one at the saved size, or one
    /// filling the area for resizing.
    fn reopen(&mut self, resizing: bool) {
        if self.reopening.swap(true, Ordering::SeqCst) {
            return;
        }
        let args: &[&str] = if resizing {
            &["--reopen", "resize"]
        } else {
            &["--reopen"]
        };
        match popup::spawn_detached(args) {
            Ok(mut child) => {
                // On failure the helper shows a toast, and this view goes
                // back to the state before the change. This popup stays
                // unless the helper already closed it to free Herdr's popup
                // slot; with dtach, abduco, or tmux the shell keeps running
                // in its session either way.
                // The main loop clears `reopening` as it reverts, so no new
                // change can start before the failed one is undone.
                self.helper.store(child.id() as i32, Ordering::SeqCst);
                let (reopening, helper) = (Arc::clone(&self.reopening), Arc::clone(&self.helper));
                let events = self.events.clone();
                std::thread::spawn(move || {
                    let ok = child.wait().is_ok_and(|status| status.success());
                    helper.store(0, Ordering::SeqCst);
                    if !ok {
                        match events {
                            Some(events) => {
                                let _ = events.send(Ev::ReopenFailed);
                            }
                            None => reopening.store(false, Ordering::SeqCst),
                        }
                    }
                });
            }
            Err(error) => {
                self.reopening.store(false, Ordering::SeqCst);
                self.reopen_failed();
                instances::notify(&format!("Could not resize the Floax popup: {error}"));
            }
        }
    }

    /// A popup being replaced: further changes would race the helper, which
    /// may already have read the saved state.
    fn busy(&self) -> bool {
        self.popup && self.reopening.load(Ordering::SeqCst)
    }

    fn snapshot(&self) -> Revert {
        (self.cfg.clone(), self.resize, self.load())
    }

    /// Goes back to the state before the change a failed reopen applied.
    fn reopen_failed(&mut self) {
        if let Some((cfg, resize, saved)) = self.revert.take() {
            (self.cfg, self.resize) = (cfg, resize);
            self.store(&saved);
        }
    }

    /// Stops a helper that has not replaced this popup yet, so hiding the
    /// popup or opening the picker is not undone by it.
    fn cancel_reopen(&mut self) {
        let pid = self.helper.swap(0, Ordering::SeqCst);
        if pid > 0 {
            // SAFETY: kill only sends a signal. The helper leads its own
            // process group (setsid), which includes its Herdr CLI call.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            self.reopen_failed();
        }
    }

    fn toggle_fullscreen(&mut self) {
        if self.busy() {
            return;
        }
        let before = self.snapshot();
        let mut saved = self.load();
        if self.resize.take().is_some() {
            // Leaving resize mode keeps the new windowed size.
            saved.width_pct = self.cfg.width_pct;
            saved.height_pct = self.cfg.height_pct;
            self.cfg.fullscreen = true;
        } else {
            self.cfg.fullscreen = !self.cfg.fullscreen;
        }
        saved.fullscreen = self.cfg.fullscreen;
        self.store(&saved);
        if self.popup {
            self.revert = Some(before);
            self.reopen(false);
        }
    }

    /// Resize mode starts from the windowed size, even when fullscreen.
    fn enter_resize(&mut self) {
        let cfg = &mut self.cfg;
        self.resize = Some((cfg.width_pct, cfg.height_pct, cfg.fullscreen));
        let (w, h) = cfg.size(self.popup);
        (cfg.width_pct, cfg.height_pct, cfg.fullscreen) = (Some(w), Some(h), false);
    }

    fn commit_resize(&mut self) {
        if self.busy() {
            return;
        }
        let before = self.snapshot();
        if self.resize.take().is_none() {
            return;
        }
        self.store(&Saved {
            width_pct: self.cfg.width_pct,
            height_pct: self.cfg.height_pct,
            fullscreen: false,
        });
        if self.popup {
            self.revert = Some(before);
            self.reopen(false);
        }
    }

    fn cancel_resize(&mut self) {
        if self.busy() {
            return;
        }
        let Some(before) = self.resize.take() else {
            return;
        };
        (self.cfg.width_pct, self.cfg.height_pct, self.cfg.fullscreen) = before;
        if self.popup {
            self.reopen(false);
        }
    }

    /// Resize mode's `r`: forgets the saved size and fullscreen state, going
    /// back to the size from `floax.conf` or the mode's default.
    fn reset_size(&mut self) {
        if self.busy() {
            return;
        }
        let before = self.snapshot();
        if self.resize.take().is_none() {
            return;
        }
        (self.cfg.width_pct, self.cfg.height_pct) = self.defaults;
        self.cfg.fullscreen = false;
        self.store(&Saved::default());
        if self.popup {
            self.revert = Some(before);
            self.reopen(false);
        }
    }

    fn resize_by(&mut self, dw: i32, dh: i32) {
        let (w, h) = self.cfg.size(self.popup);
        let step = |pct: u16, d: i32| clamp_pct((i32::from(pct) + d).clamp(0, 100) as u16);
        self.cfg.width_pct = Some(step(w, dw));
        self.cfg.height_pct = Some(step(h, dh));
    }

    /// Resize mode keys move the box's top-left corner, as dragging it does.
    fn resize_key(&mut self, key: Key) {
        let Key::Press(chord) = key else {
            return;
        };
        let letter = |c: char| chord.mods == 0 && chord.key == c as u32;
        match chord.key {
            popup::LEFT => self.resize_by(STEP, 0),
            popup::RIGHT => self.resize_by(-STEP, 0),
            popup::UP => self.resize_by(0, STEP),
            popup::DOWN => self.resize_by(0, -STEP),
            popup::ENTER => {
                self.pending_release = Some(popup::ENTER);
                self.commit_resize();
            }
            popup::ESC => {
                self.pending_release = Some(popup::ESC);
                self.cancel_resize();
            }
            _ if letter('h') => self.resize_by(STEP, 0),
            _ if letter('l') => self.resize_by(-STEP, 0),
            _ if letter('k') => self.resize_by(0, STEP),
            _ if letter('j') => self.resize_by(0, -STEP),
            _ if letter('r') => {
                self.pending_release = Some('r' as u32);
                self.reset_size();
            }
            _ => {}
        }
    }

    /// Handles input the interceptor let through: mouse reports go to the
    /// chrome or the shell, keys to the shell or resize mode. Returns the
    /// bytes for the shell.
    fn route(&mut self, input: &[u8], parser: &mut vt100::Parser) -> Vec<u8> {
        let mut out = Vec::new();
        let mut rest = input;
        while !rest.is_empty() {
            if self.paste {
                let end = rest
                    .windows(PASTE_END.len())
                    .position(|w| w == PASTE_END)
                    .map(|i| i + PASTE_END.len());
                let (pasted, after) = rest.split_at(end.unwrap_or(rest.len()));
                self.paste = end.is_none();
                if self.resize.is_none() {
                    out.extend_from_slice(pasted);
                }
                rest = after;
                continue;
            }
            let token = &rest[..popup::token_len(rest)];
            rest = &rest[token.len()..];
            if token == PASTE_START {
                self.paste = true;
                if self.resize.is_none() {
                    parser.screen_mut().set_scrollback(0);
                    out.extend_from_slice(token);
                }
                continue;
            }
            if let Some(m) = Mouse::parse(token) {
                self.mouse(m, parser, &mut out);
                continue;
            }
            match popup::decode(token) {
                // Resize mode keeps the keys it handles, kitty-protocol
                // releases and modifier keys included, and the release of the
                // key that ended it.
                Key::Input if self.resize.is_some() && popup::kitty_key_input(token).is_some() => {}
                Key::Input
                    if self.pending_release.is_some()
                        && popup::kitty_key_input(token) == self.pending_release =>
                {
                    self.pending_release = None;
                }
                // Terminal replies and focus reports.
                Key::Input => out.extend_from_slice(token),
                key if self.resize.is_some() => self.resize_key(key),
                _ => {
                    self.pending_release = None;
                    parser.screen_mut().set_scrollback(0);
                    out.extend_from_slice(token);
                }
            }
        }
        out
    }

    fn mouse(&mut self, m: Mouse, parser: &mut vt100::Parser, out: &mut Vec<u8>) {
        // Herdr drops a release outside the view, so a press, or motion
        // with no button held, while a grab is on means the button was let
        // go there: finish that grab first. Another button's press in the
        // shell may be a chord, so there only the same button's counts; a
        // shell that stopped tracking the mouse has no drag left to finish.
        if matches!(self.grab, Grab::Shell { .. })
            && parser.screen().mouse_protocol_mode() == MouseProtocolMode::None
        {
            self.grab = Grab::None;
        }
        let hover = m.motion() && m.button & 3 == 3;
        let held = match self.grab {
            Grab::None => None,
            Grab::Shell { button } => {
                let again = m.button & 3 == button & 3 || !self.layout().shell.contains(m.at());
                (hover || (m.press() && again)).then_some(button)
            }
            Grab::Chrome | Grab::Resize { .. } => (hover || m.press()).then_some(m.button & !32),
        };
        if let (Some(button), false) = (held, m.wheel()) {
            self.mouse(
                Mouse {
                    button,
                    release: true,
                    ..m
                },
                parser,
                out,
            );
        }
        let layout = self.layout();
        let shell = layout.shell;
        let in_shell = shell.contains(m.at());
        // Relative to the shell, kept inside it while dragging out of it.
        let local = (
            m.x.clamp(shell.x, shell.right() - 1) - shell.x,
            m.y.clamp(shell.y, shell.bottom() - 1) - shell.y,
        );
        match self.grab {
            Grab::Resize {
                offset,
                moved,
                from_normal,
            } => {
                // Enter or Esc already ended resize mode mid-drag.
                if m.motion() && self.resize.is_some() {
                    let (w, h) = ui::size_for_corner(
                        self.area,
                        m.x.saturating_sub(offset.0),
                        m.y.saturating_sub(offset.1),
                    );
                    (self.cfg.width_pct, self.cfg.height_pct) = (Some(w), Some(h));
                    self.grab = Grab::Resize {
                        offset,
                        moved: true,
                        from_normal,
                    };
                } else if m.release {
                    self.grab = Grab::None;
                    // A drag from outside resize mode, or a click on the
                    // button inside it, applies the size.
                    if moved == from_normal {
                        self.commit_resize();
                    }
                }
                return;
            }
            Grab::Chrome => {
                if m.release {
                    self.grab = Grab::None;
                }
                return;
            }
            Grab::Shell { button } => {
                out.extend(encode_mouse(&m, local, parser.screen()).unwrap_or_default());
                // In a chord, the other button's release leaves this grab on.
                if m.release && m.button & 3 == button & 3 {
                    self.grab = Grab::None;
                }
                return;
            }
            Grab::None => {}
        }
        if m.wheel() {
            if in_shell && self.resize.is_none() {
                self.wheel(m, local, parser, out);
            }
            return;
        }
        if m.press() {
            if layout.fullscreen_button.contains(m.at()) {
                self.grab = Grab::Chrome;
                self.toggle_fullscreen();
            } else if layout.resize_button.contains(m.at()) {
                if self.popup && self.resize.is_none() {
                    self.grab = Grab::Chrome;
                    self.reopen(true);
                    return;
                }
                let from_normal = self.resize.is_none();
                if from_normal {
                    self.enter_resize();
                }
                let frame = self.layout().frame;
                self.grab = Grab::Resize {
                    offset: (m.x.saturating_sub(frame.x), m.y.saturating_sub(frame.y)),
                    moved: false,
                    from_normal,
                };
            } else if in_shell && self.resize.is_none() {
                if let Some(bytes) = encode_mouse(&m, local, parser.screen()) {
                    out.extend(bytes);
                    self.grab = Grab::Shell { button: m.button };
                }
            } else {
                self.grab = Grab::Chrome;
            }
            return;
        }
        // Motion with no button held, for shells that track all motion.
        if in_shell && self.resize.is_none() {
            out.extend(encode_mouse(&m, local, parser.screen()).unwrap_or_default());
        }
    }

    /// The wheel goes to a shell that tracks the mouse, scrolls a
    /// full-screen app with arrow keys, and otherwise scrolls back.
    fn wheel(
        &mut self,
        m: Mouse,
        local: (u16, u16),
        parser: &mut vt100::Parser,
        out: &mut Vec<u8>,
    ) {
        let screen = parser.screen();
        if screen.mouse_protocol_mode() != MouseProtocolMode::None {
            out.extend(encode_mouse(&m, local, screen).unwrap_or_default());
            return;
        }
        let up = match m.button & 3 {
            0 => true,
            1 => false,
            _ => return,
        };
        if screen.alternate_screen() {
            let key: &[u8] = match (up, screen.application_cursor()) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            out.extend(key.repeat(WHEEL_LINES));
            return;
        }
        let offset = screen.scrollback();
        let offset = if up {
            offset + WHEEL_LINES
        } else {
            offset.saturating_sub(WHEEL_LINES)
        };
        parser.screen_mut().set_scrollback(offset);
    }

    /// Handles one read of stdin. Returns the bytes for the shell, or
    /// `None` when the view should close. The caller writes them after
    /// releasing the parser: a write that blocks on a full PTY while holding
    /// it would stop the output reader, which the PTY needs to drain.
    fn input(&mut self, bytes: &[u8], parser: &mut vt100::Parser) -> Option<Vec<u8>> {
        let mut input = bytes;
        loop {
            let action = match self.interceptor.feed(input) {
                Ok(out) => return Some(self.route(&out, parser)),
                Err(action) => action,
            };
            input = &[];
            match (action, action.view()) {
                // This view's own binding hides it.
                (_, Some(view)) if view == self.preset => {
                    self.cancel_reopen();
                    return None;
                }
                // Another view's binding, or the picker's, opens that in
                // this popup's place, closing it to free Herdr's popup slot.
                // Until then, or when the open fails first, the shell stays
                // up and gets the rest of the input.
                (_, Some(view)) => {
                    self.cancel_reopen();
                    popup::switch_to(&view);
                }
                (Action::Picker, _) => {
                    self.cancel_reopen();
                    popup::open_picker();
                }
                _ => self.toggle_fullscreen(),
            }
        }
    }
}

fn pty_size(shell: Rect) -> PtySize {
    PtySize {
        rows: shell.height,
        cols: shell.width,
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn terminal_area() -> Rect {
    let (cols, rows) = ratatui::crossterm::terminal::size().unwrap_or((80, 24));
    Rect::new(0, 0, cols, rows)
}

fn restore_terminal() {
    let _ = execute!(
        io::stdout(),
        ratatui::crossterm::style::Print("\x1b[?1003l\x1b[?1002l\x1b[?1006l"),
        LeaveAlternateScreen
    );
    let _ = disable_raw_mode();
}

/// Popup processes get no HERDR_WORKSPACE_ID. The opener passes it with
/// --env; a popup opened another way falls back to the invocation context.
/// Set before any thread starts, so the shell inherits both values.
fn popup_environment() {
    let context: Value = std::env::var("HERDR_PLUGIN_CONTEXT_JSON")
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    for (var, field) in [
        ("HERDR_WORKSPACE_ID", "workspace_id"),
        ("HERDR_FLOAX_CWD", "focused_pane_cwd"),
    ] {
        if std::env::var_os(var).is_none_or(|v| v.is_empty()) {
            if let Some(value) = context[field].as_str() {
                std::env::set_var(var, value);
            }
        }
    }
}

pub fn run(popup: bool) -> io::Result<()> {
    // Held until exit: tells toggle and the picker which workspace's popup
    // is open, and that the open popup is Floax's.
    let _claim = if popup {
        popup_environment();
        let workspace = std::env::var("HERDR_WORKSPACE_ID").map_err(io_err)?;
        Some(instances::claim_popup(
            &workspace,
            &instances::env_preset(),
            false,
        )?)
    } else {
        instances::register_view()?;
        None
    };
    // Registered before the view's pid is published, so the fullscreen
    // action's SIGUSR1 never meets the default action, which would kill it.
    let mut signals = {
        use signal_hook::consts::{SIGUSR1, SIGWINCH};
        signal_hook::iterator::Signals::new([SIGWINCH, SIGUSR1])?
    };
    if let Ok(slot) = instances::env_slot() {
        instances::claim_view(&slot);
    }
    let mut view = View {
        popup,
        preset: instances::env_preset(),
        cfg: Config::load(),
        area: terminal_area(),
        resize: None,
        grab: Grab::None,
        paste: false,
        // Herdr intercepts its prefix before a split pane, so only a popup
        // watches for bindings. Without a readable config, the backend's
        // detach key still hides. The interceptor also keeps a paste's end
        // marker together across reads.
        interceptor: Interceptor::new(if popup {
            keybindings::herdr_config()
                .map(|c| popup::triggers(&c))
                .unwrap_or_default()
        } else {
            Vec::new()
        }),
        reopening: Arc::new(AtomicBool::new(false)),
        helper: Arc::new(AtomicI32::new(0)),
        events: None,
        revert: None,
        saved: Saved::path(),
        defaults: {
            let unsaved = Config::load_with(&Saved::default());
            (unsaved.width_pct, unsaved.height_pct)
        },
        pending_release: None,
    };
    // Before the shell starts: this asks what the running session is doing.
    let mut follow = (std::env::var("HERDR_FLOAX_FOLLOW").as_deref() == Ok("1"))
        .then(instances::follow_input)
        .flatten();
    if popup && std::env::var("HERDR_FLOAX_RESIZING").as_deref() == Ok("1") {
        view.enter_resize();
    }
    let mut shell = view.layout().shell;

    // Spawn the embedded shell sized to the shell area.
    let pair = native_pty_system()
        .openpty(pty_size(shell))
        .map_err(io_err)?;
    let mut child = pair
        .slave
        .spawn_command(crate::shell_command())
        .map_err(io_err)?;
    drop(pair.slave);

    let parser = Arc::new(Mutex::new(vt100::Parser::new(
        shell.height,
        shell.width,
        SCROLLBACK,
    )));
    let (tx, rx) = mpsc::channel::<Ev>();
    view.events = Some(tx.clone());

    // PTY output → vt100 parser (and the real terminal, for what only it
    // handles) → redraw.
    {
        let parser = Arc::clone(&parser);
        let tx = tx.clone();
        let mut reader = pair.master.try_clone_reader().map_err(io_err)?;
        std::thread::spawn(move || {
            let mut scanner = Scanner::default();
            let mut buf = [0u8; 8192];
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        let _ = tx.send(Ev::Exit);
                        break;
                    }
                    Ok(n) => n,
                };
                let mut parser = parser.lock().unwrap();
                for piece in scanner.feed(&buf[..n]) {
                    let event = match piece {
                        Piece::Text(bytes) => {
                            parser.process(&bytes);
                            continue;
                        }
                        Piece::Forward { emulate, send } => {
                            parser.process(&emulate);
                            Ev::Pass(send)
                        }
                        Piece::Query(query, bytes) => {
                            parser.process(&bytes);
                            let screen = parser.screen();
                            Ev::Reply(query.reply(screen.cursor_position(), screen.size()))
                        }
                    };
                    let _ = tx.send(event);
                }
                drop(parser);
                if tx.send(Ev::Output).is_err() {
                    break;
                }
            }
        });
    }

    // stdin → render loop, which routes it.
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut stdin = io::stdin();
            let mut buf = [0u8; 2048];
            while let Ok(n @ 1..) = stdin.read(&mut buf) {
                if tx.send(Ev::Input(buf[..n].to_vec())).is_err() {
                    break;
                }
            }
        });
    }

    if follow.is_some() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(FOLLOW_AFTER);
            let _ = tx.send(Ev::Follow);
        });
    }

    // Embedded program exit → quit.
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _ = child.wait();
            let _ = tx.send(Ev::Exit);
        });
    }

    // SIGWINCH → re-layout; SIGUSR1 → fullscreen.
    {
        use signal_hook::consts::SIGUSR1;
        let tx = tx.clone();
        std::thread::spawn(move || {
            for signal in signals.forever() {
                let event = if signal == SIGUSR1 {
                    Ev::Fullscreen
                } else {
                    Ev::Winch
                };
                if tx.send(event).is_err() {
                    break;
                }
            }
        });
    }

    // Terminal up. Restore on panic too, so a bug never wedges the pane raw.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        default_hook(info);
    }));
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;

    // Dropping this writer sends EOF, which would reach the detached shell
    // and end it, so it is never dropped: not on an error return, a panic,
    // or the exit below.
    let mut writer = std::mem::ManuallyDrop::new(pair.master.take_writer().map_err(io_err)?);
    let master = pair.master;
    let mut modes = None;
    let backdrop = view.cfg.backdrop;
    // `key_hint` is the shell's toggle; a preset has its own binding.
    let hint = if popup {
        String::new()
    } else if view.preset.is_empty() {
        format!("{} hides · shell persists", view.cfg.key_hint)
    } else {
        format!("preset {}'s key hides · it keeps running", view.preset)
    };
    let name = view
        .cfg
        .preset(&view.preset)
        .unwrap_or_default()
        .to_string();
    'run: loop {
        {
            let parser = parser.lock().unwrap();
            let screen = parser.screen();
            let now = Modes::of(screen);
            if modes != Some(now) {
                terminal.backend_mut().write_all(&now.diff(modes))?;
                modes = Some(now);
            }
            let chrome = Chrome {
                layout: view.layout(),
                fullscreen: view.cfg.fullscreen,
                resizing: view.resize.map(|_| view.cfg.size(popup)),
                hint: &hint,
                name: &name,
                backdrop,
            };
            terminal.draw(|f| ui::draw(f, &chrome, screen))?;
        }
        let Ok(first) = rx.recv() else { break };
        // Coalesce bursts: one redraw per batch.
        for ev in std::iter::once(first).chain(std::iter::from_fn(|| rx.try_recv().ok())) {
            match ev {
                // The shell or its detach key ended the view: a reopen
                // still running must not bring it back.
                Ev::Exit => {
                    view.cancel_reopen();
                    break 'run;
                }
                // The session is attached once it draws, or after a wait.
                Ev::Output | Ev::Follow => {
                    if let Some(keys) = follow.take() {
                        let _ = writer.write_all(&keys).and_then(|()| writer.flush());
                    }
                }
                Ev::Pass(bytes) => {
                    let out = terminal.backend_mut();
                    out.write_all(&bytes)?;
                    Write::flush(out)?;
                }
                Ev::Reply(bytes) => {
                    let _ = writer.write_all(&bytes).and_then(|()| writer.flush());
                }
                Ev::Input(bytes) => {
                    let Some(out) = view.input(&bytes, &mut parser.lock().unwrap()) else {
                        break 'run;
                    };
                    if !out.is_empty()
                        && writer
                            .write_all(&out)
                            .and_then(|()| writer.flush())
                            .is_err()
                    {
                        break 'run;
                    }
                }
                Ev::Winch => view.area = terminal_area(),
                Ev::Fullscreen => view.toggle_fullscreen(),
                Ev::ReopenFailed => {
                    view.reopening.store(false, Ordering::SeqCst);
                    view.reopen_failed();
                }
            }
        }
        let now = view.layout().shell;
        if (now.width, now.height) != (shell.width, shell.height) {
            let _ = master.resize(pty_size(now));
            parser
                .lock()
                .unwrap()
                .screen_mut()
                .set_size(now.height, now.width);
        }
        shell = now;
    }

    restore_terminal();
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(popup: bool, saved: Option<PathBuf>) -> View {
        View {
            popup,
            preset: String::new(),
            cfg: Config {
                width_pct: Some(80),
                height_pct: Some(80),
                ..Config::default()
            },
            area: Rect::new(0, 0, 100, 50),
            resize: None,
            grab: Grab::None,
            paste: false,
            interceptor: Interceptor::new(Vec::new()),
            reopening: Arc::new(AtomicBool::new(false)),
            helper: Arc::new(AtomicI32::new(0)),
            events: None,
            revert: None,
            saved,
            defaults: (Some(70), None),
            pending_release: None,
        }
    }

    fn sgr(button: u16, x: u16, y: u16, release: bool) -> Vec<u8> {
        let end = if release { 'm' } else { 'M' };
        format!("\x1b[<{button};{};{}{end}", x + 1, y + 1).into_bytes()
    }

    /// A shell that asked for SGR mouse reports with drags.
    fn tracking_parser() -> vt100::Parser {
        let mut parser = vt100::Parser::new(38, 78, 0);
        parser.process(b"\x1b[?1002h\x1b[?1006h");
        parser
    }

    #[test]
    fn shell_mouse_reports_are_translated_to_the_shell_area() {
        let mut v = view(false, None);
        let mut parser = tracking_parser();
        // The 80% box's shell starts at (11, 6).
        let out = v.route(&sgr(0, 15, 9, false), &mut parser);
        assert_eq!(out, sgr(0, 4, 3, false));
        // Dragging out of the shell stays inside it until release.
        let out = v.route(&sgr(32, 2, 1, false), &mut parser);
        assert_eq!(out, sgr(32, 0, 0, false));
        assert_eq!(
            v.route(&sgr(0, 2, 1, true), &mut parser),
            sgr(0, 0, 0, true)
        );
        // The legacy encoding, as an app that asked for X10 reports gets it.
        let mut legacy = vt100::Parser::new(38, 78, 0);
        legacy.process(b"\x1b[?1000h");
        assert_eq!(
            v.route(&sgr(0, 11, 6, false), &mut legacy),
            b"\x1b[M\x20\x21\x21".to_vec()
        );
        assert_eq!(
            v.route(&sgr(0, 11, 6, true), &mut legacy),
            b"\x1b[M\x23\x21\x21".to_vec()
        );
        // A drag let go outside the view, whose release Herdr drops: the
        // next press on a button releases it in the shell, then works.
        v.route(&sgr(2, 15, 9, false), &mut parser);
        let (full, shell) = (v.layout().fullscreen_button, v.layout().shell);
        assert_eq!(
            v.route(&sgr(0, full.x, full.y, false), &mut parser),
            sgr(2, full.x - shell.x, 0, true)
        );
        assert!(v.cfg.fullscreen);
        v.route(&sgr(0, full.x, full.y, true), &mut parser);
        v.toggle_fullscreen();
        // A second button during a real drag is a chord: both reach the shell.
        let mut out = v.route(&sgr(0, 15, 9, false), &mut parser);
        out.extend(v.route(&sgr(2, 16, 9, false), &mut parser));
        assert_eq!(out, [sgr(0, 4, 3, false), sgr(2, 5, 3, false)].concat());
        // Letting go of the second button first keeps the drag clamped.
        v.route(&sgr(2, 16, 9, true), &mut parser);
        assert_eq!(
            v.route(&sgr(32, 2, 1, false), &mut parser),
            sgr(32, 0, 0, false)
        );
        v.route(&sgr(0, 2, 1, true), &mut parser);
        assert_eq!(v.grab, Grab::None);
        // A stale grab in an app that then quit tracking the mouse does not
        // keep the wheel from scrolling back.
        v.route(&sgr(2, 15, 9, false), &mut parser);
        parser.process(b"\x1b[?1002l");
        assert_eq!(v.route(&sgr(64, 15, 9, false), &mut parser), b"");
        assert_eq!(v.grab, Grab::None);
        parser.process(b"\x1b[?1002h");
        // A report cut off at the end of a read waits for its rest.
        assert_eq!(v.input(b"\x1b[<0;16;1", &mut parser), Some(Vec::new()));
        assert_eq!(v.input(b"0M", &mut parser), Some(sgr(0, 4, 3, false)));
        assert_eq!(
            v.route(&sgr(0, 15, 9, true), &mut parser),
            sgr(0, 4, 3, true)
        );
        // A shell that did not ask gets nothing; keys still pass.
        let mut plain = vt100::Parser::new(38, 78, 0);
        assert_eq!(v.route(&sgr(0, 15, 9, false), &mut plain), b"");
        assert_eq!(v.route(&sgr(0, 15, 9, true), &mut plain), b"");
        assert_eq!(v.route(b"ls\r", &mut plain), b"ls\r");
    }

    #[test]
    fn fullscreen_button_toggles_without_reaching_the_shell() {
        let temp = tempfile::tempdir().unwrap();
        let mut v = view(false, Some(temp.path().join("view.json")));
        let mut parser = tracking_parser();
        let button = v.layout().fullscreen_button;
        assert_eq!(
            v.route(&sgr(0, button.x + 1, button.y, false), &mut parser),
            b""
        );
        assert!(v.cfg.fullscreen);
        assert_eq!(v.layout().frame, v.area);
        assert!(v.load().fullscreen);
        // The release lands over the shell now, but belongs to the button.
        assert_eq!(
            v.route(&sgr(0, button.x + 1, button.y, true), &mut parser),
            b""
        );
        // The same button, now in the top-right of the full area, restores.
        let button = v.layout().fullscreen_button;
        assert_eq!(button, Rect::new(96, 0, 3, 1));
        v.route(&sgr(0, button.x, 0, false), &mut parser);
        v.route(&sgr(0, button.x, 0, true), &mut parser);
        assert!(!v.cfg.fullscreen);
        assert_eq!(v.layout().frame, Rect::new(10, 5, 80, 40));
    }

    #[test]
    fn popup_ignores_fullscreen_while_it_is_being_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let mut v = view(true, Some(temp.path().join("view.json")));
        v.reopening.store(true, Ordering::SeqCst);
        v.toggle_fullscreen();
        assert!(!v.cfg.fullscreen);
        assert!(!v.load().fullscreen);
    }

    #[test]
    fn a_failed_popup_reopen_restores_the_state_before_it() {
        let temp = tempfile::tempdir().unwrap();
        let mut v = view(true, Some(temp.path().join("view.json")));
        // Applying a size from resize mode, then the helper failing.
        v.enter_resize();
        v.resize_by(-30, -20);
        v.revert = Some(v.snapshot());
        v.resize = None;
        v.store(&Saved {
            width_pct: Some(50),
            height_pct: Some(60),
            fullscreen: false,
        });
        v.reopen_failed();
        assert!(v.resize.is_some(), "back in resize mode, in the full popup");
        assert_eq!(v.cfg.size(true), (50, 60));
        assert_eq!(v.load(), Saved::default());
        // A cancelled helper that already exited is not reverted twice.
        v.cancel_reopen();
        assert!(v.resize.is_some());
    }

    #[test]
    fn dragging_the_resize_button_resizes_and_applies_on_release() {
        let temp = tempfile::tempdir().unwrap();
        let mut v = view(false, Some(temp.path().join("view.json")));
        let mut parser = tracking_parser();
        // Grab the icon one cell right of the corner, drag the corner to (25, 15).
        let button = v.layout().resize_button;
        assert_eq!(button, Rect::new(11, 5, 3, 1));
        v.route(&sgr(0, 12, 5, false), &mut parser);
        assert!(v.resize.is_some());
        v.route(&sgr(32, 27, 15, false), &mut parser);
        assert_eq!(v.cfg.size(false), (50, 40));
        assert_eq!(v.layout().frame, Rect::new(25, 15, 50, 20));
        v.route(&sgr(0, 27, 15, true), &mut parser);
        assert!(v.resize.is_none());
        let saved = v.load();
        assert_eq!((saved.width_pct, saved.height_pct), (Some(50), Some(40)));
        // A drag let go outside the view, whose release Herdr drops: the
        // next press applies the size and still reaches the shell.
        v.route(&sgr(0, 26, 15, false), &mut parser);
        v.route(&sgr(32, 6, 5, false), &mut parser);
        assert!(v.resize.is_some());
        assert_eq!(
            v.route(&sgr(0, 50, 30, false), &mut parser),
            sgr(0, 44, 24, false)
        );
        assert!(v.resize.is_none());
        assert_eq!(v.load().width_pct, Some(90));
        // Esc mid-drag cancels; the rest of the drag no longer resizes.
        let button = v.layout().resize_button;
        v.route(&sgr(0, button.x, button.y, false), &mut parser);
        v.route(&sgr(32, 26, 15, false), &mut parser);
        assert!(v.resize.is_some());
        v.route(b"\x1b", &mut parser);
        v.route(&sgr(32, 40, 20, false), &mut parser);
        v.route(&sgr(0, 40, 20, true), &mut parser);
        assert!(v.resize.is_none());
        assert_eq!(v.cfg.size(false), (90, v.load().height_pct.unwrap()));
    }

    #[test]
    fn resize_mode_keys_adjust_and_escape_restores() {
        let mut v = view(false, None);
        v.cfg.fullscreen = true;
        let mut parser = vt100::Parser::new(38, 78, 0);
        // A click without a drag enters resize mode at the windowed size.
        let button = v.layout().resize_button;
        v.route(&sgr(0, button.x, button.y, false), &mut parser);
        v.route(&sgr(0, button.x, button.y, true), &mut parser);
        assert!(v.resize.is_some() && !v.cfg.fullscreen);
        // Keys move the corner and never reach the shell, nor do their
        // kitty-protocol releases; other terminal input still does.
        assert_eq!(v.route(b"\x1b[D\x1b[Dj", &mut parser), b"");
        assert_eq!(
            v.route(b"\x1b[1;1:3D\x1b[106;1:3u\x1b[57441;2u\x1b[I", &mut parser),
            b"\x1b[I"
        );
        assert_eq!(v.cfg.size(false), (90, 75));
        assert_eq!(v.route(b"\x1b[C".repeat(30).as_slice(), &mut parser), b"");
        assert_eq!(v.cfg.size(false).0, 20);
        v.route(b"\x1b", &mut parser);
        assert!(v.resize.is_none());
        assert!(v.cfg.fullscreen);
        assert_eq!(v.cfg.size(false), (80, 80));
        // The release of that Esc stays too; later releases reach the shell.
        assert_eq!(v.route(b"\x1b[27;1:3u", &mut parser), b"");
        assert_eq!(v.route(b"\x1b[106;1:3u", &mut parser), b"\x1b[106;1:3u");
    }

    #[test]
    fn resize_mode_r_forgets_the_saved_size_and_fullscreen() {
        let temp = tempfile::tempdir().unwrap();
        let mut v = view(false, Some(temp.path().join("view.json")));
        v.cfg.fullscreen = true;
        v.store(&Saved {
            width_pct: Some(80),
            height_pct: Some(80),
            fullscreen: true,
        });
        let mut parser = vt100::Parser::new(38, 78, 0);
        // Outside resize mode, `r` is the shell's.
        assert_eq!(v.route(b"r", &mut parser), b"r");
        v.enter_resize();
        assert_eq!(v.route(b"r", &mut parser), b"");
        assert!(v.resize.is_none() && !v.cfg.fullscreen);
        // The configured width, and split mode's default height.
        assert_eq!(v.cfg.size(false), (70, 96));
        assert_eq!(v.load(), Saved::default());
        // The release of that `r` stays too.
        assert_eq!(v.route(b"\x1b[114;1:3u", &mut parser), b"");
        assert_eq!(v.route(b"r", &mut parser), b"r");
    }

    #[test]
    fn popup_shows_a_toolbar_and_the_wheel_scrolls_back() {
        let mut v = view(true, None);
        let layout = v.layout();
        assert!(!layout.boxed);
        assert_eq!(layout.shell, Rect::new(0, 1, 100, 49));
        let mut parser = vt100::Parser::new(49, 100, 100);
        for i in 0..80 {
            parser.process(format!("line {i}\r\n").as_bytes());
        }
        // Wheel up (button 64) over the shell scrolls back past one screen.
        for _ in 0..20 {
            assert_eq!(v.route(&sgr(64, 5, 5, false), &mut parser), b"");
        }
        assert_eq!(parser.screen().scrollback(), 32);
        // Typing returns to the bottom.
        assert_eq!(v.route(b"x", &mut parser), b"x");
        assert_eq!(parser.screen().scrollback(), 0);
        // In a full-screen app, the wheel sends arrow keys instead.
        parser.process(b"\x1b[?1049h");
        assert_eq!(
            v.route(&sgr(65, 5, 5, false), &mut parser),
            b"\x1b[B".repeat(3)
        );
    }
}
