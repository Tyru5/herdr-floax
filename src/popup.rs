//! Popup-mode key handling. Herdr's native session-modal popup (Herdr
//! 0.7.4+) floats over the live workspace and receives every key, including
//! Herdr's prefix, so Floax's bindings never reach Herdr while the popup is
//! open. The view host (`view.rs`) watches for the toggle, instances, and
//! fullscreen bindings itself, read from Herdr's config. On the toggle
//! binding the host exits, which closes the popup; on the instances binding
//! it opens the picker, which takes the popup's place. The detached session
//! (dtach/abduco/tmux) keeps the shell running.
//!
//! Keys arrive in whatever encoding the app inside requested: legacy bytes,
//! kitty keyboard protocol (`CSI 98;5u`), or xterm modifyOtherKeys
//! (`CSI 27;5;98~`). Binding syntax, legacy control bytes, and shifted
//! punctuation follow Herdr's own parser (src/config/keybinds.rs and
//! src/input/parse.rs in Herdr 0.9.5). Mouse and focus reports, terminal
//! replies, and bracketed pastes are input but not key presses, so they never
//! complete or cancel the binding.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::{instances, keybindings};

/// Modifier bits, as in the kitty keyboard protocol.
const SHIFT: u8 = 1;
const ALT: u8 = 2;
const CTRL: u8 = 4;
const SUPER: u8 = 8;
const HYPER: u8 = 16;

/// Special keys, using the kitty keyboard protocol's key codes.
const TAB: u32 = 9;
pub(crate) const ENTER: u32 = 13;
pub(crate) const ESC: u32 = 27;
const BACKSPACE: u32 = 127;
pub(crate) const LEFT: u32 = 57350;
pub(crate) const RIGHT: u32 = 57351;
pub(crate) const UP: u32 = 57352;
pub(crate) const DOWN: u32 = 57353;
const F1: u32 = 57364;

pub(crate) const PASTE_START: &[u8] = b"\x1b[200~";
pub(crate) const PASTE_END: &[u8] = b"\x1b[201~";

/// One key with modifiers. Letters are lowercase, with Shift as a modifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Chord {
    pub(crate) key: u32,
    pub(crate) mods: u8,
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

/// What a completed key sequence does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// `herdr-floax.toggle`: hide the popup.
    Hide,
    /// `herdr-floax.instances`: open the picker, which replaces the popup, as
    /// the binding does outside the popup.
    Picker,
    /// `herdr-floax.fullscreen`: toggle fullscreen.
    Fullscreen,
    /// `herdr-floax.preset-N`: preset N's window.
    Preset(u8),
}

impl Action {
    /// The view the binding toggles: the shell's (empty) or a preset's.
    /// `None` for bindings that are not a view's toggle. In a popup, the
    /// binding of the view it shows hides it; another view's replaces it.
    pub(crate) fn view(self) -> Option<String> {
        match self {
            Action::Hide => Some(String::new()),
            Action::Preset(n) => Some(n.to_string()),
            Action::Picker | Action::Fullscreen => None,
        }
    }
}

/// One string or a list of strings, as Herdr's config allows.
fn strings(value: Option<&toml::Value>) -> Vec<String> {
    match value {
        Some(toml::Value::String(s)) => vec![s.clone()],
        Some(toml::Value::Array(items)) => items
            .iter()
            .filter_map(|i| i.as_str().map(String::from))
            .collect(),
        _ => Vec::new(),
    }
}

/// `keys.prefix`: one key or a list, `ctrl+b` by default.
fn prefixes(config: &toml::Table) -> Vec<Chord> {
    let mut prefixes = strings(config.get("keys").and_then(|k| k.get("prefix")));
    if prefixes.is_empty() {
        prefixes.push("ctrl+b".into());
    }
    prefixes.iter().filter_map(|p| parse_chord(p)).collect()
}

