//! User settings, read once at startup from `~/.config/mterm/config` (or `$XDG_CONFIG_HOME/mterm/config`).
//!
//! The format is one `key = value` per line; `#` starts a comment. Colors are `#rrggbb`.
//! Unknown keys and bad values are reported on stderr and skipped, so a typo never stops the
//! terminal from starting.
use std::path::PathBuf;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CursorShape { Block, Bar, Underline }

/// When to ask before closing a window or quitting.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Confirm { Always, Running, Never }

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// Font family; None = the system monospaced font.
    pub font: Option<String>,
    pub font_size: f64,
    /// Extra line spacing in points, split above and below each row.
    pub line_gap: f64,
    /// Window padding in points.
    pub padding_x: f64,
    pub padding_y: f64,
    /// Lines of scrollback kept per window or tab.
    pub scrollback: usize,
    /// Treat Option as Meta (sends ESC-prefixed keys), as emacs and readline expect.
    pub option_as_meta: bool,
    pub foreground: u32,
    pub background: u32,
    pub selection_bg: u32,
    pub selection_fg: u32,
    /// Color of bold text that uses the default foreground.
    pub bold_color: u32,
    /// ANSI colors 0-15.
    pub ansi: [u32; 16],
    /// Closing a window or tab (Cmd+W, the red button): `Running` asks only if a program other
    /// than the idle shell is running in it.
    pub confirm_close: Confirm,
    /// Quitting (Cmd+Q): `Running` asks only if any window has such a program.
    pub confirm_quit: Confirm,
    pub cursor_style: CursorShape,
    pub cursor_blink: bool,
    /// None = the block cursor swaps the cell's colors and bar/underline use the foreground.
    pub cursor_color: Option<u32>,
    /// Text color under a block cursor; None = the cell's own background.
    pub cursor_text: Option<u32>,
}

pub const DEFAULT_ANSI: [u32; 16] = [
    0x14191e, 0xb43c2a, 0x00c200, 0xc7c400, 0x2744c7, 0xc040be, 0x00c5c7, 0xc7c7c7,
    0x686868, 0xdd7975, 0x58e790, 0xece100, 0xa7abf2, 0xe17ee1, 0x60fdff, 0xffffff,
];

impl Default for Config {
    fn default() -> Config {
        Config {
            font: Some("Monaco".into()),
            font_size: 12.0,
            line_gap: 0.0,
            padding_x: 5.0,
            padding_y: 4.0,
            scrollback: 5000,
            option_as_meta: true,
            foreground: 0xdcdcdc,
            background: 0x15191f,
            selection_bg: 0xb3d7ff,
            selection_fg: 0x000000,
            bold_color: 0xffffff,
            ansi: DEFAULT_ANSI,
            confirm_close: Confirm::Running,
            confirm_quit: Confirm::Always,
            cursor_style: CursorShape::Block,
            cursor_blink: false,
            cursor_color: None,
            cursor_text: None,
        }
    }
}

fn color(v: &str) -> Result<u32, String> {
    let h = v.strip_prefix('#').unwrap_or(v);
    if h.len() == 6 && h.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(u32::from_str_radix(h, 16).unwrap())
    } else {
        Err(format!("expected a color like #rrggbb, got {v:?}"))
    }
}

fn confirm(v: &str) -> Result<Confirm, String> {
    match v.to_ascii_lowercase().as_str() {
        "always" => Ok(Confirm::Always),
        "running" => Ok(Confirm::Running),
        "never" => Ok(Confirm::Never),
        _ => Err(format!("expected always, running or never, got {v:?}")),
    }
}

fn number(v: &str, lo: f64, hi: f64) -> Result<f64, String> {
    match v.parse::<f64>() {
        Ok(n) if n.is_finite() && n >= lo && n <= hi => Ok(n),
        _ => Err(format!("expected a number from {lo} to {hi}, got {v:?}")),
    }
}

fn boolean(v: &str) -> Result<bool, String> {
    match v.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" => Ok(false),
        _ => Err(format!("expected true or false, got {v:?}")),
    }
}

