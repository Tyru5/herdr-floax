//! Popup mode: hosts the floating shell in Herdr's native session-modal popup
//! (Herdr 0.7.4+), which floats over the live workspace.
//!
//! A popup receives every key, including Herdr's prefix, so the toggle
//! binding never reaches Herdr while the popup is open. This host forwards
//! bytes both ways and watches for the toggle binding itself, read from
//! Herdr's config. Seeing it, the host exits, which closes the popup; the
//! detached session (dtach/abduco/tmux) keeps the shell running.
//!
//! Keys arrive in whatever encoding the app inside requested: legacy bytes,
//! kitty keyboard protocol (`CSI 98;5u`), or xterm modifyOtherKeys
//! (`CSI 27;5;98~`). Binding syntax, legacy control bytes, and shifted
//! punctuation follow Herdr's own parser (src/config/keybinds.rs and
//! src/input/parse.rs in Herdr 0.9.5). Mouse and focus reports, terminal
//! replies, and bracketed pastes are input but not key presses, so they never
//! complete or cancel the binding.

use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use portable_pty::{native_pty_system, PtySize};
use serde_json::Value;

use crate::{instances, io_err, keybindings};

/// Modifier bits, as in the kitty keyboard protocol.
const SHIFT: u8 = 1;
const ALT: u8 = 2;
const CTRL: u8 = 4;
const SUPER: u8 = 8;
const HYPER: u8 = 16;

/// Special keys, using the kitty keyboard protocol's key codes.
const TAB: u32 = 9;
const ENTER: u32 = 13;
const ESC: u32 = 27;
const BACKSPACE: u32 = 127;
const LEFT: u32 = 57350;
const RIGHT: u32 = 57351;
const UP: u32 = 57352;
const DOWN: u32 = 57353;
const F1: u32 = 57364;

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

/// One key with modifiers. Letters are lowercase, with Shift as a modifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Chord {
    key: u32,
    mods: u8,
    /// The key's shifted character, when the terminal reports it (kitty's
    /// alternate key). Herdr matches shifted punctuation with it.
    shifted: Option<u32>,
}

impl Chord {
    fn new(key: u32, mods: u8) -> Self {
        match char::from_u32(key).filter(char::is_ascii_uppercase) {
            Some(c) => Self {
                key: c.to_ascii_lowercase() as u32,
                mods: mods | SHIFT,
                shifted: None,
            },
            None => Self {
                key,
                mods,
                shifted: None,
            },
        }
    }
}

fn is_shifted_punctuation(key: u32) -> bool {
    char::from_u32(key).is_some_and(|c| "!@#$%^&*()_+{}|:\"<>?~".contains(c))
}

/// Herdr's matching rule: an exact match, or a shifted key whose shifted
/// character is the bound punctuation, such as Shift+= for `plus`.
fn matches(actual: &Chord, expected: &Chord) -> bool {
    if actual.key == expected.key && actual.mods == expected.mods {
        return true;
    }
    actual.mods & SHIFT != 0
        && actual.mods & !SHIFT == expected.mods
        && match actual.shifted {
            Some(shifted) => shifted == expected.key,
            None => actual.key == expected.key && is_shifted_punctuation(expected.key),
        }
}

