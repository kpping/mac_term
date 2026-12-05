//! User settings, read once at startup from `~/.config/mterm/config` (or `$XDG_CONFIG_HOME/mterm/config`).
//!
//! The format is one `key = value` per line; `#` starts a comment. Colors are `#rrggbb`.
//! Unknown keys and bad values are reported on stderr and skipped, so a typo never stops the
//! terminal from starting.
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CursorShape { Block, Bar, Underline }

/// What Option+Left/Right send (spec §3.3): `Word` = ESC b / ESC f, `Xterm` = CSI 1;3 D / C.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionArrows { Word, Xterm }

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
    // --- tmux first-class support (spec §3.6.6) ---
    /// `TERM` for the child (non-empty ASCII 0x21..=0x7e).
    pub term: String,
    pub option_arrows: OptionArrows,
    /// Always send Ctrl+Tab to the PTY instead of letting AppKit cycle tabs.
    pub ctrl_tab_to_terminal: bool,
    /// Unfocused desktop notifications (OSC 9 / OSC 777).
    pub notifications: bool,
    /// `[profile.<name>]` sections in declaration order (`.workflow/spec.md` §2.3).
    pub profiles: Vec<Profile>,
}

/// One `[profile.<name>]` section (`.workflow/spec.md` §2.3). `None` = inherit the global `Config`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Profile {
    pub name: String,
    /// Normalized absolute directory prefixes for auto-matching. Repeated `match_cwd` lines append.
    pub match_cwd: Vec<PathBuf>,
    /// Optional starting working directory when opened via "New Window/Tab with Profile" or `--profile`.
    pub cwd: Option<PathBuf>,
    /// Subtle top-right watermark text. Control chars stripped, truncated to 64 bytes on a UTF-8 boundary.
    pub badge: Option<String>,
    /// Optional `#rrggbb` color for badge text (`None` = resolved foreground).
    pub badge_color: Option<u32>,
    /// Optional `#rrggbb` accent color for the tab bar pill + top window strip (`None` = none).
    pub tab_color: Option<u32>,
    pub foreground: Option<u32>,
    pub background: Option<u32>,
    pub selection_bg: Option<u32>,
    pub selection_fg: Option<u32>,
    pub bold_color: Option<u32>,
    pub ansi: [Option<u32>; 16],
    pub cursor_style: Option<CursorShape>,
    pub cursor_blink: Option<bool>,
    /// Outer `Option` = specified in the profile; inner `Option` = `Some(rgb)` vs `None` (`default`).
    pub cursor_color: Option<Option<u32>>,
    pub cursor_text: Option<Option<u32>>,
    pub font_size: Option<f64>,
}

/// The resolved per-window look: a profile layered over the global `Config` (`.workflow/spec.md` §2.4).
#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    pub profile_name: Option<String>,
    pub foreground: u32,
    pub background: u32,
    pub selection_bg: u32,
    pub selection_fg: u32,
    pub bold_color: u32,
    pub ansi: [u32; 16],
    pub cursor_style: CursorShape,
    pub cursor_blink: bool,
    pub cursor_color: Option<u32>,
    pub cursor_text: Option<u32>,
    /// None when unset, empty, or whitespace-only.
    pub badge: Option<String>,
    pub badge_color: Option<u32>,
    pub tab_color: Option<u32>,
    pub font_size: f64,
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
            term: "xterm-256color".into(),
            option_arrows: OptionArrows::Word,
            ctrl_tab_to_terminal: false,
            notifications: true,
            profiles: Vec::new(),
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

/// `TERM`: non-empty, printable ASCII without whitespace (`0x21..=0x7e`).
fn term_name(v: &str) -> Result<String, String> {
    if !v.is_empty() && v.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        Ok(v.to_string())
    } else {
        Err(format!("expected a terminal name of printable ASCII without spaces, got {v:?}"))
    }
}

fn option_arrows(v: &str) -> Result<OptionArrows, String> {
    match v.to_ascii_lowercase().as_str() {
        "word" => Ok(OptionArrows::Word),
        "xterm" => Ok(OptionArrows::Xterm),
        _ => Err(format!("expected word or xterm, got {v:?}")),
    }
}

fn boolean(v: &str) -> Result<bool, String> {
    match v.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" => Ok(false),
        _ => Err(format!("expected true or false, got {v:?}")),
    }
}

/// Lexical path cleanup (no filesystem I/O): drops `.`, resolves `..` (never above `/`), collapses `//`.
pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    let mut rooted = false;
    for c in path.components() {
        match c {
            Component::RootDir => rooted = true,
            Component::Normal(n) => parts.push(n),
            Component::ParentDir => { parts.pop(); }
            Component::CurDir | Component::Prefix(_) => {}
        }
    }
    let mut out = PathBuf::new();
    if rooted { out.push("/"); }
    for p in parts { out.push(p); }
    out
}

/// `~` / `~/rest` expansion against `home`, must be absolute, then `normalize_lexical`.
pub(crate) fn normalize_path(raw: &str, home: Option<&Path>) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() { return None; }
    let expanded = if raw == "~" {
        home?.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home?.join(rest.trim_start_matches('/'))
    } else if raw.starts_with('~') {
        return None;
    } else {
        PathBuf::from(raw)
    };
    if !expanded.is_absolute() { return None; }
    Some(normalize_lexical(&expanded))
}

/// Keys that only make sense once for the whole terminal, so they are rejected inside a profile.
const GLOBAL_ONLY_KEYS: [&str; 12] = [
    "font", "line_gap", "padding_x", "padding_y", "scrollback", "option_as_meta", "confirm_close",
    "confirm_quit", "term", "option_arrows", "ctrl_tab_to_terminal", "notifications",
];

/// Keys that only make sense inside a `[profile.<name>]` section.
const PROFILE_ONLY_KEYS: [&str; 5] = ["match_cwd", "cwd", "badge", "badge_color", "tab_color"];

const PROFILE_NAME_MAX: usize = 64;

fn cursor_shape(v: &str) -> Result<CursorShape, String> {
    match v.to_ascii_lowercase().as_str() {
        "block" => Ok(CursorShape::Block),
        "bar" | "beam" | "vertical" => Ok(CursorShape::Bar),
        "underline" => Ok(CursorShape::Underline),
        _ => Err(format!("expected block, bar or underline, got {v:?}")),
    }
}

/// `#rrggbb` -> `Some(rgb)`; `default` / `none` -> `None`.
fn color_or_none(v: &str) -> Result<Option<u32>, String> {
    if v.eq_ignore_ascii_case("default") || v.eq_ignore_ascii_case("none") { Ok(None) } else { color(v).map(Some) }
}

/// Control characters dropped, then cut at 64 bytes on a char boundary (same rule as `Term`'s `clean_text`).
fn clean_badge(v: &str) -> String {
    let mut out = String::new();
    for c in v.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > 64 { break; }
        out.push(c);
    }
    out
}

/// The profile name of a `[profile.<name>]` section line, or `None` if the line is not a valid header.
fn profile_header_name(line: &str) -> Option<&str> {
    let inner = line.strip_prefix('[')?.strip_suffix(']')?.trim_matches(|c: char| c.is_ascii_whitespace());
    if !inner.get(..8)?.eq_ignore_ascii_case("profile.") { return None; }
    let name = inner[8..].trim_matches(|c: char| c.is_ascii_whitespace());
    let ok = !name.is_empty()
        && name.len() <= PROFILE_NAME_MAX
        && !name.chars().any(|c| c.is_control() || c == '[' || c == ']')
        && !name.eq_ignore_ascii_case("default")
        && !name.eq_ignore_ascii_case("auto");
    ok.then_some(name)
}

