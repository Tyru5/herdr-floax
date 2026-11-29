//! Floax configuration: display mode, size percentages, and the key hint shown
//! in the split-mode bottom border.
//!
//! Precedence: built-in defaults < `floax.conf` in `$HERDR_PLUGIN_CONFIG_DIR`
//! (KEY=VALUE lines) < `HERDR_FLOAX_*` environment variables. The env layer
//! lets the toggle script (or the user) override per-invocation without
//! touching the config file.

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
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: Mode::Auto,
            width_pct: None,
            height_pct: None,
            key_hint: "prefix+f".into(),
            backdrop: None,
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

    /// Resolve config from the plugin config dir and the process environment.
    pub fn load() -> Self {
        let mut cfg = Self::default();
        if let Ok(dir) = std::env::var("HERDR_PLUGIN_CONFIG_DIR") {
            if let Ok(text) = std::fs::read_to_string(format!("{dir}/floax.conf")) {
                cfg.apply_conf(&text);
            }
        }
        cfg.apply_env(|k| std::env::var(k).ok());
        cfg
    }

    /// Apply `KEY=VALUE` lines (`#` comments and blank lines ignored).
    pub fn apply_conf(&mut self, text: &str) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                self.set(k.trim(), v.trim());
            }
        }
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
            _ => {}
        }
    }
}

fn clamp_pct(n: u16) -> u16 {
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
    fn backdrop_env_override() {
        let mut c = Config::default();
        c.apply_env(|k| (k == "HERDR_FLOAX_BACKDROP").then(|| "#334455".to_string()));
        assert_eq!(c.backdrop, Some((0x33, 0x44, 0x55)));
    }
}