/// Parses Herdr binding syntax such as `ctrl+b`, `shift+f`, `F`, `plus`,
/// `tab`, or `f5`, mirroring Herdr's `parse_key_combo`.
fn parse_chord(text: &str) -> Option<Chord> {
    let text = text.trim();
    let (mods_text, key_text) = if text == "+" {
        ("", "+")
    } else if let Some(mods) = text.strip_suffix("++") {
        (mods, "+")
    } else {
        match text.rsplit_once('+') {
            Some((mods, key)) => (mods, key),
            None => ("", text),
        }
    };
    let mut mods = 0;
    for token in mods_text
        .split('+')
        .filter(|t| !mods_text.is_empty() || !t.is_empty())
    {
        mods |= match token.trim().to_lowercase().as_str() {
            "ctrl" | "control" => CTRL,
            "shift" => SHIFT,
            "alt" | "option" | "meta" => ALT,
            "cmd" | "command" | "super" => SUPER,
            "hyper" => HYPER,
            _ => return None,
        };
    }
    let key_text = key_text.trim();
    let single = {
        let mut chars = key_text.chars();
        chars.next().filter(|_| chars.next().is_none())
    };
    let lower = key_text.to_lowercase();
    let key = match lower.as_str() {
        "space" => ' ' as u32,
        "enter" | "return" => ENTER,
        "esc" | "escape" => ESC,
        "tab" => TAB,
        "backspace" | "bs" => BACKSPACE,
        "left" => LEFT,
        "right" => RIGHT,
        "up" => UP,
        "down" => DOWN,
        "minus" => '-' as u32,
        "comma" => ',' as u32,
        "period" => '.' as u32,
        "slash" => '/' as u32,
        "backslash" => '\\' as u32,
        "quote" => '\'' as u32,
        "double_quote" | "double-quote" => '"' as u32,
        "semicolon" => ';' as u32,
        "colon" => ':' as u32,
        "percent" => '%' as u32,
        "ampersand" => '&' as u32,
        "backtick" => '`' as u32,
        "plus" => '+' as u32,
        _ if single.is_some() => single? as u32,
        name if name.starts_with('f') => match name[1..].parse::<u32>().ok()? {
            n @ 1..=35 => F1 + n - 1,
            _ => return None,
        },
        _ => return None,
    };
    Some(Chord::new(key, mods))
}

