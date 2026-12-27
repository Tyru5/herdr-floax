//! Floax configuration: display mode, size percentages, the key hint shown
//! in the split-mode bottom border, finish notifications, and whether a
//! reopened shell follows the focused pane's directory.
//!
//! Precedence: built-in defaults < `floax.conf` in `$HERDR_PLUGIN_CONFIG_DIR`
//! (KEY=VALUE lines) < the size and fullscreen state saved by the view
//! (`view.json` in `$HERDR_PLUGIN_STATE_DIR`) < `HERDR_FLOAX_*` environment
//! variables. The env layer lets the toggle script (or the user) override
//! per-invocation without touching the config file.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// How the floating shell is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// `Popup` when the running Herdr supports popups (0.7.4+), else `Split`.
    Auto,
    /// Herdr's native session-modal popup, over the live workspace.
    Popup,
    /// A zoomed split pane that draws its own box over a solid backdrop.
    Split,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub mode: Mode,
    /// Box width as a percentage, clamped to 20..=100. `None` uses the
    /// mode's default (see `size`).
    pub width_pct: Option<u16>,
    /// Box height as a percentage, clamped to 20..=100.
    pub height_pct: Option<u16>,
    /// The toggle key shown in the bottom-border hint (display only).
    pub key_hint: String,
    /// Optional backdrop fill override. `None` uses the terminal's default
    /// background color.
    pub backdrop: Option<(u8, u8, u8)>,
    /// The view fills the whole workspace (split) or the whole terminal area
    /// (popup). Saved by the view's fullscreen button and binding.
    pub fullscreen: bool,
    /// Reopening a running shell with the toggle moves it to the focused
    /// pane's directory, when it is waiting at its prompt.
    pub follow_cwd: bool,
    /// Show a Herdr toast when a command finishes in a shell nobody is
    /// looking at.
    pub notify: bool,
    /// Only commands that ran at least this many seconds notify.
    pub notify_after: u64,
    /// `preset_1` to `preset_4`: the command each preset's window runs.
    /// Empty when unset.
    pub presets: [String; PRESETS],
}

/// How many presets there are: one `herdr-floax.preset-N` action each.
pub const PRESETS: usize = 4;

/// The preset a name such as `2` refers to, as an index into `presets`.
fn preset_index(name: &str) -> Option<usize> {
    let n: usize = name.parse().ok()?;
    (name.len() == 1 && (1..=PRESETS).contains(&n)).then(|| n - 1)
}

/// Whether `name` names a preset (`1` to `4`).
pub fn is_preset(name: &str) -> bool {
    preset_index(name).is_some()
}

/// What the view's resize and fullscreen controls save, so the next open
/// keeps them. Popup mode needs it to reopen at the new size.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Saved {
    #[serde(default)]
    pub width_pct: Option<u16>,
    #[serde(default)]
    pub height_pct: Option<u16>,
    #[serde(default)]
    pub fullscreen: bool,
}

impl Saved {
    /// `view.json` in the plugin state dir, when Herdr provides one.
    pub fn path() -> Option<PathBuf> {
        let dir = std::env::var_os("HERDR_PLUGIN_STATE_DIR")?;
        Some(PathBuf::from(dir).join("view.json"))
    }

    /// The saved state; default when none was saved or it is unreadable.
    pub fn load_from(path: Option<&Path>) -> Self {
        path.and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn load() -> Self {
        Self::load_from(Self::path().as_deref())
    }

    /// Replaces the saved state at `path` atomically.
    pub fn store(&self, path: &Path) -> std::io::Result<()> {
        let dir = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        std::io::Write::write_all(&mut file, serde_json::to_string(self)?.as_bytes())?;
        file.persist(path).map_err(|e| e.error)?;
        Ok(())
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: Mode::Auto,
            width_pct: None,
            height_pct: None,
            key_hint: "prefix+f".into(),
            backdrop: None,
            fullscreen: false,
            follow_cwd: false,
            notify: true,
            notify_after: 10,
            presets: Default::default(),
        }
    }
}