impl Profile {
    fn set(&mut self, key: &str, v: &str, home: Option<&Path>) -> Result<(), String> {
        const BAD_PATH: &str = "expected an absolute path or ~/...";
        match key {
            "match_cwd" => self.match_cwd.push(normalize_path(v, home).ok_or(BAD_PATH)?),
            "cwd" => self.cwd = Some(normalize_path(v, home).ok_or(BAD_PATH)?),
            "badge" => self.badge = Some(clean_badge(v)),
            "badge_color" => self.badge_color = color_or_none(v)?,
            "tab_color" => self.tab_color = color_or_none(v)?,
            "foreground" => self.foreground = Some(color(v)?),
            "background" => self.background = Some(color(v)?),
            "selection_background" => self.selection_bg = Some(color(v)?),
            "selection_foreground" => self.selection_fg = Some(color(v)?),
            "bold_color" => self.bold_color = Some(color(v)?),
            "cursor_style" => self.cursor_style = Some(cursor_shape(v)?),
            "cursor_blink" => self.cursor_blink = Some(boolean(v)?),
            "cursor_color" => self.cursor_color = Some(if v.eq_ignore_ascii_case("default") { None } else { Some(color(v)?) }),
            "cursor_text" => self.cursor_text = Some(if v.eq_ignore_ascii_case("default") { None } else { Some(color(v)?) }),
            "font_size" => self.font_size = Some(number(v, 4.0, 200.0)?),
            _ => {
                let i = key.strip_prefix("color").and_then(|n| n.parse::<usize>().ok()).filter(|&i| i < 16);
                match i {
                    Some(i) => self.ansi[i] = Some(color(v)?),
                    None => return Err("unknown setting".into()),
                }
            }
        }
        Ok(())
    }
}

impl Config {
    /// Pure, zero-FS-I/O parser with `[profile.<name>]` sections (`.workflow/spec.md` §2.2).
    pub fn parse_with_home(text: &str, home: Option<&Path>) -> (Config, Vec<String>) {
        enum Section { Global, Profile(usize), Ignored }
        let mut c = Config::default();
        let mut warnings = Vec::new();
        let mut section = Section::Global;
        for (n, raw) in text.lines().enumerate() {
            let n = n + 1;
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') { continue; }
            if line.starts_with('[') {
                section = match profile_header_name(line) {
                    None => {
                        warnings.push(format!("line {n}: invalid section header"));
                        Section::Ignored
                    }
                    Some(name) => match c.profiles.iter().position(|p| p.name.eq_ignore_ascii_case(name)) {
                        Some(i) => {
                            warnings.push(format!("line {n}: duplicate profile {name:?}; merging into the first declaration"));
                            Section::Profile(i)
                        }
                        None => {
                            c.profiles.push(Profile { name: name.to_string(), ..Profile::default() });
                            Section::Profile(c.profiles.len() - 1)
                        }
                    },
                };
                continue;
            }
            if matches!(section, Section::Ignored) { continue; }
            let Some((k, v)) = line.split_once('=') else {
                warnings.push(format!("line {n}: expected key = value"));
                continue;
            };
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().trim_matches('"').trim());
            let result = match section {
                Section::Profile(_) if GLOBAL_ONLY_KEYS.contains(&k.as_str()) => {
                    Err("only allowed in the global section".to_string())
                }
                Section::Profile(i) => c.profiles[i].set(&k, v, home),
                _ if PROFILE_ONLY_KEYS.contains(&k.as_str()) => {
                    Err("only allowed in a [profile.<name>] section".to_string())
                }
                _ => c.set(&k, v),
            };
            if let Err(e) = result { warnings.push(format!("line {n}: {k}: {e}")); }
        }
        (c, warnings)
    }

    /// Parse config text. Returns the settings plus one message per problem line.
    pub fn parse(text: &str) -> (Config, Vec<String>) {
        Config::parse_with_home(text, std::env::var_os("HOME").as_deref().map(Path::new))
    }

    /// The only constructor of `Theme`: `profile` layered over `self` (`.workflow/spec.md` §2.4).
    pub fn resolve_theme(&self, profile: Option<&Profile>) -> Theme {
        let Some(p) = profile else {
            return Theme {
                profile_name: None,
                foreground: self.foreground,
                background: self.background,
                selection_bg: self.selection_bg,
                selection_fg: self.selection_fg,
                bold_color: self.bold_color,
                ansi: self.ansi,
                cursor_style: self.cursor_style,
                cursor_blink: self.cursor_blink,
                cursor_color: self.cursor_color,
                cursor_text: self.cursor_text,
                badge: None,
                badge_color: None,
                tab_color: None,
                font_size: self.font_size,
            };
        };
        let mut ansi = self.ansi;
        for (slot, over) in ansi.iter_mut().zip(p.ansi.iter()) { *slot = over.unwrap_or(*slot); }
        Theme {
            profile_name: Some(p.name.clone()),
            foreground: p.foreground.unwrap_or(self.foreground),
            background: p.background.unwrap_or(self.background),
            selection_bg: p.selection_bg.unwrap_or(self.selection_bg),
            selection_fg: p.selection_fg.unwrap_or(self.selection_fg),
            bold_color: p.bold_color.unwrap_or(self.bold_color),
            ansi,
            cursor_style: p.cursor_style.unwrap_or(self.cursor_style),
            cursor_blink: p.cursor_blink.unwrap_or(self.cursor_blink),
            cursor_color: p.cursor_color.unwrap_or(self.cursor_color),
            cursor_text: p.cursor_text.unwrap_or(self.cursor_text),
            badge: p.badge.as_deref().filter(|s| !s.trim().is_empty()).map(str::to_string),
            badge_color: p.badge_color,
            tab_color: p.tab_color,
            font_size: p.font_size.unwrap_or(self.font_size),
        }
    }

    /// ASCII case-insensitive profile lookup.
    pub fn profile_by_name(&self, name: &str) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.name.eq_ignore_ascii_case(name))
    }

    /// Longest-component-prefix `match_cwd` match, ties to the earliest profile. Pure, lexical.
    pub fn match_profile_for_cwd(&self, cwd: &Path) -> Option<&Profile> {
        let cwd = normalize_lexical(cwd);
        let mut best: Option<(usize, &Profile)> = None;
        for p in &self.profiles {
            for prefix in p.match_cwd.iter().filter(|m| cwd.starts_with(m)) {
                let depth = prefix.components().count();
                if best.is_none_or(|(d, _)| depth > d) { best = Some((depth, p)); }
            }
        }
        best.map(|(_, p)| p)
    }
}