impl Config {
    /// Parse config text. Returns the settings plus one message per problem line.
    pub fn parse(text: &str) -> (Config, Vec<String>) {
        let mut c = Config::default();
        let mut warnings = Vec::new();
        for (n, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') { continue; }
            let Some((k, v)) = line.split_once('=') else {
                warnings.push(format!("line {}: expected key = value", n + 1));
                continue;
            };
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().trim_matches('"').trim());
            if let Err(e) = c.set(&k, v) { warnings.push(format!("line {}: {k}: {e}", n + 1)); }
        }
        (c, warnings)
    }

    fn set(&mut self, key: &str, v: &str) -> Result<(), String> {
        match key {
            "font" => self.font = if v.is_empty() || v.eq_ignore_ascii_case("system") { None } else { Some(v.to_string()) },
            "font_size" => self.font_size = number(v, 4.0, 200.0)?,
            "line_gap" => self.line_gap = number(v, 0.0, 40.0)?,
            "padding_x" => self.padding_x = number(v, 0.0, 200.0)?,
            "padding_y" => self.padding_y = number(v, 0.0, 200.0)?,
            "scrollback" => self.scrollback = number(v, 0.0, 1_000_000.0)? as usize,
            "option_as_meta" => self.option_as_meta = boolean(v)?,
            "foreground" => self.foreground = color(v)?,
            "background" => self.background = color(v)?,
            "selection_background" => self.selection_bg = color(v)?,
            "selection_foreground" => self.selection_fg = color(v)?,
            "bold_color" => self.bold_color = color(v)?,
            "cursor_style" => self.cursor_style = match v.to_ascii_lowercase().as_str() {
                "block" => CursorShape::Block,
                "bar" | "beam" | "vertical" => CursorShape::Bar,
                "underline" => CursorShape::Underline,
                _ => return Err(format!("expected block, bar or underline, got {v:?}")),
            },
            "confirm_close" => self.confirm_close = confirm(v)?,
            "confirm_quit" => self.confirm_quit = confirm(v)?,
            "cursor_blink" => self.cursor_blink = boolean(v)?,
            "cursor_color" => self.cursor_color = if v.eq_ignore_ascii_case("default") { None } else { Some(color(v)?) },
            "cursor_text" => self.cursor_text = if v.eq_ignore_ascii_case("default") { None } else { Some(color(v)?) },
            _ => {
                let i = key.strip_prefix("color").and_then(|n| n.parse::<usize>().ok()).filter(|&i| i < 16);
                match i {
                    Some(i) => self.ansi[i] = color(v)?,
                    None => return Err("unknown setting".into()),
                }
            }
        }
        Ok(())
    }

    /// A commented-out copy of every setting with its default, written by "Open Config File".
    pub fn template() -> String {
        let d = Config::default();
        let mut s = String::from(
            "# mTerm settings. Remove the leading # from a line to change it, then restart mTerm.\n\
             # Colors are #rrggbb. Lines that are wrong are reported on stderr and ignored.\n\n");
        let mut kv = |k: &str, v: String| s.push_str(&format!("# {k} = {v}\n"));
        kv("font", d.font.clone().unwrap_or_else(|| "system".into()));
        kv("font_size", d.font_size.to_string());
        kv("line_gap", d.line_gap.to_string());
        kv("padding_x", d.padding_x.to_string());
        kv("padding_y", d.padding_y.to_string());
        kv("scrollback", d.scrollback.to_string());
        kv("option_as_meta", d.option_as_meta.to_string());
        kv("foreground", format!("#{:06x}", d.foreground));
        kv("background", format!("#{:06x}", d.background));
        kv("selection_background", format!("#{:06x}", d.selection_bg));
        kv("selection_foreground", format!("#{:06x}", d.selection_fg));
        kv("bold_color", format!("#{:06x}", d.bold_color));
        kv("confirm_close", "running".into());
        kv("confirm_quit", "always".into());
        kv("cursor_style", "block".into());
        kv("cursor_blink", d.cursor_blink.to_string());
        kv("cursor_color", "default".into());
        kv("cursor_text", "default".into());
        for (i, c) in d.ansi.iter().enumerate() { kv(&format!("color{i}"), format!("#{c:06x}")); }
        s
    }
}

pub fn path() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(x) => PathBuf::from(x),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
    };
    Some(base.join("mterm").join("config"))
}

/// The settings for this run, loaded on first use.
pub fn get() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let Some(p) = path() else { return Config::default() };
        let Ok(text) = std::fs::read_to_string(&p) else { return Config::default() };
        let (c, warnings) = Config::parse(&text);
        for w in warnings { eprintln!("mterm: {}: {w}", p.display()); }
        c
    })
}

/// Create the config file with a commented template if it doesn't exist yet; returns its path.
pub fn ensure_file() -> Option<PathBuf> {
    let p = path()?;
    if !p.exists() {
        std::fs::create_dir_all(p.parent()?).ok()?;
        std::fs::write(&p, Config::template()).ok()?;
    }
    Some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_commented_template_give_defaults() {
        assert_eq!(Config::parse("").0, Config::default());
        let (c, w) = Config::parse(&Config::template());
        assert_eq!(c, Config::default());
        assert!(w.is_empty());
    }

    #[test]
    fn uncommented_template_round_trips() {
        let text: String = Config::template().lines()
            .map(|l| l.strip_prefix("# ").filter(|r| r.contains(" = ")).unwrap_or(l).to_string() + "\n")
            .collect();
        let (c, w) = Config::parse(&text);
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(c, Config::default());
    }

    #[test]
    fn parses_values() {
        let (c, w) = Config::parse("font = \"JetBrains Mono\"\nfont_size=13.5\nOption_As_Meta = off\n\
            background = #000000\ncolor1 = ff0000  \nscrollback = 100\nfont2 = x\ncolor16 = #fff\nfont_size = 2");
        assert_eq!(c.font.as_deref(), Some("JetBrains Mono"));
        assert_eq!(c.font_size, 13.5);
        assert!(!c.option_as_meta);
        assert_eq!(c.background, 0);
        assert_eq!(c.ansi[1], 0xff0000);
        assert_eq!(c.scrollback, 100);
        // Bad lines are reported, and the setting keeps its default.
        assert_eq!(w.len(), 3, "{w:?}");
        assert_eq!(Config::parse("font = system").0.font, None);
        let (c, w) = Config::parse("cursor_style = Bar\ncursor_blink = yes\ncursor_color = #ff8800\ncursor_text = default");
        assert!(w.is_empty(), "{w:?}");
        assert_eq!((c.cursor_style, c.cursor_blink, c.cursor_color, c.cursor_text),
            (CursorShape::Bar, true, Some(0xff8800), None));
        assert_eq!(Config::parse("cursor_style = star").1.len(), 1);
        let (c, w) = Config::parse("confirm_close = Never\nconfirm_quit = running\nconfirm_close = maybe");
        assert_eq!((c.confirm_close, c.confirm_quit), (Confirm::Never, Confirm::Running));
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn missing_equals_is_a_warning() {
        let (c, w) = Config::parse("just words\n# note\n");
        assert_eq!(c, Config::default());
        assert_eq!(w.len(), 1);
    }
}