impl Config {
    /// Box size as (width, height) percentages. A popup floats over the live
    /// workspace, so it leaves room around it. The split view's backdrop is
    /// dead space (see README "Limitations"), so it keeps just enough inset
    /// to read as a floating box.
    pub fn size(&self, popup: bool) -> (u16, u16) {
        let (w, h) = if popup { (80, 80) } else { (98, 96) };
        (self.width_pct.unwrap_or(w), self.height_pct.unwrap_or(h))
    }

    /// The size the view opens at: the whole area when fullscreen.
    pub fn shown_size(&self, popup: bool) -> (u16, u16) {
        if self.fullscreen {
            (100, 100)
        } else {
            self.size(popup)
        }
    }

    /// The command preset `name` runs, when it is set.
    pub fn preset(&self, name: &str) -> Option<&str> {
        let command = self.presets[preset_index(name)?].as_str();
        (!command.is_empty()).then_some(command)
    }

    /// Resolve config from the plugin config dir and the process environment.
    pub fn load() -> Self {
        Self::load_with(&Saved::load())
    }

    /// As `load`, with `saved` in place of the saved view state. The default
    /// `Saved` gives the size to go back to when the saved one is reset.
    pub fn load_with(saved: &Saved) -> Self {
        let mut cfg = Self::default();
        if let Ok(dir) = std::env::var("HERDR_PLUGIN_CONFIG_DIR") {
            if let Ok(text) = std::fs::read_to_string(format!("{dir}/floax.conf")) {
                cfg.apply_conf(&text);
            }
        }
        cfg.apply_saved(saved);
        cfg.apply_env(|k| std::env::var(k).ok());
        cfg
    }

    /// Apply `KEY=VALUE` lines (`#` comments and blank lines ignored). A
    /// value ends at a ` # ` comment, except a preset's: its command is the
    /// rest of the line.
    pub fn apply_conf(&mut self, text: &str) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let (k, v) = (k.trim(), v.trim());
                let v = if k.starts_with("preset_") {
                    v
                } else {
                    strip_comment(v)
                };
                self.set(k, v);
            }
        }
    }

    /// Apply the view's saved size and fullscreen state.
    pub fn apply_saved(&mut self, saved: &Saved) {
        if let Some(w) = saved.width_pct {
            self.width_pct = Some(clamp_pct(w));
        }
        if let Some(h) = saved.height_pct {
            self.height_pct = Some(clamp_pct(h));
        }
        self.fullscreen = saved.fullscreen;
    }

    /// Apply `HERDR_FLOAX_*` overrides from an env lookup (injected for tests).
    pub fn apply_env(&mut self, get: impl Fn(&str) -> Option<String>) {
        if let Some(v) = get("HERDR_FLOAX_MODE") {
            self.set("mode", &v);
        }
        if let Some(v) = get("HERDR_FLOAX_WIDTH_PCT") {
            self.set("width_pct", &v);
        }
        if let Some(v) = get("HERDR_FLOAX_HEIGHT_PCT") {
            self.set("height_pct", &v);
        }
        if let Some(v) = get("HERDR_FLOAX_KEY_HINT") {
            self.set("key_hint", &v);
        }
        if let Some(v) = get("HERDR_FLOAX_BACKDROP") {
            self.set("backdrop", &v);
        }
        if let Some(v) = get("HERDR_FLOAX_FOLLOW_CWD") {
            self.set("follow_cwd", &v);
        }
        if let Some(v) = get("HERDR_FLOAX_NOTIFY") {
            self.set("notify", &v);
        }
        if let Some(v) = get("HERDR_FLOAX_NOTIFY_AFTER") {
            self.set("notify_after", &v);
        }
        for n in 1..=PRESETS {
            if let Some(v) = get(&format!("HERDR_FLOAX_PRESET_{n}")) {
                self.set(&format!("preset_{n}"), v.trim());
            }
        }
    }

    fn set(&mut self, key: &str, val: &str) {
        match key {
            "mode" => match val {
                "auto" => self.mode = Mode::Auto,
                "popup" => self.mode = Mode::Popup,
                "split" => self.mode = Mode::Split,
                _ => {}
            },
            "width_pct" => {
                if let Ok(n) = val.parse::<u16>() {
                    self.width_pct = Some(clamp_pct(n));
                }
            }
            "height_pct" => {
                if let Ok(n) = val.parse::<u16>() {
                    self.height_pct = Some(clamp_pct(n));
                }
            }
            "key_hint" => {
                if !val.is_empty() {
                    self.key_hint = val.to_string();
                }
            }
            "backdrop" => {
                if let Some(rgb) = parse_hex_color(val) {
                    self.backdrop = Some(rgb);
                }
            }
            "follow_cwd" => {
                if let Some(on) = parse_switch(val) {
                    self.follow_cwd = on;
                }
            }
            "notify" => {
                if let Some(on) = parse_switch(val) {
                    self.notify = on;
                }
            }
            "notify_after" => {
                if let Ok(seconds) = val.parse::<u64>() {
                    self.notify_after = seconds.max(1);
                }
            }
            _ => {
                if let Some(index) = key.strip_prefix("preset_").and_then(preset_index) {
                    self.presets[index] = val.to_string();
                }
            }
        }
    }
}