impl Config {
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
            "term" => self.term = term_name(v)?,
            "option_arrows" => self.option_arrows = option_arrows(v)?,
            "ctrl_tab_to_terminal" => self.ctrl_tab_to_terminal = boolean(v)?,
            "notifications" => self.notifications = boolean(v)?,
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
        kv("term", d.term.clone());
        kv("option_arrows", "word".into());
        kv("ctrl_tab_to_terminal", d.ctrl_tab_to_terminal.to_string());
        kv("notifications", d.notifications.to_string());
        for (i, c) in d.ansi.iter().enumerate() { kv(&format!("color{i}"), format!("#{c:06x}")); }
        s.push_str(concat!(
            "\n## Profiles: per-project looks. Everything above is the global section and must come before the first\n",
            "## [profile.<name>] line; there is no way back to the global section after one. To use a profile, copy the\n",
            "## lines below, remove one leading # from each, and edit them.\n",
            "##\n",
            "## [profile.myapp]\n",
            "## match_cwd = ~/programming/myapp   (switch to this profile inside this folder; repeat the line for more)\n",
            "## cwd = ~/programming/myapp         (start here for \"New Window with Profile\" and --profile)\n",
            "## background = #141c24              (any color, cursor or font_size key may be set per profile)\n",
            "## badge = myapp                     (faint watermark in the top-right corner)\n",
            "## badge_color = #60a5fa\n",
            "## tab_color = #60a5fa               (tab bar pill and a thin strip at the top of the window)\n",
        ));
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

/// Is there a terminfo entry for `term` in one of the usual places? Both the ncurses layout
/// (`<dir>/x/xterm-256color`) and the macOS hashed layout (`<dir>/78/xterm-256color`) count.
fn terminfo_exists(term: &str) -> bool {
    let Some(first) = term.bytes().next() else { return false };
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(d) = std::env::var_os("TERMINFO").filter(|v| !v.is_empty()) { dirs.push(PathBuf::from(d)); }
    if let Some(list) = std::env::var_os("TERMINFO_DIRS") {
        for d in list.to_string_lossy().split(':') { if !d.is_empty() { dirs.push(PathBuf::from(d)); } }
    }
    if let Some(h) = std::env::var_os("HOME") { dirs.push(PathBuf::from(h).join(".terminfo")); }
    dirs.push(PathBuf::from("/usr/share/terminfo"));
    let (letter, hex) = ((first as char).to_string(), format!("{first:02x}"));
    dirs.iter().any(|d| d.join(&letter).join(term).is_file() || d.join(&hex).join(term).is_file())
}

/// The settings for this run, loaded on first use.
pub fn get() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let c = match path().and_then(|p| std::fs::read_to_string(&p).ok().map(|t| (p, t))) {
            Some((p, text)) => {
                let (mut c, warnings) = Config::parse(&text);
                for w in warnings { eprintln!("mterm: {}: {w}", p.display()); }
                // `Pty::cwd()` reports physical paths while `OSC 7` reports `$PWD`: also match the resolved
                // form of each prefix (`/tmp` -> `/private/tmp`). Done here so parsing and matching stay pure.
                for profile in &mut c.profiles {
                    let canon: Vec<PathBuf> = profile.match_cwd.iter()
                        .filter_map(|m| std::fs::canonicalize(m).ok())
                        .collect();
                    for m in canon {
                        if !profile.match_cwd.contains(&m) { profile.match_cwd.push(m); }
                    }
                }
                c
            }
            None => Config::default(),
        };
        if !terminfo_exists(&c.term) {
            eprintln!("mterm: warning: no terminfo entry found for term = {:?}; programs may misbehave", c.term);
        }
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

/// Phase 2 (RED) tests for the tmux-related settings (`.workflow/spec.md` §3.1.1, §3.6.6, §6.4).
#[cfg(test)]
mod tmux_tests {
    use super::*;

    #[test]
    fn parses_tmux_settings_and_validates() {
        // --- Defaults.
        let d = Config::default();
        assert_eq!(d.term, "xterm-256color");
        assert_eq!(d.option_arrows, OptionArrows::Word);
        assert!(!d.ctrl_tab_to_terminal);
        assert!(d.notifications);
        assert_eq!(Config::parse("").0, d);

        // --- Parsing (keys are case-insensitive like every other key; values are trimmed and unquoted).
        let (c, w) = Config::parse("term = tmux-256color\noption_arrows = xterm\nctrl_tab_to_terminal = yes\nnotifications = off");
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(c.term, "tmux-256color");
        assert_eq!(c.option_arrows, OptionArrows::Xterm);
        assert!(c.ctrl_tab_to_terminal);
        assert!(!c.notifications);
        let (c, w) = Config::parse("TERM = \"screen.xterm-256color\"\nOption_Arrows = word\nctrl_tab_to_terminal = on\nnotifications = 1");
        assert!(w.is_empty(), "{w:?}");
        assert_eq!((c.term.as_str(), c.option_arrows, c.ctrl_tab_to_terminal, c.notifications),
                   ("screen.xterm-256color", OptionArrows::Word, true, true));
        let (c, w) = Config::parse("term = xterm+direct_2\nctrl_tab_to_terminal = false\nnotifications = true");
        assert!(w.is_empty(), "{w:?}");
        assert_eq!((c.term.as_str(), c.ctrl_tab_to_terminal, c.notifications), ("xterm+direct_2", false, true));
        // The new keys do not disturb the existing ones.
        let (c, w) = Config::parse("term = tmux\nfont_size = 14\noption_as_meta = no");
        assert!(w.is_empty(), "{w:?}");
        assert_eq!((c.font_size, c.option_as_meta), (14.0, false));

        // --- Invalid values: one warning naming the key, the default stays.
        for (bad, key) in [
            ("term = bad term", "term"), ("term = ", "term"), ("term = \"\"", "term"), ("term = caf\u{e9}", "term"),
            ("term = a\u{7}b", "term"), ("term = a\u{7f}b", "term"), ("term = tab\tin", "term"),
            ("option_arrows = bogus", "option_arrows"), ("option_arrows = ", "option_arrows"), ("option_arrows = word xterm", "option_arrows"),
            ("ctrl_tab_to_terminal = maybe", "ctrl_tab_to_terminal"), ("notifications = sometimes", "notifications"),
        ] {
            let (c, w) = Config::parse(bad);
            assert_eq!(w.len(), 1, "{bad:?}: {w:?}");
            assert!(w[0].contains(key) && w[0].contains("line 1"), "{bad:?}: {w:?}");
            assert_eq!(c, Config::default(), "{bad:?}: a bad value must leave the default");
        }
        // A bad line does not stop the good ones around it.
        let (c, w) = Config::parse("term = ok-term\noption_arrows = bogus\nnotifications = false");
        assert_eq!(w.len(), 1, "{w:?}");
        assert_eq!((c.term.as_str(), c.option_arrows, c.notifications), ("ok-term", OptionArrows::Word, false));

        // --- The template lists all four with their defaults and round-trips.
        let tpl = Config::template();
        for line in ["# term = xterm-256color", "# option_arrows = word", "# ctrl_tab_to_terminal = false", "# notifications = true"] {
            assert!(tpl.lines().any(|l| l == line), "template is missing {line:?}:\n{tpl}");
        }
        let (c, w) = Config::parse(&tpl);
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(c, Config::default());
        let changed = tpl.lines().map(|l| match l {
            "# term = xterm-256color" => "term = tmux-256color",
            "# option_arrows = word" => "option_arrows = xterm",
            "# ctrl_tab_to_terminal = false" => "ctrl_tab_to_terminal = true",
            "# notifications = true" => "notifications = false",
            other => other,
        }.to_string() + "\n").collect::<String>();
        let (c, w) = Config::parse(&changed);
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(c, Config {
            term: "tmux-256color".into(), option_arrows: OptionArrows::Xterm, ctrl_tab_to_terminal: true, notifications: false,
            ..Config::default()
        });
        // The fully uncommented template (existing behavior) still round-trips with the new keys in it.
        let all: String = tpl.lines().map(|l| l.strip_prefix("# ").filter(|r| r.contains(" = ")).unwrap_or(l).to_string() + "\n").collect();
        let (c, w) = Config::parse(&all);
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(c, Config::default());
    }
}

/// Phase 2 (RED) tests for terminal profiles (`.workflow/spec.md` §2, §6.3, §6.4, §8.1).
#[cfg(test)]
mod profile_tests {
    use super::*;

    const HOME: &str = "/Users/me";

    fn parse(text: &str) -> (Config, Vec<String>) { Config::parse_with_home(text, Some(Path::new(HOME))) }
    fn p(s: &str) -> PathBuf { PathBuf::from(s) }
    fn names(c: &Config) -> Vec<&str> { c.profiles.iter().map(|p| p.name.as_str()).collect() }

    // ------------------------------------------------------------------ parsing & inheritance