/// Key sequences that hide the popup: each `herdr-floax.toggle` binding,
/// expanded once per configured prefix key.
fn triggers(config: &toml::Table) -> Vec<Vec<Chord>> {
    let keys = config.get("keys");
    let strings = |value: Option<&toml::Value>| -> Vec<String> {
        match value {
            Some(toml::Value::String(s)) => vec![s.clone()],
            Some(toml::Value::Array(items)) => items
                .iter()
                .filter_map(|i| i.as_str().map(String::from))
                .collect(),
            _ => Vec::new(),
        }
    };
    let mut prefixes = strings(keys.and_then(|k| k.get("prefix")));
    if prefixes.is_empty() {
        prefixes.push("ctrl+b".into());
    }
    let prefixes: Vec<Chord> = prefixes.iter().filter_map(|p| parse_chord(p)).collect();
    let bindings = keys
        .and_then(|k| k.get("command"))
        .and_then(toml::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut found = Vec::new();
    for binding in bindings {
        if binding.get("command").and_then(toml::Value::as_str) != Some("herdr-floax.toggle") {
            continue;
        }
        for key in strings(binding.get("key")) {
            match key.trim().strip_prefix("prefix+") {
                Some(rest) => {
                    if let Some(chord) = parse_chord(rest) {
                        found.extend(prefixes.iter().map(|&p| vec![p, chord]));
                    }
                }
                None => found.extend(parse_chord(&key).map(|c| vec![c])),
            }
        }
    }
    found
}

/// Length of the token at the start of `buf`: a CSI or SS3 sequence, an
/// X10 mouse report, a terminated OSC/DCS/APC/PM/SOS string, an
/// ESC-prefixed (Alt) byte, a UTF-8 character, or a single byte. Herdr writes
/// each key in one write, so a sequence cut off at the end of a read is taken
/// as is rather than buffered, which would delay a lone Escape.
fn token_len(buf: &[u8]) -> usize {
    let rest = buf.len();
    match buf {
        [] => 0,
        [0x1b, b'[', b'M', ..] => 6.min(rest),
        [0x1b, b'[', tail @ ..] => {
            let params = tail
                .iter()
                .take_while(|b| (0x20..=0x3f).contains(*b))
                .count();
            match tail.get(params) {
                Some(0x40..=0x7e) => params + 3,
                _ => rest,
            }
        }
        [0x1b, b'O', ..] => 3.min(rest),
        [0x1b, b']' | b'P' | b'_' | b'^' | b'X', tail @ ..] => {
            // Unterminated, this is Alt plus that key.
            (0..tail.len())
                .find_map(|i| match tail[i..] {
                    [0x07, ..] => Some(i + 3),
                    [0x1b, b'\\', ..] => Some(i + 4),
                    _ => None,
                })
                .unwrap_or(2)
        }
        [0x1b, b, ..] if *b < 0x80 => 2,
        [0x1b, ..] => 1,
        [lead @ 0xc0..=0xf7, ..] => {
            let len = if *lead >= 0xf0 {
                4
            } else if *lead >= 0xe0 {
                3
            } else {
                2
            };
            len.min(rest)
        }
        _ => 1,
    }
}

/// A decoded token. `Other` is a key press no trigger can use; `Input` is
/// input that is not a key press (releases, modifier-only keys, mouse and
/// focus reports, terminal replies).
#[derive(Debug, PartialEq)]
enum Key {
    Press(Chord),
    Other,
    Input,
}

/// Herdr's legacy byte mapping (`parse_legacy_key_sequence`).
fn legacy(b: u8) -> Option<Chord> {
    let (key, mods) = match b {
        b'\r' => (ENTER, 0),
        b'\t' => (TAB, 0),
        0x1b => (ESC, 0),
        0x7f => (BACKSPACE, 0),
        0x00 => (' ' as u32, CTRL),
        0x01..=0x1a => (u32::from(b) + 96, CTRL),
        0x1c => ('\\' as u32, CTRL),
        0x1d => (']' as u32, CTRL),
        0x1e => ('^' as u32, CTRL),
        0x1f => ('_' as u32, CTRL),
        0x20..=0x7e => (u32::from(b), 0),
        _ => return None,
    };
    Some(Chord::new(key, mods))
}

/// A key press, unless the kitty event type is a release.
fn press(key: u32, modifiers: Option<u32>, event: Option<u32>, shifted: Option<u32>) -> Key {
    if event == Some(3) || (57441..=57454).contains(&key) {
        return Key::Input;
    }
    // Caps Lock, Num Lock, and kitty's Meta bit are not Herdr modifiers.
    let mods = (modifiers.unwrap_or(1).saturating_sub(1) & 0x1f) as u8;
    let mut chord = Chord::new(key, mods);
    chord.shifted = shifted;
    Key::Press(chord)
}

fn decode(token: &[u8]) -> Key {
    match token {
        [b] => legacy(*b).map_or(Key::Other, Key::Press),
        [0x1b, b'[', b'M', ..] => Key::Input,
        [0x1b, b'[', params @ .., last] => decode_csi(params, *last),
        [0x1b, b'O', last] => {
            let key = match last {
                b'A' => UP,
                b'B' => DOWN,
                b'C' => RIGHT,
                b'D' => LEFT,
                b'P'..=b'S' => F1 + u32::from(last - b'P'),
                _ => return Key::Other,
            };
            press(key, None, None, None)
        }
        [0x1b, b']' | b'P' | b'_' | b'^' | b'X', .., 0x07 | b'\\'] if token.len() > 2 => Key::Input,
        [0x1b, b] => match legacy(*b) {
            Some(mut chord) => {
                chord.mods |= ALT;
                Key::Press(chord)
            }
            None => Key::Other,
        },
        _ => match std::str::from_utf8(token)
            .ok()
            .and_then(|s| s.chars().next())
        {
            Some(c) => press(c as u32, None, None, None),
            None => Key::Other,
        },
    }
}

fn decode_csi(params: &[u8], last: u8) -> Key {
    // Cut off at the end of a read: forwarded, but unknown.
    if !(0x40..=0x7e).contains(&last) {
        return Key::Other;
    }
    // Private markers start mouse reports and terminal replies.
    if matches!(params.first(), Some(b'<' | b'=' | b'>' | b'?')) {
        return Key::Input;
    }
    let Ok(params) = std::str::from_utf8(params) else {
        return Key::Other;
    };
    // Each field holds ':'-separated sub-parameters; empty ones are None.
    let fields: Vec<Vec<Option<u32>>> = params
        .split(';')
        .map(|f| f.split(':').map(|n| n.parse().ok()).collect())
        .collect();
    let get = |f: usize, s: usize| fields.get(f).and_then(|f| f.get(s).copied()).flatten();
    let (mods, event) = (get(1, 0), get(1, 1));
    let key = match last {
        b'u' => return press(get(0, 0).unwrap_or(0), mods, event, get(0, 1)),
        b'~' => match get(0, 0) {
            Some(27) => return press(get(2, 0).unwrap_or(0), mods, None, None),
            Some(n @ 11..=15) => F1 + n - 11,
            Some(n @ 17..=21) => F1 + n - 12,
            Some(23) => F1 + 10,
            Some(24) => F1 + 11,
            _ => return Key::Other,
        },
        b'A' => UP,
        b'B' => DOWN,
        b'C' => RIGHT,
        b'D' => LEFT,
        b'Z' => return press(TAB, Some(u32::from(SHIFT) + 1), event, None),
        // Focus reports.
        b'I' | b'O' if params.is_empty() => return Key::Input,
        // A cursor position report reads as F3 only with a row of 1.
        b'R' if get(0, 0).is_some_and(|row| row != 1) => return Key::Input,
        b'P'..=b'S' => F1 + u32::from(last - b'P'),
        b'E' | b'F' | b'H' => return Key::Other,
        // Every other final ends a terminal reply, not a key.
        _ => return Key::Input,
    };
    press(key, mods, event, None)
}

/// Forwards input to the shell, holding back a possible trigger's first key
/// until the next key shows whether the sequence completes.
struct Interceptor {
    triggers: Vec<Vec<Chord>>,
    /// Triggers whose first key was just pressed.
    pending: Vec<usize>,
    held: Vec<u8>,
    /// Inside a bracketed paste, forward verbatim until its end marker.
    paste: bool,
    /// Bytes that may start the paste end marker, waiting for the next read.
    carry: Vec<u8>,
}

impl Interceptor {
    fn new(triggers: Vec<Vec<Chord>>) -> Self {
        Self {
            triggers,
            pending: Vec::new(),
            held: Vec::new(),
            paste: false,
            carry: Vec::new(),
        }
    }

    /// Bytes to forward, or `None` when a trigger completed (hide).
    fn feed(&mut self, input: &[u8]) -> Option<Vec<u8>> {
        let mut data = std::mem::take(&mut self.carry);
        data.extend_from_slice(input);
        let mut out = Vec::with_capacity(data.len());
        let mut rest = &data[..];
        while !rest.is_empty() {
            if self.paste {
                // Pasted text can hold anything, so scan for the marker
                // instead of tokenizing it.
                if let Some(i) = rest.windows(PASTE_END.len()).position(|w| w == PASTE_END) {
                    let end = i + PASTE_END.len();
                    out.extend_from_slice(&rest[..end]);
                    rest = &rest[end..];
                    self.paste = false;
                    continue;
                }
                let keep = (1..PASTE_END.len())
                    .rev()
                    .find(|&n| rest.ends_with(&PASTE_END[..n]))
                    .unwrap_or(0);
                out.extend_from_slice(&rest[..rest.len() - keep]);
                self.carry = rest[rest.len() - keep..].to_vec();
                break;
            }
            let token = &rest[..token_len(rest)];
            rest = &rest[token.len()..];
            if token == PASTE_START {
                self.flush(&mut out);
                out.extend_from_slice(token);
                self.paste = true;
                continue;
            }
            let key = decode(token);
            if !self.pending.is_empty() {
                match &key {
                    Key::Input => {
                        self.held.extend_from_slice(token);
                        continue;
                    }
                    Key::Press(c)
                        if self
                            .pending
                            .iter()
                            .any(|&t| matches(c, &self.triggers[t][1])) =>
                    {
                        return None;
                    }
                    // Like Herdr's prefix mode, the next key ends the
                    // sequence; it does not start another.
                    _ => {
                        self.flush(&mut out);
                        out.extend_from_slice(token);
                        continue;
                    }
                }
            }
            if let Key::Press(c) = &key {
                if self
                    .triggers
                    .iter()
                    .any(|t| t.len() == 1 && matches(c, &t[0]))
                {
                    return None;
                }
                self.pending = (0..self.triggers.len())
                    .filter(|&t| self.triggers[t].len() == 2 && matches(c, &self.triggers[t][0]))
                    .collect();
                if !self.pending.is_empty() {
                    self.held.extend_from_slice(token);
                    continue;
                }
            }
            out.extend_from_slice(token);
        }
        Some(out)
    }

    fn flush(&mut self, out: &mut Vec<u8>) {
        out.append(&mut self.held);
        self.pending.clear();
    }
}

fn size() -> PtySize {
    let (cols, rows) = ratatui::crossterm::terminal::size().unwrap_or((80, 24));
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

pub fn run() -> io::Result<()> {
    // Popup processes get no HERDR_WORKSPACE_ID. The opener passes it with
    // --env; a popup opened another way falls back to the invocation context.
    // Set before any thread starts, so the shell inherits both values.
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
    let workspace = std::env::var("HERDR_WORKSPACE_ID").map_err(io_err)?;
    // Held until exit: tells toggle and the picker which workspace's popup
    // is open, and that the open popup is Floax's.
    let _claim = instances::claim_popup(&workspace)?;
    // Without a readable config, the backend's detach key still hides.
    let mut interceptor = Interceptor::new(
        keybindings::herdr_config()
            .map(|c| triggers(&c))
            .unwrap_or_default(),
    );

    let pair = native_pty_system().openpty(size()).map_err(io_err)?;
    let mut child = pair
        .slave
        .spawn_command(crate::shell_command())
        .map_err(io_err)?;
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().map_err(io_err)?;
    std::thread::spawn(move || {
        let mut out = io::stdout();
        let mut buf = [0u8; 8192];
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            if out.write_all(&buf[..n]).and_then(|()| out.flush()).is_err() {
                break;
            }
        }
        std::process::exit(0);
    });
    std::thread::spawn(move || {
        let _ = child.wait();
        // The reader exits at EOF once its output is shown. Another process
        // can keep the PTY open past the shell, so stop waiting after a
        // moment rather than leaving the popup up.
        std::thread::sleep(Duration::from_millis(200));
        std::process::exit(0);
    });
    let master = Arc::new(Mutex::new(pair.master));
    let resizer = Arc::clone(&master);
    let mut signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGWINCH])?;
    std::thread::spawn(move || {
        for _ in signals.forever() {
            let _ = resizer.lock().unwrap().resize(size());
        }
    });

    ratatui::crossterm::terminal::enable_raw_mode()?;
    // Taken last: dropping this writer sends EOF, which would reach the
    // detached shell and end it. From here on, every exit skips its drop.
    let mut writer = master.lock().unwrap().take_writer().map_err(io_err)?;
    let mut stdin = io::stdin();
    let mut buf = [0u8; 2048];
    loop {
        let n = match stdin.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let Some(out) = interceptor.feed(&buf[..n]) else {
            break;
        };
        if writer
            .write_all(&out)
            .and_then(|()| writer.flush())
            .is_err()
        {
            break;
        }
    }
    let _ = ratatui::crossterm::terminal::disable_raw_mode();
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(text: &str) -> Vec<Vec<Chord>> {
        triggers(&toml::from_str(text).unwrap())
    }

    fn toggle(key: &str) -> String {
        format!("[[keys.command]]\nkey = '{key}'\ncommand = 'herdr-floax.toggle'\n")
    }

    /// Whether `input` hides a popup bound to `key` (with the default prefix).
    fn hides(key: &str, input: &[u8]) -> bool {
        Interceptor::new(config(&toggle(key))).feed(input).is_none()
    }

    #[test]
    fn triggers_follow_herdr_prefix_and_toggle_binding() {
        let chord = |s| parse_chord(s).unwrap();
        assert_eq!(
            config(&toggle("prefix+f")),
            vec![vec![chord("ctrl+b"), chord("f")]]
        );
        let custom = config(&format!(
            "[keys]\nprefix = ['ctrl+space', 'ctrl+s']\n{}{}\
             [[keys.command]]\nkey = 'prefix+i'\ncommand = 'herdr-floax.instances'\n",
            toggle("prefix+F"),
            toggle("ctrl+alt+g"),
        ));
        assert_eq!(
            custom,
            vec![
                vec![chord("ctrl+space"), chord("shift+f")],
                vec![chord("ctrl+s"), chord("shift+f")],
                vec![chord("ctrl+alt+g")],
            ]
        );
        assert!(
            config("").is_empty(),
            "no toggle binding, nothing to intercept"
        );
        // Herdr's key names, modifier aliases, and literal plus.
        assert_eq!(chord("Control+Option+TAB"), chord("ctrl+alt+tab"));
        assert_eq!(chord("cmd+k").mods, SUPER);
        assert_eq!(chord("ctrl++"), Chord::new('+' as u32, CTRL));
        assert_eq!(chord("f12").key, F1 + 11);
        assert!(
            parse_chord("ctrl+pageup").is_none(),
            "not Herdr binding syntax"
        );
    }

    #[test]
    fn hides_on_trigger_in_every_key_encoding() {
        for (encoding, input) in [
            ("legacy", &b"\x02f"[..]),
            ("kitty", b"\x1b[98;5u\x1b[102u"),
            (
                "kitty, all keys + events",
                b"\x1b[98;5u\x1b[57442;5:1u\x1b[98;5:3u\x1b[102;;102u",
            ),
            ("modifyOtherKeys", b"\x1b[27;5;98~f"),
        ] {
            assert!(hides("prefix+f", input), "{encoding}");
        }
        // The prefix and key can arrive in separate reads.
        let mut split = Interceptor::new(config(&toggle("prefix+f")));
        assert_eq!(split.feed(b"ls\x02"), Some(b"ls".to_vec()));
        assert_eq!(split.feed(b"f"), None);
        // A shifted binding does not fire on the unshifted key, and vice versa.
        assert!(hides("prefix+shift+f", b"\x02F"));
        assert!(!hides("prefix+shift+f", b"\x02f"));
        assert!(!hides("prefix+f", b"\x02F"));
    }

    #[test]
    fn named_keys_control_bytes_and_shifted_punctuation_match_like_herdr() {
        for (key, input) in [
            ("prefix+tab", &b"\x02\t"[..]),
            ("prefix+enter", b"\x02\r"),
            ("prefix+esc", b"\x02\x1b"),
            ("prefix+backspace", b"\x02\x7f"),
            ("prefix+up", b"\x02\x1b[A"),
            ("prefix+up", b"\x02\x1bOA"),
            ("prefix+shift+tab", b"\x02\x1b[Z"),
            ("prefix+f5", b"\x02\x1b[15~"),
            ("prefix+ctrl+left", b"\x02\x1b[1;5D"),
            ("prefix+alt+x", b"\x02\x1bx"),
            ("prefix+cmd+k", b"\x02\x1b[107;9u"),
            ("prefix+é", "\x02é".as_bytes()),
            // Shifted punctuation: legacy, modifyOtherKeys, kitty alternate.
            ("prefix+plus", b"\x02+"),
            ("prefix+plus", b"\x02\x1b[27;2;43~"),
            ("prefix+plus", b"\x02\x1b[61:43;2u"),
            ("prefix+?", b"\x02\x1b[47:63;2u"),
        ] {
            assert!(hides(key, input), "{key} via {input:?}");
        }
        // Without an alternate key, Shift+= is not `plus` (as in Herdr).
        assert!(!hides("prefix+plus", b"\x02\x1b[61;2u"));
        // Control-byte prefixes beyond the letters.
        for (prefix, byte) in [("ctrl+\\\\", 0x1c), ("ctrl+]", 0x1d), ("ctrl+_", 0x1f)] {
            let cfg = config(&format!(
                "[keys]\nprefix = \"{prefix}\"\n{}",
                toggle("prefix+f")
            ));
            assert_eq!(Interceptor::new(cfg).feed(&[byte, b'f']), None, "{prefix}");
        }
    }

    #[test]
    fn non_key_input_neither_completes_nor_cancels_a_trigger() {
        for (what, report) in [
            ("SGR mouse", &b"\x1b[<35;10;5M"[..]),
            ("X10 mouse", b"\x1b[M #!"),
            ("focus", b"\x1b[I"),
            ("cursor report", b"\x1b[12;40R"),
            ("device attributes", b"\x1b[?62;22c"),
            ("kitty flags reply", b"\x1b[?1u"),
            ("window size reply", b"\x1b[8;24;80t"),
            ("color reply, BEL", b"\x1b]11;rgb:0000/0000/0000\x07"),
            ("color reply, ST", b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\"),
        ] {
            let mut input = b"\x02".to_vec();
            input.extend_from_slice(report);
            input.push(b'f');
            assert!(hides("prefix+f", &input), "{what}");
            // Alone, it passes through and does not look like a key.
            let mut i = Interceptor::new(config(&toggle("ctrl+g")));
            assert_eq!(i.feed(report), Some(report.to_vec()), "{what}");
        }
        // Unterminated, ESC ] is Alt+].
        assert!(hides("prefix+alt+]", b"\x02\x1b]"));
    }

    #[test]
    fn pastes_pass_through_verbatim() {
        let mut i = Interceptor::new(config(&toggle("prefix+f")));
        let paste = b"\x1b[200~echo \x02f \x1b]x \x1b[201~";
        assert_eq!(i.feed(paste), Some(paste.to_vec()));
        // The end marker can be split across reads.
        assert_eq!(
            i.feed(b"\x1b[200~a\x02f\x1b[20"),
            Some(b"\x1b[200~a\x02f".to_vec())
        );
        assert_eq!(i.feed(b"1~"), Some(b"\x1b[201~".to_vec()));
        // After the paste, the trigger works again.
        assert_eq!(i.feed(b"\x02f"), None);
    }

    #[test]
    fn other_input_passes_through_unchanged_and_in_order() {
        let mut i = Interceptor::new(config(&toggle("prefix+f")));
        // Prefix plus another key (tmux's own C-b d), Escape, arrows,
        // kitty-encoded Ctrl-C, Alt-x, and UTF-8.
        for input in [
            &b"\x02d"[..],
            b"\x1b",
            b"\x1b[A\x1bOB",
            b"\x1b[99;5u",
            b"\x1bx",
            "héllo".as_bytes(),
        ] {
            assert_eq!(i.feed(input), Some(input.to_vec()));
        }
        // A doubled prefix forwards both, like Herdr's literal prefix.
        assert_eq!(i.feed(b"\x02\x02"), Some(b"\x02\x02".to_vec()));
        assert_eq!(i.feed(b"f"), Some(b"f".to_vec()));
        assert_eq!(
            i.feed(b"\x02\x1b[98;5:3u"),
            Some(Vec::new()),
            "release keeps it held"
        );
        assert_eq!(i.feed(b"x"), Some(b"\x02\x1b[98;5:3ux".to_vec()));
    }
}