/// `value` without a trailing comment: a `#` after whitespace and followed
/// by whitespace or the end of the line. `#102030` is a value, not a comment.
fn strip_comment(value: &str) -> &str {
    let bytes = value.as_bytes();
    let comment = (1..bytes.len()).find(|&i| {
        bytes[i] == b'#'
            && bytes[i - 1].is_ascii_whitespace()
            && bytes.get(i + 1).is_none_or(u8::is_ascii_whitespace)
    });
    comment.map_or(value, |i| value[..i].trim_end())
}

/// `on`/`off` and the usual synonyms; `None` for anything else.
fn parse_switch(val: &str) -> Option<bool> {
    match val.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Some(true),
        "off" | "false" | "no" | "0" => Some(false),
        _ => None,
    }
}

pub fn clamp_pct(n: u16) -> u16 {
    n.clamp(20, 100)
}

/// Parse `#rrggbb` (leading `#` optional) into an RGB triple.
fn parse_hex_color(s: &str) -> Option<(u8, u8, u8)> {
    let hex = s.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some((
        u8::from_str_radix(&hex[0..2], 16).ok()?,
        u8::from_str_radix(&hex[2..4], 16).ok()?,
        u8::from_str_radix(&hex[4..6], 16).ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_depend_on_mode_until_configured() {
        let mut c = Config::default();
        assert_eq!(c.mode, Mode::Auto);
        assert_eq!((c.size(false), c.size(true)), ((98, 96), (80, 80)));
        c.apply_conf("height_pct = 50\n");
        assert_eq!((c.size(false), c.size(true)), ((98, 50), (80, 50)));
    }

    #[test]
    fn saved_size_overrides_conf_but_not_env() {
        let mut c = Config::default();
        c.apply_conf("width_pct = 60\nheight_pct = 50\n");
        c.apply_saved(&Saved {
            width_pct: Some(70),
            height_pct: None,
            fullscreen: true,
        });
        assert_eq!(c.size(true), (70, 50));
        assert_eq!(c.shown_size(true), (100, 100));
        c.apply_env(|k| (k == "HERDR_FLOAX_WIDTH_PCT").then(|| "90".to_string()));
        assert_eq!(c.size(true), (90, 50));
    }

    #[test]
    fn mode_parses_and_env_overrides() {
        let mut c = Config::default();
        c.apply_conf("mode = split\nmode = sideways\n");
        assert_eq!(c.mode, Mode::Split);
        c.apply_env(|k| (k == "HERDR_FLOAX_MODE").then(|| "popup".to_string()));
        assert_eq!(c.mode, Mode::Popup);
    }

    #[test]
    fn conf_lines_parse_with_comments_and_junk() {
        let mut c = Config::default();
        c.apply_conf("# floax\nwidth_pct = 60\n\nheight_pct=45\nnot a kv line\nunknown=1\n");
        assert_eq!((c.width_pct, c.height_pct), (Some(60), Some(45)));
    }

    #[test]
    fn pct_clamped_and_bad_values_ignored() {
        let mut c = Config::default();
        c.apply_conf("width_pct=5\nheight_pct=999\n");
        assert_eq!((c.width_pct, c.height_pct), (Some(20), Some(100)));
        c.apply_conf("width_pct=banana\n");
        assert_eq!(c.width_pct, Some(20)); // unchanged by unparsable value
    }

    #[test]
    fn env_overrides_conf() {
        let mut c = Config::default();
        c.apply_conf("width_pct=60\n");
        c.apply_env(|k| (k == "HERDR_FLOAX_WIDTH_PCT").then(|| "90".to_string()));
        assert_eq!(c.width_pct, Some(90));
    }

    #[test]
    fn key_hint_set_and_empty_ignored() {
        let mut c = Config::default();
        c.apply_conf("key_hint=prefix+g\nkey_hint=\n");
        assert_eq!(c.key_hint, "prefix+g");
    }

    #[test]
    fn backdrop_defaults_to_terminal_background() {
        assert_eq!(Config::default().backdrop, None);
    }

    #[test]
    fn backdrop_parses_hex_with_and_without_hash() {
        let mut c = Config::default();
        c.apply_conf("backdrop = #102030\n");
        assert_eq!(c.backdrop, Some((0x10, 0x20, 0x30)));
        c.apply_conf("backdrop = A1B2C3\n");
        assert_eq!(c.backdrop, Some((0xa1, 0xb2, 0xc3)));
    }

    #[test]
    fn backdrop_bad_values_ignored() {
        let mut c = Config::default();
        for bad in ["#12345", "#1234567", "not-a-color", "#zzzzzz", ""] {
            c.apply_conf(&format!("backdrop={bad}\n"));
            assert_eq!(c.backdrop, None, "should ignore {bad:?}");
        }
    }

    #[test]
    fn switches_and_notify_delay_parse_and_ignore_junk() {
        let mut c = Config::default();
        assert_eq!((c.follow_cwd, c.notify, c.notify_after), (false, true, 10));
        c.apply_conf("follow_cwd = on\nnotify = no\nnotify_after = 0\n");
        assert_eq!((c.follow_cwd, c.notify, c.notify_after), (true, false, 1));
        c.apply_conf("follow_cwd = maybe\nnotify = \nnotify_after = soon\n");
        assert_eq!((c.follow_cwd, c.notify, c.notify_after), (true, false, 1));
        c.apply_env(|k| match k {
            "HERDR_FLOAX_FOLLOW_CWD" => Some("false".into()),
            "HERDR_FLOAX_NOTIFY" => Some("TRUE".into()),
            "HERDR_FLOAX_NOTIFY_AFTER" => Some("45".into()),
            _ => None,
        });
        assert_eq!((c.follow_cwd, c.notify, c.notify_after), (false, true, 45));
    }

    #[test]
    fn presets_keep_their_whole_line_and_other_values_drop_comments() {
        let mut c = Config::default();
        c.apply_conf(
            "mode = split   # the old way\nbackdrop = #102030 # navy\nkey_hint = prefix+g #\n\
             preset_1 = lazygit\npreset_2 = FOO=1 git log --format='%h # %s'\n\
             preset_5 = too many\npreset_x = nope\npreset_10 = nope\n",
        );
        assert_eq!(c.mode, Mode::Split);
        assert_eq!(c.backdrop, Some((0x10, 0x20, 0x30)));
        assert_eq!(c.key_hint, "prefix+g");
        assert_eq!(c.preset("1"), Some("lazygit"));
        assert_eq!(c.preset("2"), Some("FOO=1 git log --format='%h # %s'"));
        for unset in ["3", "4", "5", "0", "x", "", "10", "01"] {
            assert_eq!(c.preset(unset), None, "{unset:?}");
        }
        assert!(is_preset("4") && !is_preset("5") && !is_preset(""));
        // Unset again, and set from the environment.
        c.apply_conf("preset_1 =\n");
        assert_eq!(c.preset("1"), None);
        c.apply_env(|k| (k == "HERDR_FLOAX_PRESET_3").then(|| " btop ".to_string()));
        assert_eq!(c.preset("3"), Some("btop"));
    }

    #[test]
    fn backdrop_env_override() {
        let mut c = Config::default();
        c.apply_env(|k| (k == "HERDR_FLOAX_BACKDROP").then(|| "#334455".to_string()));
        assert_eq!(c.backdrop, Some((0x33, 0x44, 0x55)));
    }
}