    #[test]
    fn parses_profiles_and_inherits_defaults() {
        let text = "\
# global
font_size = 13
background = #15191f
cursor_color = #ff8800
cursor_text = #112233
cursor_blink = no

[profile.mTerm]
match_cwd = \"~/proj\"
match_cwd = /opt/work//mterm/../mterm/
cwd = ~/proj/src
Background = #141c24
foreground = #eeeeee
selection_background = #223344
selection_foreground = #556677
bold_color = #fafafa
color0 = #000001
color15 = #fffff0
Color7 = #070707
cursor_style = underline
cursor_blink = on
cursor_color = default
cursor_text = default
font_size = 15.5
tab_color = #60a5fa
badge = mTerm
badge_color = #f472b6

[Profile.Work]
badge = a\u{7}b\u{1b}[31mc\td
badge_color = none
tab_color = default
cursor_style = BEAM
cursor_color = #abcdef
cursor_text = #fedcba
cursor_blink = off
font_size = 4
color3 = #333333

[ profile.empty ]
badge =    
badge_color = default

[profile.blank]
badge = \" \u{7} \"

[profile.long]
badge = 0123456789012345678901234567890123456789012345678901234567890123456789
";
        let (c, w) = parse(text);
        assert!(w.is_empty(), "unexpected warnings: {w:?}");
        assert_eq!(names(&c), ["mTerm", "Work", "empty", "blank", "long"], "declaration order and casing are kept");

        // --- Global section is untouched by anything inside profiles.
        assert_eq!((c.font_size, c.background, c.cursor_color, c.cursor_text, c.cursor_blink),
                   (13.0, 0x15191f, Some(0xff8800), Some(0x112233), false));
        assert_eq!(c.foreground, Config::default().foreground);

        // --- Every key of the first profile.
        let m = &c.profiles[0];
        assert_eq!(m.name, "mTerm");
        assert_eq!(m.match_cwd, [p("/Users/me/proj"), p("/opt/work/mterm")], "match_cwd appends and is normalized");
        assert_eq!(m.cwd, Some(p("/Users/me/proj/src")));
        assert_eq!((m.background, m.foreground), (Some(0x141c24), Some(0xeeeeee)));
        assert_eq!((m.selection_bg, m.selection_fg, m.bold_color), (Some(0x223344), Some(0x556677), Some(0xfafafa)));
        assert_eq!((m.ansi[0], m.ansi[7], m.ansi[15], m.ansi[1]), (Some(0x000001), Some(0x070707), Some(0xfffff0), None));
        assert_eq!((m.cursor_style, m.cursor_blink), (Some(CursorShape::Underline), Some(true)));
        assert_eq!((m.cursor_color, m.cursor_text), (Some(None), Some(None)), "`default` is an explicit clear");
        assert_eq!(m.font_size, Some(15.5));
        assert_eq!((m.tab_color, m.badge.as_deref(), m.badge_color), (Some(0x60a5fa), Some("mTerm"), Some(0xf472b6)));

        // --- Second profile: control characters stripped, `none`/`default` clear, `beam` is a bar.
        let w2 = &c.profiles[1];
        assert_eq!(w2.name, "Work", "header casing of the profile name is preserved, `Profile.` prefix is case-insensitive");
        assert_eq!(w2.badge.as_deref(), Some("ab[31mcd"), "C0 controls dropped, printable text kept");
        assert_eq!((w2.badge_color, w2.tab_color), (None, None));
        assert_eq!((w2.cursor_style, w2.cursor_blink), (Some(CursorShape::Bar), Some(false)));
        assert_eq!((w2.cursor_color, w2.cursor_text), (Some(Some(0xabcdef)), Some(Some(0xfedcba))));
        assert_eq!((w2.font_size, w2.ansi[3]), (Some(4.0), Some(0x333333)));
        assert!(w2.match_cwd.is_empty() && w2.cwd.is_none() && w2.background.is_none());

        // --- Empty / whitespace badge: stored, but resolves to no badge.
        assert_eq!(c.profiles[2].name, "empty");
        assert_eq!(c.profiles[2].badge.as_deref().map(str::trim), Some(""));
        assert_eq!(c.profiles[3].badge.as_deref().map(str::trim), Some(""));

        // --- Badge cap: 64 bytes.
        assert_eq!(c.profiles[4].badge.as_deref(), Some("0123456789012345678901234567890123456789012345678901234567890123"));

        // --- 64-byte cap lands on a char boundary: 21 x 'é' (2 bytes) + 'x' stays; a 3-byte char at 63 is dropped.
        let two = "é".repeat(40);
        let (c2, w) = parse(&format!("[profile.a]\nbadge = {two}\n[profile.b]\nbadge = {}\u{20ac}tail\n", "x".repeat(63)));
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(c2.profiles[0].badge.as_deref(), Some("é".repeat(32).as_str()), "64 bytes = 32 two-byte chars");
        assert_eq!(c2.profiles[1].badge.as_deref(), Some("x".repeat(63).as_str()), "a 3-byte char that would cross byte 64 is dropped whole");
        let three = "\u{e01}".repeat(30); // 3 bytes each: 21 fit (63 bytes)
        let (c3, _) = parse(&format!("[profile.a]\nbadge = {three}\n"));
        let b = c3.profiles[0].badge.clone().unwrap();
        assert_eq!((b.chars().count(), b.len()), (21, 63));

        // --- Lookup is ASCII case-insensitive and returns the declared profile.
        for q in ["mterm", "MTERM", "mTerm", "work", "WORK"] {
            assert!(c.profile_by_name(q).is_some(), "{q}");
        }
        assert_eq!(c.profile_by_name("mterm").unwrap().name, "mTerm");
        assert_eq!(c.profile_by_name("WORK").unwrap().name, "Work");
        assert!(c.profile_by_name("nope").is_none());
        assert!(c.profile_by_name("").is_none());
        assert!(c.profile_by_name("mterm ").is_none(), "no trimming in the lookup");
        assert!(c.profile_by_name("default").is_none() && c.profile_by_name("auto").is_none());

        // --- resolve_theme(None): all global, no per-profile fields.
        let t = c.resolve_theme(None);
        assert_eq!((t.profile_name.clone(), t.badge.clone(), t.badge_color, t.tab_color), (None, None, None, None));
        assert_eq!((t.foreground, t.background, t.selection_bg, t.selection_fg, t.bold_color),
                   (c.foreground, c.background, c.selection_bg, c.selection_fg, c.bold_color));
        assert_eq!((t.ansi, t.cursor_style, t.cursor_blink, t.cursor_color, t.cursor_text, t.font_size),
                   (c.ansi, c.cursor_style, c.cursor_blink, Some(0xff8800), Some(0x112233), 13.0));

        // --- resolve_theme(Some): overrides win, everything else is inherited.
        let t = c.resolve_theme(c.profile_by_name("mterm"));
        assert_eq!(t.profile_name.as_deref(), Some("mTerm"), "declaration casing, not the query's");
        assert_eq!((t.foreground, t.background), (0xeeeeee, 0x141c24));
        assert_eq!((t.selection_bg, t.selection_fg, t.bold_color), (0x223344, 0x556677, 0xfafafa));
        assert_eq!((t.ansi[0], t.ansi[7], t.ansi[15]), (0x000001, 0x070707, 0xfffff0));
        assert_eq!(t.ansi[1], c.ansi[1], "unset ansi entries inherit");
        assert_eq!((t.cursor_style, t.cursor_blink, t.font_size), (CursorShape::Underline, true, 15.5));
        assert_eq!((t.cursor_color, t.cursor_text), (None, None), "`default` clears the global cursor color and text");
        assert_eq!((t.badge.as_deref(), t.badge_color, t.tab_color), (Some("mTerm"), Some(0xf472b6), Some(0x60a5fa)));

        let t = c.resolve_theme(c.profile_by_name("work"));
        assert_eq!(t.profile_name.as_deref(), Some("Work"));
        assert_eq!((t.cursor_color, t.cursor_text), (Some(0xabcdef), Some(0xfedcba)));
        assert_eq!((t.foreground, t.background), (c.foreground, c.background), "unset colors inherit the global ones");
        assert_eq!(t.background, 0x15191f);
        assert_eq!((t.badge_color, t.tab_color), (None, None));
        assert_eq!(t.font_size, 4.0);

        // A profile that never mentions the cursor inherits the global one.
        let t = c.resolve_theme(c.profile_by_name("long"));
        assert_eq!((t.cursor_color, t.cursor_text, t.cursor_blink, t.font_size), (Some(0xff8800), Some(0x112233), false, 13.0));
        assert_eq!(t.badge.as_deref().map(str::len), Some(64));

        // Empty / whitespace-only badge resolves to None.
        assert_eq!(c.resolve_theme(c.profile_by_name("empty")).badge, None);
        assert_eq!(c.resolve_theme(c.profile_by_name("blank")).badge, None);
        assert_eq!(c.resolve_theme(c.profile_by_name("empty")).profile_name.as_deref(), Some("empty"));

        // resolve_theme never mutates the config.
        assert_eq!(c.resolve_theme(c.profile_by_name("mterm")), c.resolve_theme(c.profile_by_name("MTERM")));
        assert_eq!(c.cursor_color, Some(0xff8800));
    }

    #[test]
    fn flat_config_parses_with_no_profiles_and_matches_parse() {
        let flat = "font_size = 14\nbackground = #000000\n# comment\n\ncolor3 = #010203\ncursor_color = #ff8800\n";
        let (a, wa) = parse(flat);
        let (b, wb) = Config::parse(flat);
        assert!(a.profiles.is_empty() && wa.is_empty() && wb.is_empty(), "{wa:?} {wb:?}");
        assert_eq!(a, b);
        assert_eq!((a.font_size, a.background, a.ansi[3]), (14.0, 0, 0x010203));
        let (t, w) = parse(&Config::template());
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(t, Config::default());
        // Defaults for the resolved theme with no profile are exactly the global look.
        let th = Config::default().resolve_theme(None);
        assert_eq!((th.background, th.foreground, th.font_size), (Config::default().background, Config::default().foreground, 12.0));
    }

    #[test]
    fn template_documents_profiles_with_double_hash_lines() {
        let tpl = Config::template();
        assert!(tpl.lines().any(|l| l.starts_with("##") && l.contains("[profile.")), "template needs a ## profile example:\n{tpl}");
        assert!(tpl.contains("match_cwd") && tpl.contains("tab_color") && tpl.contains("badge"));
        // No `# key = value` line may belong to a profile, or the uncommented template would start a section.
        assert!(!tpl.lines().any(|l| l.trim_start().starts_with('[')), "no live or `# [` section lines: {tpl}");
        let (c, w) = Config::parse(&tpl);
        assert!(w.is_empty() && c.profiles.is_empty(), "{w:?}");
    }

    // ------------------------------------------------------------------ validation & isolation

    #[test]
    fn profile_validation_and_bad_section_isolation() {
        // --- A valid, space-padded header.
        let (c, w) = parse("[ profile.work ]\nbadge = W\n");
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(names(&c), ["work"]);
        assert_eq!(c.profiles[0].badge.as_deref(), Some("W"));
        let (c, w) = parse("  [profile.a b]  \nbadge = W\n"); // inner spaces are part of the name
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(names(&c), ["a b"]);
        let (c, w) = parse(&format!("[profile.{}]\n", "n".repeat(64)));
        assert!(w.is_empty() && c.profiles.len() == 1, "a 64-byte name is allowed: {w:?}");

        // --- Every invalid header: exactly one warning, then silence and no leakage.
        let long = format!("[profile.{}]", "n".repeat(65));
        let invalid = [
            "[other]", "[profile.]", "[profile.   ]", "[profile.default]", "[profile.DEFAULT]", "[ profile.Auto ]",
            "[profile.auto]", "[profile.a[b]", "[profile.a]b]", "[profile.foo", "[profile.foo = bar", "[]", "[", "[profile]",
            "[profile.a\u{7}b]", "[profilex.foo]", long.as_str(),
        ];
        for bad in invalid {
            let text = format!(
                "font_size = 13\n[profile.good]\nbadge = G\n{bad}\n\
                 background = #ff0000\nbadge = LEAK\ncolor1 = #00ff00\nthis line has no equals\n# comment\n\nfont = Leak\nbogus_key = 1\nmatch_cwd = /leak\n");
            let (c, w) = parse(&text);
            assert_eq!(w.len(), 1, "{bad:?} must give exactly one warning, got {w:?}");
            assert!(w[0].starts_with("line 4:") && w[0].contains("invalid section header"), "{bad:?}: {w:?}");
            assert_eq!(names(&c), ["good"], "{bad:?}");
            let g = &c.profiles[0];
            assert_eq!(g.badge.as_deref(), Some("G"), "{bad:?}: previous profile must not be touched");
            assert!(g.background.is_none() && g.ansi[1].is_none() && g.match_cwd.is_empty(), "{bad:?}: {g:?}");
            assert_eq!(c.background, Config::default().background, "{bad:?}: nothing may leak into the global section");
            assert_eq!(c.ansi[1], Config::default().ansi[1]);
            assert_eq!(c.font, Config::default().font, "{bad:?}");
            assert_eq!(c.font_size, 13.0);
        }

        // --- An invalid header followed by a valid one: the ignored state ends at the next `[`.
        let (c, w) = parse("[bogus]\nx = 1\n[profile.ok]\nbadge = OK\n[profile.]\nbadge = no\n[profile.after]\nbadge = A\n");
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(w[0].starts_with("line 1:") && w[1].starts_with("line 5:") && w.iter().all(|m| m.contains("invalid section header")), "{w:?}");
        assert_eq!(names(&c), ["ok", "after"]);
        assert_eq!(c.profiles[0].badge.as_deref(), Some("OK"));
        assert_eq!(c.profiles[1].badge.as_deref(), Some("A"));

        // --- Line numbers count every physical line (blank and comment lines included).
        let (_, w) = parse("\n\n# c\n[nope]\n");
        assert_eq!(w, ["line 4: invalid section header"]);

        // --- A line without `=` inside a valid profile warns and stays in that profile.
        let (c, w) = parse("[profile.p]\njust words\nbadge = still here\n");
        assert_eq!(w, ["line 2: expected key = value"]);
        assert_eq!(c.profiles[0].badge.as_deref(), Some("still here"));

        // --- Global-only keys inside a profile warn and are skipped, without ignoring the rest.
        for key in ["font", "line_gap", "padding_x", "padding_y", "scrollback", "option_as_meta", "confirm_close",
                    "confirm_quit", "term", "option_arrows", "ctrl_tab_to_terminal", "notifications"] {
            let (c, w) = parse(&format!("[profile.p]\n{key} = 1\nbadge = after\n"));
            assert_eq!(w.len(), 1, "{key}: {w:?}");
            assert_eq!(w[0], format!("line 2: {key}: only allowed in the global section"));
            assert_eq!(c.profiles[0].badge.as_deref(), Some("after"), "{key}: parsing continues in the profile");
            assert_eq!(c, Config { profiles: c.profiles.clone(), ..Config::default() }, "{key}: no effect on the global config");
        }
        // Mixed-case global-only key is still recognized.
        let (_, w) = parse("[profile.p]\nFont = X\n");
        assert_eq!(w, ["line 2: font: only allowed in the global section"]);

        // --- Profile-only keys in the global section warn and are skipped.
        for key in ["match_cwd", "cwd", "badge", "badge_color", "tab_color"] {
            let (c, w) = parse(&format!("{key} = /x\nfont_size = 14\n"));
            assert_eq!(w, [format!("line 1: {key}: only allowed in a [profile.<name>] section")], "{key}");
            assert_eq!(c.font_size, 14.0, "{key}: later global lines still apply");
            assert!(c.profiles.is_empty());
        }

        // --- Unknown keys, in both sections.
        let (_, w) = parse("bogus = 1\n[profile.p]\nnope = 2\ncolor16 = #000000\nColor-1 = #000000\n");
        assert_eq!(w, ["line 1: bogus: unknown setting", "line 3: nope: unknown setting",
                       "line 4: color16: unknown setting", "line 5: color-1: unknown setting"]);

        // --- Duplicate profile (case-insensitive): one warning, merged into the first declaration.
        let (c, w) = parse("[profile.Api]\nbadge = one\nbackground = #111111\nmatch_cwd = /a\n\
                            [profile.other]\nbadge = O\n\
                            [profile.API]\nbadge = two\nmatch_cwd = /b\ncolor2 = #222222\n");
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("line 7") && w[0].contains("duplicate profile"), "{w:?}");
        assert_eq!(names(&c), ["Api", "other"], "original order and casing win");
        let a = &c.profiles[0];
        assert_eq!(a.badge.as_deref(), Some("two"), "last scalar wins");
        assert_eq!(a.background, Some(0x111111), "earlier keys survive the merge");
        assert_eq!(a.ansi[2], Some(0x222222));
        assert_eq!(a.match_cwd, [p("/a"), p("/b")], "match_cwd appends");
        assert_eq!(c.profiles[1].badge.as_deref(), Some("O"));
        // Repeated scalars inside one section also overwrite.
        let (c, w) = parse("[profile.p]\nbackground = #111111\nbackground = #222222\ncwd = /a\ncwd = /b\ncursor_color = #123456\ncursor_color = default\n");
        assert!(w.is_empty(), "{w:?}");
        assert_eq!((c.profiles[0].background, c.profiles[0].cwd.clone(), c.profiles[0].cursor_color),
                   (Some(0x222222), Some(p("/b")), Some(None)));

        // --- Bad values inside a valid profile: one warning each, previous value kept, parsing continues.
        let (c, w) = parse("[profile.p]\nbackground = #111111\nbackground = nothex\nforeground = #12\nbadge_color = red\n\
                            tab_color = 12345\ncursor_style = star\ncursor_blink = maybe\nfont_size = 3\nfont_size = 201\n\
                            color16x = #000000\ncolor4 = nope\nselection_background = #zzzzzz\ncursor_color = blue\ncursor_text = #1\n\
                            bold_color = \nbadge = ok\n");
        let keys: Vec<&str> = w.iter().map(|m| m.split(": ").nth(1).unwrap_or("")).collect();
        assert_eq!(keys, ["background", "foreground", "badge_color", "tab_color", "cursor_style", "cursor_blink",
                          "font_size", "font_size", "color16x", "color4", "selection_background", "cursor_color", "cursor_text", "bold_color"],
                   "{w:?}");
        assert!(w[0].starts_with("line 3:") && w[1].starts_with("line 4:"), "{w:?}");
        let q = &c.profiles[0];
        assert_eq!(q.background, Some(0x111111), "a bad later value keeps the previous good one");
        assert!(q.foreground.is_none() && q.badge_color.is_none() && q.tab_color.is_none());
        assert!(q.cursor_style.is_none() && q.cursor_blink.is_none() && q.font_size.is_none());
        assert!(q.ansi[4].is_none() && q.selection_bg.is_none() && q.cursor_color.is_none() && q.cursor_text.is_none() && q.bold_color.is_none());
        assert_eq!(q.badge.as_deref(), Some("ok"), "the section keeps parsing after every bad value");
        // Out-of-range font_size boundaries.
        let (c, w) = parse("[profile.p]\nfont_size = 4\n[profile.q]\nfont_size = 200\n[profile.r]\nfont_size = 3.99\n[profile.s]\nfont_size = 200.01\n");
        assert_eq!(w.len(), 2, "{w:?}");
        assert_eq!((c.profiles[0].font_size, c.profiles[1].font_size, c.profiles[2].font_size, c.profiles[3].font_size),
                   (Some(4.0), Some(200.0), None, None));

        // --- Bad paths: relative, ~user, empty, and `~` without a home all warn and are skipped.
        for key in ["match_cwd", "cwd"] {
            for bad in ["programming/app", "~user/app", "", "   ", "./x", "..", "~user"] {
                let (c, w) = parse(&format!("[profile.p]\n{key} = {bad}\nbadge = next\n"));
                assert_eq!(w.len(), 1, "{key} = {bad:?}: {w:?}");
                assert!(w[0].starts_with(&format!("line 2: {key}:")), "{w:?}");
                assert!(c.profiles[0].match_cwd.is_empty() && c.profiles[0].cwd.is_none(), "{key} = {bad:?}");
                assert_eq!(c.profiles[0].badge.as_deref(), Some("next"));
            }
            for bad in ["~", "~/x", "~/"] {
                let (c, w) = Config::parse_with_home(&format!("[profile.p]\n{key} = {bad}\n"), None);
                assert_eq!(w.len(), 1, "{key} = {bad:?} with no home: {w:?}");
                assert!(c.profiles[0].match_cwd.is_empty() && c.profiles[0].cwd.is_none());
            }
            // Absolute paths need no home.
            let (c, w) = Config::parse_with_home(&format!("[profile.p]\n{key} = /abs/path\n"), None);
            assert!(w.is_empty(), "{w:?}");
            assert!(c.profiles[0].match_cwd == [p("/abs/path")] || c.profiles[0].cwd == Some(p("/abs/path")));
        }
    }