/// Key sequences the host acts on: each `herdr-floax.toggle`,
/// `herdr-floax.instances`, `herdr-floax.fullscreen`, and
/// `herdr-floax.preset-N` binding, expanded once per configured prefix key.
pub(crate) fn triggers(config: &toml::Table) -> Vec<(Action, Vec<Chord>)> {
    let keys = config.get("keys");
    let prefixes = prefixes(config);
    let bindings = keys
        .and_then(|k| k.get("command"))
        .and_then(toml::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut found = Vec::new();
    for binding in bindings {
        let action = match binding.get("command").and_then(toml::Value::as_str) {
            Some("herdr-floax.toggle") => Action::Hide,
            Some("herdr-floax.instances") => Action::Picker,
            Some("herdr-floax.fullscreen") => Action::Fullscreen,
            Some(command) => match command.strip_prefix("herdr-floax.preset-") {
                Some(preset) if crate::config::is_preset(preset) => {
                    Action::Preset(preset.parse().unwrap_or_default())
                }
                _ => continue,
            },
            None => continue,
        };
        for key in strings(binding.get("key")) {
            match key.trim().strip_prefix("prefix+") {
                Some(rest) => {
                    if let Some(chord) = parse_chord(rest) {
                        found.extend(prefixes.iter().map(|&p| (action, vec![p, chord])));
                    }
                }
                None => found.extend(parse_chord(&key).map(|c| (action, vec![c]))),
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
pub(crate) fn token_len(buf: &[u8]) -> usize {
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
pub(crate) enum Key {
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

/// An SGR mouse report cut off at the end of a read, such as `CSI <0;16;1`.
fn partial_mouse(token: &[u8]) -> bool {
    token
        .strip_prefix(b"\x1b[<")
        .is_some_and(|rest| rest.iter().all(|b| b.is_ascii_digit() || *b == b';'))
}

/// A kitty-protocol key event that is input but not a key press: a release,
/// such as `CSI 106;1:3u` or `CSI 1;1:3D`, or a modifier key's press. Returns
/// its key code (arrows as `LEFT` and so on, other finals as 0).
pub(crate) fn kitty_key_input(token: &[u8]) -> Option<u32> {
    let (last, params) = token.strip_prefix(b"\x1b[")?.split_last()?;
    if !b"u~ABCDEFHPQRSZ".contains(last) {
        return None;
    }
    let mut fields = params.split(|&b| b == b';');
    let number = |field: &[u8]| -> Option<u32> {
        std::str::from_utf8(field.split(|&b| b == b':').next()?)
            .ok()?
            .parse()
            .ok()
    };
    let first = fields.next().and_then(number);
    let release = fields
        .next()
        .and_then(|field| field.split(|&b| b == b':').nth(1))
        == Some(b"3");
    let key = match last {
        b'u' => first?,
        b'A' => UP,
        b'B' => DOWN,
        b'C' => RIGHT,
        b'D' => LEFT,
        _ => 0,
    };
    (release || (*last == b'u' && (57441..=57454).contains(&key))).then_some(key)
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

pub(crate) fn decode(token: &[u8]) -> Key {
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
pub(crate) struct Interceptor {
    triggers: Vec<(Action, Vec<Chord>)>,
    /// Triggers whose first key was just pressed.
    pending: Vec<usize>,
    held: Vec<u8>,
    /// Inside a bracketed paste, forward verbatim until its end marker.
    paste: bool,
    /// Bytes that may start the paste end marker, waiting for the next read.
    /// After a trigger, the rest of its read.
    carry: Vec<u8>,
    /// Length of the trigger's first key at the start of `held`.
    prefix_len: usize,
    /// Input before a completed trigger, forwarded by the next `feed`.
    out: Vec<u8>,
}

impl Interceptor {
    pub(crate) fn new(triggers: Vec<(Action, Vec<Chord>)>) -> Self {
        Self {
            triggers,
            pending: Vec::new(),
            held: Vec::new(),
            paste: false,
            carry: Vec::new(),
            prefix_len: 0,
            out: Vec::new(),
        }
    }

    /// Bytes to forward, or the action of a trigger that completed.
    pub(crate) fn feed(&mut self, input: &[u8]) -> Result<Vec<u8>, Action> {
        let mut data = std::mem::take(&mut self.carry);
        data.extend_from_slice(input);
        let mut out = std::mem::take(&mut self.out);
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
            // A mouse report cut off by the read: wait for its rest rather
            // than reading its pieces as keys.
            if rest.is_empty() && partial_mouse(token) {
                self.carry = token.to_vec();
                break;
            }
            if token == PASTE_START {
                self.flush(&mut out);
                out.extend_from_slice(token);
                self.paste = true;
                continue;
            }
            let key = decode(token);
            if !self.pending.is_empty() {
                if key == Key::Input {
                    self.held.extend_from_slice(token);
                    continue;
                }
                if let Key::Press(c) = &key {
                    let second = |&&t: &&usize| matches(c, &self.triggers[t].1[1]);
                    if let Some(&t) = self.pending.iter().find(second) {
                        // Only the prefix belongs to the binding; input held
                        // after it still reaches the shell.
                        out.extend_from_slice(&self.held[self.prefix_len..]);
                        let action = self.triggers[t].0;
                        return self.act(out, rest, action);
                    }
                }
                // Like Herdr's prefix mode, the next key ends the sequence;
                // it does not start another.
                self.flush(&mut out);
                out.extend_from_slice(token);
                continue;
            }
            if let Key::Press(c) = &key {
                if let Some((action, _)) = self
                    .triggers
                    .iter()
                    .find(|(_, t)| t.len() == 1 && matches(c, &t[0]))
                {
                    let action = *action;
                    return self.act(out, rest, action);
                }
                self.pending = (0..self.triggers.len())
                    .filter(|&t| {
                        let keys = &self.triggers[t].1;
                        keys.len() == 2 && matches(c, &keys[0])
                    })
                    .collect();
                if !self.pending.is_empty() {
                    self.held.extend_from_slice(token);
                    self.prefix_len = token.len();
                    continue;
                }
            }
            out.extend_from_slice(token);
        }
        Ok(out)
    }

    /// Ends `feed` at a completed trigger, keeping the input around it for
    /// the next `feed`: after the picker binding, the host keeps forwarding
    /// until the picker closes its popup.
    fn act(&mut self, out: Vec<u8>, rest: &[u8], action: Action) -> Result<Vec<u8>, Action> {
        self.out = out;
        self.carry = rest.to_vec();
        self.held.clear();
        self.pending.clear();
        Err(action)
    }

    fn flush(&mut self, out: &mut Vec<u8>) {
        out.append(&mut self.held);
        self.pending.clear();
    }
}

/// The instances binding inside the picker's popup. Like the shell popup,
/// the picker popup receives Herdr's prefix, so it matches the binding
/// itself, which closes it as the binding toggles the picker elsewhere.
pub struct PickerKeys {
    sequences: Vec<Vec<Chord>>,
    prefixes: Vec<Chord>,
    /// Sequences whose first key was the last key pressed.
    pending: Vec<usize>,
    /// The last key was a prefix that started no sequence's second key.
    armed: bool,
}

impl PickerKeys {
    /// Without a readable config, Esc and q still close the picker.
    pub fn load() -> Self {
        Self::new(&keybindings::herdr_config().unwrap_or_default())
    }

    fn new(config: &toml::Table) -> Self {
        let sequences = triggers(config)
            .into_iter()
            .filter(|(action, _)| *action == Action::Picker)
            .map(|(_, keys)| keys)
            .collect();
        Self {
            sequences,
            prefixes: prefixes(config),
            pending: Vec::new(),
            armed: false,
        }
    }

    /// Whether `key` completes the binding. Other keys, including the one
    /// after a prefix that completes nothing, keep their picker meaning.
    pub fn closes(&mut self, key: &KeyEvent) -> bool {
        let pending = std::mem::take(&mut self.pending);
        self.armed = false;
        let Some(chord) = key_chord(key) else {
            return false;
        };
        // Like Herdr's prefix mode, the next key ends the sequence; it does
        // not start another.
        if !pending.is_empty() {
            return pending
                .iter()
                .any(|&s| matches(&chord, &self.sequences[s][1]));
        }
        if self
            .sequences
            .iter()
            .any(|keys| keys.len() == 1 && matches(&chord, &keys[0]))
        {
            return true;
        }
        self.pending = (0..self.sequences.len())
            .filter(|&s| self.sequences[s].len() == 2 && matches(&chord, &self.sequences[s][0]))
            .collect();
        self.armed = self.prefixes.iter().any(|p| matches(&chord, p));
        false
    }

    /// Whether the last key was Herdr's prefix. Like in Herdr, it then does
    /// nothing else, so a prefix such as `ctrl+q` does not close the picker
    /// as `q` would, whether or not the instances binding uses it.
    pub fn armed(&self) -> bool {
        self.armed
    }
}

/// A crossterm key event as Herdr would decode the same bytes (see `legacy`).
fn key_chord(key: &KeyEvent) -> Option<Chord> {
    let mut mods = 0;
    for (flag, bit) in [
        (KeyModifiers::SHIFT, SHIFT),
        (KeyModifiers::CONTROL, CTRL),
        (KeyModifiers::ALT, ALT),
        (KeyModifiers::SUPER, SUPER),
        (KeyModifiers::HYPER, HYPER),
    ] {
        if key.modifiers.contains(flag) {
            mods |= bit;
        }
    }
    let code = match key.code {
        // crossterm reads bytes 0x1c..=0x1f as Ctrl+4..7; Herdr reads them
        // as Ctrl+\ ] ^ _.
        KeyCode::Char(c @ '4'..='7') if mods & CTRL != 0 => {
            ['\\', ']', '^', '_'][c as usize - '4' as usize] as u32
        }
        KeyCode::Char(c) => c as u32,
        KeyCode::Enter => ENTER,
        KeyCode::Tab => TAB,
        KeyCode::BackTab => {
            mods |= SHIFT;
            TAB
        }
        KeyCode::Esc => ESC,
        KeyCode::Backspace => BACKSPACE,
        KeyCode::Left => LEFT,
        KeyCode::Right => RIGHT,
        KeyCode::Up => UP,
        KeyCode::Down => DOWN,
        KeyCode::F(n @ 1..) => F1 + u32::from(n) - 1,
        _ => return None,
    };
    Some(Chord::new(code, mods))
}

/// Opens the picker as the `herdr-floax.instances` action would, closing
/// this popup. It runs in its own OS session: Herdr may end this popup's
/// session as it closes.
pub(crate) fn open_picker() {
    replace_popup(&["--instances-open"], "picker", false);
}

/// Opens the view of the workspace's shell (`preset` empty) or of a preset,
/// as its binding would outside the popup, closing this popup.
pub(crate) fn switch_to(preset: &str) {
    let args: &[&str] = if preset.is_empty() {
        &["--toggle"]
    } else {
        &["--toggle", preset]
    };
    // The toggle can succeed without opening anything, when another one is
    // already running; this popup then stays, so its bindings must too.
    replace_popup(args, "window", true);
}

/// Runs this binary with `args`, which open a popup that replaces this one.
/// `retry`: allow another run once this one ends, even when it succeeded.
fn replace_popup(args: &[&str], what: &str, retry: bool) {
    // Pressing the binding again before the popup appears would start a
    // second open racing this one. Allow another only once this one failed.
    static OPENING: AtomicBool = AtomicBool::new(false);
    if OPENING.swap(true, Ordering::SeqCst) {
        return;
    }
    match spawn_detached(args) {
        Ok(mut child) => {
            std::thread::spawn(move || {
                if !child.wait().is_ok_and(|status| status.success()) || retry {
                    OPENING.store(false, Ordering::SeqCst);
                }
            });
        }
        Err(error) => {
            OPENING.store(false, Ordering::SeqCst);
            instances::notify(&format!("Could not open the Floax {what}: {error}"));
        }
    }
}

/// Runs this binary with `args` in its own OS session, so it survives
/// Herdr closing this popup.
pub(crate) fn spawn_detached(args: &[&str]) -> io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: setsid is async-signal-safe; no allocations or locks after fork.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interceptor(text: &str) -> Interceptor {
        Interceptor::new(triggers(&toml::from_str(text).unwrap()))
    }

    /// The sequences that hide the popup.
    fn config(text: &str) -> Vec<Vec<Chord>> {
        let all = triggers(&toml::from_str(text).unwrap());
        all.into_iter()
            .filter(|(action, _)| *action == Action::Hide)
            .map(|(_, keys)| keys)
            .collect()
    }

    fn toggle(key: &str) -> String {
        format!("[[keys.command]]\nkey = '{key}'\ncommand = 'herdr-floax.toggle'\n")
    }

    /// Whether `input` hides a popup bound to `key` (with the default prefix).
    fn hides(key: &str, input: &[u8]) -> bool {
        interceptor(&toggle(key)).feed(input) == Err(Action::Hide)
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
    fn preset_bindings_toggle_their_own_view() {
        let cfg = format!(
            "{}[[keys.command]]\nkey = 'prefix+g'\ncommand = 'herdr-floax.preset-2'\n\
             [[keys.command]]\nkey = 'prefix+9'\ncommand = 'herdr-floax.preset-9'\n\
             [[keys.command]]\nkey = 'prefix+x'\ncommand = 'herdr-floax.preset-'\n",
            toggle("prefix+f")
        );
        let mut keys = interceptor(&cfg);
        assert_eq!(keys.feed(b"\x02g"), Err(Action::Preset(2)));
        assert_eq!(keys.feed(b"\x02f"), Err(Action::Hide));
        // Not presets: the keys reach the shell.
        assert_eq!(keys.feed(b"\x029"), Ok(b"\x029".to_vec()));
        assert_eq!(keys.feed(b"\x02x"), Ok(b"\x02x".to_vec()));
        assert_eq!(Action::Preset(2).view().as_deref(), Some("2"));
        assert_eq!(Action::Hide.view().as_deref(), Some(""));
        assert_eq!(Action::Picker.view(), None);
        assert_eq!(Action::Fullscreen.view(), None);
    }

    #[test]
    fn instances_binding_closes_the_picker_popup() {
        let press = |code, modifiers| KeyEvent::new(code, modifiers);
        let ctrl = |c| press(KeyCode::Char(c), KeyModifiers::CONTROL);
        let key = |c| press(KeyCode::Char(c), KeyModifiers::NONE);
        let cfg = format!(
            "[keys]\nprefix = ['ctrl+b', 'ctrl+\\']\n{}\
             [[keys.command]]\nkey = 'prefix+i'\ncommand = 'herdr-floax.instances'\n\
             [[keys.command]]\nkey = 'alt+I'\ncommand = 'herdr-floax.instances'\n",
            toggle("prefix+f")
        );
        let mut keys = PickerKeys::new(&toml::from_str(&cfg).unwrap());
        assert!(!keys.closes(&ctrl('b')));
        // The picker ignores a prefix, so ctrl+q or ctrl+j never acts as q or j.
        assert!(keys.armed());
        assert!(keys.closes(&key('i')));
        assert!(!keys.armed());
        // crossterm reports byte 0x1c, Herdr's ctrl+\, as Ctrl+4.
        assert!(!keys.closes(&ctrl('4')));
        assert!(keys.closes(&key('i')));
        // crossterm reports Alt+Shift+i with an uppercase letter.
        assert!(keys.closes(&press(
            KeyCode::Char('I'),
            KeyModifiers::ALT | KeyModifiers::SHIFT
        )));
        // `i` alone, the toggle binding, and a prefix followed by another
        // key do not close it; the key after that prefix starts nothing.
        assert!(!keys.closes(&key('i')));
        assert!(!keys.closes(&ctrl('b')));
        assert!(!keys.closes(&key('f')));
        assert!(!keys.closes(&ctrl('b')));
        assert!(!keys.closes(&key('j')));
        assert!(!keys.armed());
        assert!(!keys.closes(&key('i')));
        // A prefix the instances binding does not use is still a prefix.
        let mut keys = PickerKeys::new(
            &toml::from_str(
                "[keys]\nprefix = 'ctrl+q'\n\
                 [[keys.command]]\nkey = 'alt+i'\ncommand = 'herdr-floax.instances'\n",
            )
            .unwrap(),
        );
        assert!(!keys.closes(&ctrl('q')));
        assert!(keys.armed());
    }

    #[test]
    fn instances_binding_opens_the_picker() {
        let cfg = format!(
            "[keys]\nprefix = ['ctrl+b', 'ctrl+a']\n{}\
             [[keys.command]]\nkey = 'prefix+i'\ncommand = 'herdr-floax.instances'\n\
             [[keys.command]]\nkey = 'prefix+w'\ncommand = 'other-plugin.action'\n\
             [[keys.command]]\nkey = 'prefix+ctrl+f'\ncommand = 'herdr-floax.fullscreen'\n",
            toggle("prefix+f")
        );
        assert_eq!(interceptor(&cfg).feed(b"\x02\x06"), Err(Action::Fullscreen));
        for input in [&b"\x02i"[..], b"\x01i", b"\x1b[98;5u\x1b[105u"] {
            assert_eq!(
                interceptor(&cfg).feed(input),
                Err(Action::Picker),
                "{input:?}"
            );
        }
        assert_eq!(interceptor(&cfg).feed(b"\x02f"), Err(Action::Hide));
        // The host keeps forwarding while the picker opens; the completed
        // binding's prefix must not leak into the next key.
        let mut host = interceptor(&cfg);
        assert_eq!(host.feed(b"\x02"), Ok(Vec::new()));
        assert_eq!(host.feed(b"i"), Err(Action::Picker));
        assert_eq!(host.feed(b"x"), Ok(b"x".to_vec()));
        // Input around the binding in the same read, and a focus report
        // between its keys, still reach the shell, in order.
        assert_eq!(host.feed(b"a\x02\x1b[Iib"), Err(Action::Picker));
        assert_eq!(host.feed(b""), Ok(b"a\x1b[Ib".to_vec()));
        // Other plugins' bindings and unbound prefix keys reach the shell.
        assert_eq!(interceptor(&cfg).feed(b"\x02w"), Ok(b"\x02w".to_vec()));
        assert_eq!(interceptor(&cfg).feed(b"i"), Ok(b"i".to_vec()));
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
        let mut split = interceptor(&toggle("prefix+f"));
        assert_eq!(split.feed(b"ls\x02"), Ok(b"ls".to_vec()));
        assert_eq!(split.feed(b"f"), Err(Action::Hide));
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
            let mut i = interceptor(&format!(
                "[keys]\nprefix = \"{prefix}\"\n{}",
                toggle("prefix+f")
            ));
            assert_eq!(i.feed(&[byte, b'f']), Err(Action::Hide), "{prefix}");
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
            let mut i = interceptor(&toggle("ctrl+g"));
            assert_eq!(i.feed(report), Ok(report.to_vec()), "{what}");
        }
        // A mouse report cut off by a read neither cancels nor completes it.
        let mut i = interceptor(&toggle("prefix+f"));
        assert_eq!(i.feed(b"\x02\x1b[<32;10;"), Ok(Vec::new()));
        assert_eq!(i.feed(b"5Mf"), Err(Action::Hide));
        assert_eq!(i.feed(b""), Ok(b"\x1b[<32;10;5M".to_vec()));
        // Unterminated, ESC ] is Alt+].
        assert!(hides("prefix+alt+]", b"\x02\x1b]"));
    }

    #[test]
    fn pastes_pass_through_verbatim() {
        let mut i = interceptor(&toggle("prefix+f"));
        let paste = b"\x1b[200~echo \x02f \x1b]x \x1b[201~";
        assert_eq!(i.feed(paste), Ok(paste.to_vec()));
        // The end marker can be split across reads.
        assert_eq!(
            i.feed(b"\x1b[200~a\x02f\x1b[20"),
            Ok(b"\x1b[200~a\x02f".to_vec())
        );
        assert_eq!(i.feed(b"1~"), Ok(b"\x1b[201~".to_vec()));
        // After the paste, the trigger works again.
        assert_eq!(i.feed(b"\x02f"), Err(Action::Hide));
    }

    #[test]
    fn other_input_passes_through_unchanged_and_in_order() {
        let mut i = interceptor(&toggle("prefix+f"));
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
            assert_eq!(i.feed(input), Ok(input.to_vec()));
        }
        // A doubled prefix forwards both, like Herdr's literal prefix.
        assert_eq!(i.feed(b"\x02\x02"), Ok(b"\x02\x02".to_vec()));
        assert_eq!(i.feed(b"f"), Ok(b"f".to_vec()));
        assert_eq!(
            i.feed(b"\x02\x1b[98;5:3u"),
            Ok(Vec::new()),
            "release keeps it held"
        );
        assert_eq!(i.feed(b"x"), Ok(b"\x02\x1b[98;5:3ux".to_vec()));
    }
}