    // ------------------------------------------------------------------ path normalization

    #[test]
    fn normalize_lexical_and_path_cases() {
        let n = |s: &str| normalize_lexical(Path::new(s));
        assert_eq!(n("/"), p("/"));
        assert_eq!(n("/a/b/"), p("/a/b"));
        assert_eq!(n("/a//b///c"), p("/a/b/c"));
        assert_eq!(n("/a/./b/."), p("/a/b"));
        assert_eq!(n("/a/b/../c"), p("/a/c"));
        assert_eq!(n("/a/b/../../.."), p("/"), "popping at the root stays at /");
        assert_eq!(n("/.."), p("/"));
        assert_eq!(n("/../a"), p("/a"));
        assert_eq!(n("/a/../../b"), p("/b"));
        assert_eq!(n("/Users/me/proj/./src/../"), p("/Users/me/proj"));

        let h = Some(Path::new(HOME));
        let np = |s: &str| normalize_path(s, h);
        assert_eq!(np("~"), Some(p("/Users/me")));
        assert_eq!(np("~/"), Some(p("/Users/me")));
        assert_eq!(np("  ~/proj  "), Some(p("/Users/me/proj")));
        assert_eq!(np("~/proj"), Some(p("/Users/me/proj")));
        assert_eq!(np("~//proj"), Some(p("/Users/me/proj")), "extra slashes must not replace home");
        assert_eq!(np("~///a//b/"), Some(p("/Users/me/a/b")));
        assert_eq!(np("~/a/../b"), Some(p("/Users/me/b")));
        assert_eq!(np("~/.."), Some(p("/Users")));
        assert_eq!(np("/x/./y/../z/"), Some(p("/x/z")));
        assert_eq!(np("/.."), Some(p("/")));
        assert_eq!(np(""), None);
        assert_eq!(np("   "), None);
        assert_eq!(np("programming/app"), None);
        assert_eq!(np("./app"), None);
        assert_eq!(np("~user/app"), None);
        assert_eq!(np("~user"), None);
        assert_eq!(normalize_path("~", None), None);
        assert_eq!(normalize_path("~/x", None), None);
        assert_eq!(normalize_path("~/", None), None);
        assert_eq!(normalize_path("/abs//path/", None), Some(p("/abs/path")));
    }

    // ------------------------------------------------------------------ matching

    #[test]
    fn match_profile_for_cwd_specificity_and_boundaries() {
        let name_for = |c: &Config, cwd: &str| c.match_profile_for_cwd(Path::new(cwd)).map(|p| p.name.clone());

        // --- Tilde forms and lexical cleanup of the configured prefix.
        let (c, w) = parse("[profile.a]\nmatch_cwd = ~\n[profile.b]\nmatch_cwd = ~/\n[profile.c]\nmatch_cwd = ~//proj\n\
                            [profile.d]\nmatch_cwd = /Users/me/./x/../y//\n");
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(c.profiles[0].match_cwd, [p("/Users/me")]);
        assert_eq!(c.profiles[1].match_cwd, [p("/Users/me")]);
        assert_eq!(c.profiles[2].match_cwd, [p("/Users/me/proj")]);
        assert_eq!(c.profiles[3].match_cwd, [p("/Users/me/y")]);
        assert_eq!(name_for(&c, "/Users/me/proj/src").as_deref(), Some("c"));
        assert_eq!(name_for(&c, "/Users/me/y/deep").as_deref(), Some("d"));
        assert_eq!(name_for(&c, "/Users/me/other").as_deref(), Some("a"), "catch-all ~, first declared of the equal ones");

        // --- cwd is normalized lexically before matching.
        assert_eq!(name_for(&c, "/Users/me/proj/./src/../").as_deref(), Some("c"));
        assert_eq!(name_for(&c, "/Users//me///proj/").as_deref(), Some("c"));
        assert_eq!(name_for(&c, "/Users/me/other/../proj/x").as_deref(), Some("c"));
        assert_eq!(name_for(&c, "/Users/me/proj/..").as_deref(), Some("a"), "`..` out of the project lands in the catch-all");
        assert_eq!(name_for(&c, "/../Users/me/proj").as_deref(), Some("c"), "`/..` stays at the root");

        // --- Component boundaries and case sensitivity.
        let (c, w) = parse("[profile.app]\nmatch_cwd = /Users/me/app\n");
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(name_for(&c, "/Users/me/app").as_deref(), Some("app"));
        assert_eq!(name_for(&c, "/Users/me/app/").as_deref(), Some("app"));
        assert_eq!(name_for(&c, "/Users/me/app/src").as_deref(), Some("app"));
        assert_eq!(name_for(&c, "/Users/me/app/src/deep/er").as_deref(), Some("app"));
        assert_eq!(name_for(&c, "/Users/me/app2"), None);
        assert_eq!(name_for(&c, "/Users/me/app-v2"), None);
        assert_eq!(name_for(&c, "/Users/me/application/x"), None);
        assert_eq!(name_for(&c, "/Users/me/App"), None, "matching is case-sensitive");
        assert_eq!(name_for(&c, "/Users/me/APP/src"), None);
        assert_eq!(name_for(&c, "/Users/me"), None, "a parent of the prefix does not match");
        assert_eq!(name_for(&c, "/Users"), None);
        assert_eq!(name_for(&c, "/"), None);
        assert_eq!(name_for(&c, "/tmp"), None);
        assert_eq!(name_for(&c, ""), None, "an empty cwd matches nothing and does not panic");

        // --- Catch-all `~` matches everything under home, lowest specificity, nothing outside.
        let (c, _) = parse("[profile.home]\nmatch_cwd = ~\n[profile.mid]\nmatch_cwd = ~/programming\n\
                            [profile.leaf]\nmatch_cwd = ~/programming/mac_terminal\n");
        assert_eq!(name_for(&c, "/Users/me").as_deref(), Some("home"));
        assert_eq!(name_for(&c, "/Users/me/Documents").as_deref(), Some("home"));
        assert_eq!(name_for(&c, "/Users/me/programming").as_deref(), Some("mid"));
        assert_eq!(name_for(&c, "/Users/me/programming/other").as_deref(), Some("mid"));
        assert_eq!(name_for(&c, "/Users/me/programming/mac_terminal").as_deref(), Some("leaf"));
        assert_eq!(name_for(&c, "/Users/me/programming/mac_terminal/src").as_deref(), Some("leaf"));
        assert_eq!(name_for(&c, "/Users/me/programming/mac_terminal2/src").as_deref(), Some("mid"));
        assert_eq!(name_for(&c, "/Users/other"), None);
        assert_eq!(name_for(&c, "/Users/me2"), None);
        assert_eq!(name_for(&c, "/private/tmp"), None);

        // --- Longest prefix wins regardless of declaration order.
        let (c, _) = parse("[profile.leaf]\nmatch_cwd = ~/programming/mac_terminal\n[profile.mid]\nmatch_cwd = ~/programming\n\
                            [profile.home]\nmatch_cwd = ~\n");
        assert_eq!(name_for(&c, "/Users/me/programming/mac_terminal/src").as_deref(), Some("leaf"));
        assert_eq!(name_for(&c, "/Users/me/programming/x").as_deref(), Some("mid"));
        assert_eq!(name_for(&c, "/Users/me/x").as_deref(), Some("home"));

        // --- A profile with several prefixes is judged by the most specific one that matches.
        let (c, _) = parse("[profile.multi]\nmatch_cwd = /a\nmatch_cwd = /b/c/d\n[profile.mid]\nmatch_cwd = /b/c\n");
        assert_eq!(name_for(&c, "/b/c/d/e").as_deref(), Some("multi"), "3 components beat 2");
        assert_eq!(name_for(&c, "/b/c/x").as_deref(), Some("mid"));
        assert_eq!(name_for(&c, "/a/q").as_deref(), Some("multi"));
        assert_eq!(name_for(&c, "/b"), None);

        // --- Equal component count: the earliest declared profile wins.
        let (c, _) = parse("[profile.first]\nmatch_cwd = /x/y\n[profile.second]\nmatch_cwd = /x/y\n[profile.third]\nmatch_cwd = /x/z\n");
        assert_eq!(name_for(&c, "/x/y/q").as_deref(), Some("first"));
        assert_eq!(name_for(&c, "/x/z").as_deref(), Some("third"));
        let (c, _) = parse("[profile.second]\nmatch_cwd = /x/y\n[profile.first]\nmatch_cwd = /x/y\n");
        assert_eq!(name_for(&c, "/x/y").as_deref(), Some("second"), "declaration order, not alphabetical");
        // A profile repeating the same prefix twice is no different from once.
        let (c, _) = parse("[profile.dup]\nmatch_cwd = /x\nmatch_cwd = /x/\n");
        assert_eq!(name_for(&c, "/x/1").as_deref(), Some("dup"));

        // --- Non-matching and profile-less configs.
        assert_eq!(name_for(&Config::default(), "/Users/me"), None);
        let (c, _) = parse("[profile.nomatch]\nbadge = x\n");
        assert_eq!(name_for(&c, "/Users/me"), None, "a profile without match_cwd is never auto-selected");
        // The returned reference is the declared profile itself.
        let (c, _) = parse("[profile.Zed]\nmatch_cwd = /z\nbadge = Z\n");
        let m = c.match_profile_for_cwd(Path::new("/z/q")).unwrap();
        assert!(std::ptr::eq(m, &c.profiles[0]) && m.badge.as_deref() == Some("Z"));
    }

    #[test]
    fn match_profile_never_touches_the_filesystem() {
        // These paths do not exist; matching and parsing must be purely lexical (no canonicalize, no is_dir).
        let (c, w) = Config::parse_with_home(
            "[profile.ghost]\nmatch_cwd = ~/definitely/not/here/../there\ncwd = ~/nope\n", Some(Path::new("/no/such/home")));
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(c.profiles[0].match_cwd, [p("/no/such/home/definitely/not/there")]);
        assert_eq!(c.profiles[0].cwd, Some(p("/no/such/home/nope")));
        assert!(c.match_profile_for_cwd(Path::new("/no/such/home/definitely/not/there/sub")).is_some());
        // A real symlink alias is NOT followed: /tmp is not /private/tmp lexically.
        let (c, _) = parse("[profile.t]\nmatch_cwd = /tmp/mterm-profile-test\n");
        assert!(c.match_profile_for_cwd(Path::new("/private/tmp/mterm-profile-test")).is_none());
        assert!(c.match_profile_for_cwd(Path::new("/tmp/mterm-profile-test/x")).is_some());
    }

    // ------------------------------------------------------------------ property / fuzz

    /// SplitMix64: deterministic, no dependencies.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
            z ^ (z >> 31)
        }
        fn below(&mut self, n: usize) -> usize { (self.next() % n as u64) as usize }
        fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str { xs[self.below(xs.len())] }
    }

    fn random_path(r: &mut Rng) -> String {
        let atoms = ["", "", ".", "..", "a", "b", "app", "app2", "Users", "me", "é", "日本", " ", "x y", "...", "~", "\u{7}"];
        let mut s = String::new();
        if r.below(4) != 0 { s.push('/'); }
        for _ in 0..r.below(9) {
            s.push_str(r.pick(&atoms));
            for _ in 0..1 + r.below(3) { if r.below(2) == 0 { s.push('/'); } }
        }
        s
    }

    #[test]
    fn normalize_lexical_properties_fuzz() {
        use std::path::Component;
        let mut r = Rng(0xC0FFEE);
        for _ in 0..4000 {
            let raw = random_path(&mut r);
            let once = normalize_lexical(Path::new(&raw));
            let twice = normalize_lexical(&once);
            assert_eq!(once, twice, "normalize_lexical must be idempotent for {raw:?}");
            if Path::new(&raw).is_absolute() {
                assert!(once.is_absolute(), "{raw:?} -> {once:?}");
                for c in once.components() {
                    assert!(matches!(c, Component::RootDir | Component::Normal(_)), "{raw:?} -> {once:?} still has {c:?}");
                }
                let s = once.to_string_lossy();
                assert!(!s.contains("//") && (s == "/" || !s.ends_with('/')), "{raw:?} -> {s:?}");
            }
            // normalize_path agrees with normalize_lexical on absolute inputs and never panics on anything.
            let np = normalize_path(&raw, Some(Path::new(HOME)));
            if Path::new(raw.trim()).is_absolute() { assert_eq!(np, Some(normalize_lexical(Path::new(raw.trim()))), "{raw:?}"); }
            if let Some(n) = &np { assert_eq!(&normalize_lexical(n), n, "{raw:?}"); assert!(n.is_absolute()); }
            let _ = normalize_path(&raw, None);
        }
        // `..` never escapes the root, however many there are.
        let many = format!("/{}", "../".repeat(50));
        assert_eq!(normalize_lexical(Path::new(&many)), p("/"));
        // Appending a normal component and normalizing equals normalizing the parent then joining.
        let mut r = Rng(7);
        for _ in 0..500 {
            let base = format!("/{}", random_path(&mut r).trim_start_matches('/'));
            let nb = normalize_lexical(Path::new(&base));
            assert_eq!(normalize_lexical(&Path::new(&base).join("leaf")), nb.join("leaf"), "{base:?}");
        }
    }

    #[test]
    fn match_prefix_property_fuzz() {
        // For any normalized prefix P and any suffix S of normal components, P/S matches the profile, and
        // P with its last component extended by text (a sibling like `app2`) never does.
        let mut r = Rng(42);
        for _ in 0..800 {
            let depth = 1 + r.below(4);
            let comps: Vec<String> = (0..depth).map(|_| r.pick(&["a", "b", "app", "Users", "é", "x y", "日本"]).to_string()).collect();
            let prefix = format!("/{}", comps.join("/"));
            let (c, w) = Config::parse_with_home(&format!("[profile.p]\nmatch_cwd = {prefix}\n"), Some(Path::new(HOME)));
            assert!(w.is_empty(), "{prefix:?} must parse cleanly: {w:?}");
            let suffix: String = (0..r.below(4)).map(|_| format!("/{}", r.pick(&["s", "t", "deep", "ü"]))).collect();
            assert!(c.match_profile_for_cwd(Path::new(&format!("{prefix}{suffix}"))).is_some(), "{prefix}{suffix}");
            assert!(c.match_profile_for_cwd(Path::new(&format!("{prefix}2{suffix}"))).is_none(), "sibling {prefix}2{suffix}");
            assert!(c.match_profile_for_cwd(Path::new(&format!("{prefix}-v2"))).is_none());
            let parent = Path::new(&prefix).parent().unwrap().to_path_buf();
            assert!(c.match_profile_for_cwd(&parent).is_none(), "the parent of {prefix} must not match");
        }
    }

    #[test]
    fn parse_with_home_never_panics_on_random_input() {
        let mut r = Rng(0xFEED);
        let headers = ["[profile.a]", "[Profile.B]", "[ profile.c ]", "[profile.a]", "[other]", "[profile.]", "[profile.default]",
                       "[profile.", "[", "]", "[[profile.x]]", "[profile.é]", "[profile.\u{7}]", "[profile.日本語]"];
        let keys = ["match_cwd", "cwd", "badge", "badge_color", "tab_color", "foreground", "background", "selection_background",
                    "selection_foreground", "bold_color", "color0", "color15", "color16", "cursor_style", "cursor_blink",
                    "cursor_color", "cursor_text", "font_size", "font", "term", "scrollback", "BACKGROUND", "Match_Cwd", "", "é", "=", "[", " "];
        let values = ["#112233", "default", "none", "~", "~/x", "/abs/../x//y/", "~user/x", "", "\"quoted\"", "\u{7f}\u{1b}[0m", "日本語",
                      "block", "bar", "beam", "on", "off", "4", "200", "-1", "NaN", "inf", "1e400", "#12345", "= = =", "[profile.z]",
                      "ééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééé"];
        for _ in 0..3000 {
            let mut text = String::new();
            for _ in 0..r.below(14) {
                match r.below(5) {
                    0 => text.push_str(r.pick(&headers)),
                    1 => text.push_str(&format!("{} = {}", r.pick(&keys), r.pick(&values))),
                    2 => text.push_str(&format!("{}={}", r.pick(&keys), r.pick(&values))),
                    3 => text.push_str(r.pick(&["# comment", "", "   ", "garbage", "\t", "\r", "\u{0}", "\u{feff}"])),
                    _ => { for _ in 0..r.below(20) { text.push(char::from_u32((r.next() % 0x3000) as u32).unwrap_or('?')); } }
                }
                text.push(if r.below(8) == 0 { '\r' } else { '\n' });
            }
            let home = if r.below(5) == 0 { None } else { Some(Path::new(HOME)) };
            let (c, w) = Config::parse_with_home(&text, home);
            // Structural invariants that must hold whatever the input was.
            let mut seen = Vec::new();
            for pr in &c.profiles {
                assert!(!pr.name.is_empty() && pr.name.len() <= 64, "{:?}", pr.name);
                assert!(!pr.name.contains(['[', ']']) && !pr.name.chars().any(char::is_control));
                assert!(!pr.name.eq_ignore_ascii_case("default") && !pr.name.eq_ignore_ascii_case("auto"));
                assert!(pr.badge.as_ref().is_none_or(|b| b.len() <= 64 && !b.chars().any(char::is_control)));
                assert!(pr.match_cwd.iter().chain(pr.cwd.iter()).all(|d| d.is_absolute() && normalize_lexical(d) == *d));
                assert!(pr.font_size.is_none_or(|f| (4.0..=200.0).contains(&f)));
                let lower = pr.name.to_ascii_lowercase();
                assert!(!seen.contains(&lower), "duplicate profile name {lower:?} kept as two profiles");
                seen.push(lower);
            }
            assert!(w.iter().all(|m| m.contains("line ")), "{w:?}");
            // The same text parses identically twice (pure function).
            assert_eq!(Config::parse_with_home(&text, home), (c, w));
        }
    }
}
