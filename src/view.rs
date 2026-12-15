//! AppKit window, view, input, and the event loop (libdispatch read source on the PTY fd).
//! Idle cost: zero — the process sleeps in the run loop until the PTY, a key,
//! or a window event wakes it.
use std::cell::{Cell as StdCell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::PathBuf;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_foundation::*;
use objc2_quartz_core::CAMetalLayer;

use crate::config::Profile;
use crate::gpu::{build_palette_from, pad_px, Gpu, Renderer, ViewParams};
use crate::pty::Pty;
use crate::term::{Cell, Hit, MouseMode, ProgressState, Term, INVERSE, UNDERLINE};

/// Minimum time between frames while output streams in (~125 fps). Input-driven redraws are never delayed.
const READ_BUDGET: std::time::Duration = std::time::Duration::from_millis(4);
/// How long after the last keypress/click a program may set the clipboard (OSC 52).
const OSC52_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);
/// Half-period of a blinking cursor.
const BLINK_MS: i64 = 530;
const MIN_FRAME: std::time::Duration = std::time::Duration::from_millis(8);
/// How long a synchronized update (DECSET 2026) may hold back drawing before we show the screen anyway.
const SYNC_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);
/// At most one desktop notification (OSC 9 / OSC 777) per this long.
const NOTIFY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
/// Drag auto-scroll tick (only runs while the mouse is held outside the text area).
const AUTOSCROLL_TICK_MS: i64 = 50;
const NOT_FOUND: usize = isize::MAX as usize;

type Pos = (u64, usize); // (stable row id, column)

/// Cmd+F search state. Hits use stable row ids, so they survive new output (until the next rescan).
#[derive(Default)]
struct Search {
    query: String,
    hits: Vec<Hit>,
    cur: usize,
}

#[derive(Clone, Copy)]
struct Selection {
    anchor: Pos,
    head: Pos,
    mode: u8, // 1 = cells, 2 = words, 3 = lines, 4 = rectangle
}

/// One terminal window (or tab): its grid, shell, renderer and view state.
struct Win {
    id: u64,
    term: Term,
    parser: vte::Parser,
    pty: Pty,
    rend: Renderer,
    window: Retained<NSWindow>,
    /// Kept alive here because NSWindow only holds its delegate weakly.
    _delegate: Retained<WinDelegate>,
    /// libdispatch read source on the PTY fd.
    src: *mut c_void,
    /// Drawable size in pixels, backing scale, cell size (px) and padding (px) at that scale.
    px: (f64, f64),
    scale: f64,
    cell: (usize, usize),
    pad: (f64, f64),
    // view state
    offset: usize,
    /// Font size in points for this window (Cmd +/- zoom).
    font_pt: f64,
    /// How the profile was chosen: following the directory, or pinned by the user / a program.
    profile_source: ProfileSource,
    /// Cmd +/- zoom relative to the profile's `font_size` (0 = follow the profile).
    zoom_offset: f64,
    /// Click-through container for the corner badge and the top accent strip.
    _overlay: Retained<OverlayView>,
    badge_label: Retained<NSTextField>,
    accent_bar: Retained<NSView>,
    /// `scrolled_total` and `offset` as of the last frame actually drawn. Mouse positions refer to
    /// what the user saw, so they map through these, not through newer unseen output.
    drawn: (u64, usize),
    search: Option<Search>,
    sel: Option<Selection>,
    anchor: Option<Pos>,
    /// The drag in progress started with Cmd+Option: select a rectangle.
    rect_drag: bool,
    scroll_acc: f64,
    /// Horizontal wheel remainder (points), like `scroll_acc`.
    scroll_acc_x: f64,
    mouse_btn: Option<u8>,
    /// Last cell reported for a drag or hover, so motion inside one cell sends nothing; and the
    /// mouse mode it was recorded under (a mode change forgets it).
    last_mouse_cell: Option<(usize, usize)>,
    last_mouse_mode: MouseMode,
    /// The Mac is being kept awake for this window (progress or Claude Code is working).
    keeping_awake: bool,
    /// When the last unfocused notification rang.
    last_notify: Option<std::time::Instant>,
    last_draw: std::time::Instant,
    /// When the user last sent input to the shell. OSC 52 writes are honored only shortly after.
    last_input: Option<std::time::Instant>,
    draw_pending: bool,
    /// A timer is waiting for the end of a synchronized update (see `SYNC_TIMEOUT`).
    sync_wait: bool,
    /// Blink phase of the cursor, and whether a blink timer is already scheduled.
    blink_on: bool,
    blink_pending: bool,
    /// Claude Code state read from the window title, and whether it finished while unseen.
    agent: AgentState,
    agent_unseen: bool,
    /// User-pinned window/tab title (Set Title…); overrides OSC 0/2 titles until reset.
    custom_title: Option<String>,
    /// 1-based position of this tab in its tab group (the Cmd+N shortcut), up to 9.
    tab_number: Option<usize>,
    /// Lines per tick while dragging past the top (+) or bottom (-) edge; 0 = off.
    autoscroll: i64,
    autoscroll_pending: bool,
    drag_col: usize,
    // IME
    marked: String,
    preedit: Vec<Cell>,
    /// Frames actually rendered (developer diagnostics).
    frames: u64,
    /// Drawable pool currently shrunk because the window is hidden.
    shrunk: bool,
    /// Bounded follow-up draw scheduled when a tab/window becomes active before occlusion/drawable catches up.
    show_retry_pending: bool,
    show_retries: u8,
}

/// How a window's profile was chosen (`.workflow/spec.md` §5.1).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ProfileSource {
    /// Follows the working directory (initial cwd and OSC 7 updates).
    Auto,
    /// An explicit choice: menu, `--profile`, `OSC 1337;SetProfile`, or a tab opened from a pinned tab.
    Pinned,
}

/// The font size in use for a profile's `base` size and the window's zoom offset. A zero offset
/// follows the profile as written (4..=200); a zoomed window stays within the 6..=72 rails.
fn effective_font_pt(base: f64, zoom_offset: f64) -> f64 {
    if zoom_offset == 0.0 { base } else { (base + zoom_offset).clamp(6.0, 72.0) }
}

/// One Cmd+ / Cmd- step: `Some((new_pt, new_zoom_offset))`, or `None` when the press is blocked at a
/// rail or would move the wrong way (Cmd+ never shrinks an 80pt profile to 72pt).
fn zoom_next(current_pt: f64, theme_base: f64, delta: f64) -> Option<(f64, f64)> {
    let candidate = (current_pt + delta).clamp(6.0, 72.0);
    if (delta > 0.0 && candidate <= current_pt) || (delta < 0.0 && candidate >= current_pt) { return None; }
    Some((candidate, candidate - theme_base))
}

/// An sRGB `#rrggbb` color, so AppKit accents match the Metal output.
fn rgb_to_nscolor(rgb: u32, alpha: f64) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(
        ((rgb >> 16) & 255) as f64 / 255.0, ((rgb >> 8) & 255) as f64 / 255.0, (rgb & 255) as f64 / 255.0, alpha)
}

thread_local! {
    static WINS: RefCell<HashMap<u64, Win>> = RefCell::new(HashMap::new());
    static GPU: RefCell<Option<Gpu>> = const { RefCell::new(None) };
    /// Windows that are already closing (so quitting after the last one doesn't ask again).
    static CLOSING: RefCell<std::collections::HashSet<u64>> = RefCell::new(std::collections::HashSet::new());
    static NEXT_ID: StdCell<u64> = const { StdCell::new(1) };
}

fn with_win<R>(id: u64, f: impl FnOnce(&mut Win) -> R) -> Option<R> {
    WINS.with(|w| w.try_borrow_mut().ok().and_then(|mut m| m.get_mut(&id).map(f)))
}

/// Whether to ask, given the setting and the program running in the terminal (if any).
fn should_confirm(mode: crate::config::Confirm, job: Option<&str>) -> bool {
    use crate::config::Confirm::*;
    match mode { Always => true, Running => job.is_some(), Never => false }
}

/// Modal Cancel / action prompt. Cancel is the default (Return), so a reflexive key press or
/// a second Cmd+W never confirms by accident.
fn ask(mtm: MainThreadMarker, message: &str, info: &str, action: &str) -> bool {
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(message));
    alert.setInformativeText(&NSString::from_str(info));
    alert.addButtonWithTitle(ns_string!("Cancel"));
    alert.addButtonWithTitle(&NSString::from_str(action));
    alert.runModal() == NSAlertSecondButtonReturn
}

fn with_gpu<R>(f: impl FnOnce(&mut Gpu) -> R) -> Option<R> {
    GPU.with(|g| g.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

/// Id of the window whose content view is a TermView.
fn win_id_of(window: &NSWindow) -> Option<u64> {
    let v = window.contentView()?;
    v.downcast_ref::<TermView>().map(|t| t.ivars().id.get())
}

/// Number the tabs of every window group 1..9 (the Cmd+N shortcut shown on each tab). Call after
/// tabs open, close, or may have been reordered; never from inside `with_win`.
fn refresh_tab_numbers(mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    let closing = CLOSING.with(|c| c.borrow().clone());
    let live = |w: &NSWindow| win_id_of(w).is_some_and(|i| !closing.contains(&i));
    for w in app.windows().iter() {
        let Some(id) = win_id_of(&w).filter(|_| live(&w)) else { continue };
        let group: Vec<Retained<NSWindow>> = match w.tabGroup() {
            Some(g) => g.windows().iter().filter(|x| live(x)).collect(),
            None => vec![w.clone()],
        };
        let pos = group.iter().position(|x| std::ptr::eq(&**x, &*w));
        // A lone window has no tab bar: no number.
        let n = pos.filter(|&i| i < 9 && group.len() > 1).map(|i| i + 1);
        with_win(id, |win| win.set_tab_number(n));
    }
}

/// The terminal window actions should apply to: key, else main, else frontmost (z-order)
/// non-minimized, else any.
fn reference_window(app: &NSApplication) -> Option<Retained<NSWindow>> {
    let key = app.keyWindow().filter(|w| win_id_of(w).is_some());
    let main = app.mainWindow().filter(|w| win_id_of(w).is_some());
    let tup = |w: &Retained<NSWindow>| win_id_of(w).map(|i| (i, w.isMiniaturized()));
    let ordered_wins: Vec<Retained<NSWindow>> = NSWindow::windowNumbersWithOptions(NSWindowNumberListOptions::empty(), app.mtm())
        .map(|nums| nums.iter().filter_map(|n| app.windowWithWindowNumber(n.integerValue())).collect())
        .unwrap_or_default();
    let ordered: Vec<(u64, bool)> = ordered_wins.iter().filter_map(tup).collect();
    let all_wins: Vec<Retained<NSWindow>> = app.windows().iter().collect();
    let all: Vec<(u64, bool)> = all_wins.iter().filter_map(tup).collect();
    let id = pick_reference_id(key.as_ref().and_then(|w| win_id_of(w)), main.as_ref().and_then(|w| win_id_of(w)), &ordered, &all)?;
    key.into_iter().chain(main).chain(ordered_wins).chain(all_wins).find(|w| win_id_of(w) == Some(id))
}

/// Context handed to a PTY read source; freed by its cancel handler.
struct SrcCtx { id: u64, fd: i32 }

// ---- libdispatch (raw FFI; avoids blocks) ----
unsafe extern "C" {
    static _dispatch_source_type_read: c_void;
    static _dispatch_main_q: c_void;
    fn dispatch_source_create(ty: *const c_void, handle: usize, mask: usize, queue: *const c_void) -> *mut c_void;
    fn dispatch_source_set_event_handler_f(src: *mut c_void, handler: extern "C" fn(*mut c_void));
    fn dispatch_source_set_cancel_handler_f(src: *mut c_void, handler: extern "C" fn(*mut c_void));
    fn dispatch_source_cancel(src: *mut c_void);
    fn dispatch_set_context(obj: *mut c_void, ctx: *mut c_void);
    fn dispatch_resume(obj: *mut c_void);
    fn dispatch_release(obj: *mut c_void);
    fn dispatch_time(when: u64, delta: i64) -> u64;
    fn dispatch_after_f(when: u64, queue: *const c_void, ctx: *mut c_void, work: extern "C" fn(*mut c_void));
    fn dispatch_async_f(queue: *const c_void, ctx: *mut c_void, work: extern "C" fn(*mut c_void));
}

extern "C" fn on_pty_readable(ctx: *mut c_void) {
    let id = unsafe { (*(ctx as *const SrcCtx)).id };
    let mut buf = [0u8; 64 * 1024];
    let dead = with_win(id, |st| {
        let mut dead = false;
        let before = st.term.scrolled_total;
        // Drain until the PTY would block so a flood costs one render per frame, not one per
        // 1 KB read. The time budget keeps input/resize events responsive under `yes`; the
        // dispatch source is level-triggered, so any leftover refires.
        let start = std::time::Instant::now();
        loop {
            match st.pty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => st.parser.advance(&mut st.term, &buf[..n]),
                Err(_) => { dead = true; break; }
            }
            if start.elapsed() >= READ_BUDGET { break; }
        }
        // Snapshot scroll growth from this read before `apply_profile` can refit/reflow the grid.
        let read_scrolled = st.term.scrolled_total.saturating_sub(before) as usize;
        // Profile changes first (their `DECSET 2031` reply and any refit are part of this read's single
        // flush and redraw below): an explicit `SetProfile` pins, so it also beats an OSC 7 from the same read.
        let cfg = crate::config::get();
        if let Some(req) = st.term.profile_request.take() {
            use crate::term::ProfileRequest;
            match req {
                ProfileRequest::Auto => {
                    let cwd = st.effective_cwd();
                    let p = cwd.as_deref().and_then(|d| cfg.match_profile_for_cwd(d));
                    st.apply_profile(p, ProfileSource::Auto, false);
                }
                ProfileRequest::Default => st.apply_profile(None, ProfileSource::Pinned, false),
                ProfileRequest::Named(name) => {
                    if let Some(p) = cfg.profile_by_name(&name) { st.apply_profile(Some(p), ProfileSource::Pinned, false); }
                }
            }
        }
        if std::mem::take(&mut st.term.cwd_dirty) && st.profile_source == ProfileSource::Auto {
            if let Some(cwd) = st.term.cwd.clone() {
                st.apply_profile(cfg.match_profile_for_cwd(&cwd), ProfileSource::Auto, false);
            }
        }
        if !st.term.reply.is_empty() {
            let r = std::mem::take(&mut st.term.reply);
            let _ = st.pty.write_all(&r);
        }
        if std::mem::take(&mut st.term.bell) { ring_bell(); }
        if st.term.mouse != st.last_mouse_mode { st.last_mouse_mode = st.term.mouse; st.last_mouse_cell = None; }
        // OSC 9 / OSC 777 notification: only when you are not looking at this window, and not more
        // than once in a while. The bell sound and Dock bounce are the notification.
        if st.term.notification.take().is_some() && crate::config::get().notifications
            && st.last_notify.is_none_or(|t| t.elapsed() >= NOTIFY_INTERVAL) {
            let away = MainThreadMarker::new().is_none_or(|mtm| !NSApplication::sharedApplication(mtm).isActive())
                || !st.window.isKeyWindow();
            if away { st.last_notify = Some(std::time::Instant::now()); alert_user(); }
        }
        if let Some(text) = st.term.clipboard.take() {
            // OSC 52 write: only right after user input, so `cat file` can't clobber the clipboard.
            if st.last_input.is_some_and(|t| t.elapsed() < OSC52_WINDOW) {
                let pb = NSPasteboard::generalPasteboard();
                pb.clearContents();
                unsafe { pb.setString_forType(&NSString::from_str(&text), NSPasteboardTypeString) };
            }
        }
        if st.offset > 0 {
            // Keep the scrolled-back view anchored to the same content.
            st.offset = (st.offset + read_scrolled).min(st.term.scrollback.len());
            st.term.mark_all_dirty();
        }
        if dead { Some(st.window.clone()) } else { st.request_redraw(); None }
    });
    // The shell exited: close just this window/tab (outside the borrow; close calls back into us).
    if let Some(Some(window)) = dead { window.close(); }
}

/// Source cancel handler: the only place the PTY fd is closed once a source owns it.
/// BEL: the system alert sound, and a dock bounce when the app is in the background. At most
/// five a second, so `cat` of a binary file doesn't buzz for minutes.
fn ring_bell() {
    thread_local! { static LAST: StdCell<Option<std::time::Instant>> = const { StdCell::new(None) }; }
    let now = std::time::Instant::now();
    if LAST.get().is_some_and(|t| now.duration_since(t) < std::time::Duration::from_millis(200)) { return; }
    LAST.set(Some(now));
    alert_user();
}

/// The alert itself: system sound, plus a Dock bounce when the app is in the background.
fn alert_user() {
    unsafe extern "C" { fn NSBeep(); }
    unsafe { NSBeep() };
    if let Some(mtm) = MainThreadMarker::new() {
        let app = NSApplication::sharedApplication(mtm);
        if !app.isActive() { app.requestUserAttention(NSRequestUserAttentionType::InformationalRequest); }
    }
}

extern "C" fn on_pty_cancel(ctx: *mut c_void) {
    let b = unsafe { Box::from_raw(ctx as *mut SrcCtx) };
    unsafe { libc::close(b.fd) };
}

extern "C" fn on_autoscroll_tick(ctx: *mut c_void) {
    with_win(ctx as u64, |st| { st.autoscroll_pending = false; st.autoscroll_tick(); });
}

extern "C" fn on_blink_tick(ctx: *mut c_void) {
    with_win(ctx as u64, |st| {
        st.blink_pending = false;
        let active = st.cursor_look().1 && st.window.isKeyWindow();
        st.blink_on = if active { !st.blink_on } else { true };
        st.redraw(); // reschedules the next tick while still active
    });
}

/// Bounded follow-up after a tab/window was shown but occlusionState, layout, or nextDrawable
/// had not caught up yet. Stops immediately once a frame presents (or after 4 attempts).
extern "C" fn on_show_retry(ctx: *mut c_void) {
    with_win(ctx as u64, |st| {
        st.show_retry_pending = false;
        if !st.window.isVisible() {
            st.show_retries = 0;
            return;
        }
        let force = st.window.isKeyWindow();
        if !st.redraw_inner(force) {
            st.schedule_show_retry();
        }
    });
}

extern "C" fn on_sync_deadline(ctx: *mut c_void) {
    with_win(ctx as u64, |st| { st.sync_wait = false; st.request_redraw(); });
}

extern "C" fn on_deferred_draw(ctx: *mut c_void) {
    with_win(ctx as u64, |st| { st.draw_pending = false; st.redraw(); });
}

/// Runs after windowWillClose returns, so the Win is never dropped inside its own delegate call.
extern "C" fn on_remove_win(ctx: *mut c_void) {
    CLOSING.with(|c| c.borrow_mut().remove(&(ctx as u64)));
    let w = WINS.with(|m| m.borrow_mut().remove(&(ctx as u64)));
    drop(w);
    if let Some(mtm) = MainThreadMarker::new() { refresh_tab_numbers(mtm); }
}

fn is_ctl_only(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| (c as u32) < 0x20 || c as u32 == 0x7f)
}

/// Map AppKit's private-use function-key characters to terminal sequences.
fn special_key(c: char, app_cursor: bool, shift: bool) -> Option<&'static [u8]> {
    let cur = |n: u8| -> &'static [u8] {
        match (n, app_cursor) {
            (b'A', false) => b"\x1b[A", (b'B', false) => b"\x1b[B", (b'C', false) => b"\x1b[C", (b'D', false) => b"\x1b[D",
            (b'A', true) => b"\x1bOA", (b'B', true) => b"\x1bOB", (b'C', true) => b"\x1bOC", _ => b"\x1bOD",
        }
    };
    Some(match c {
        '\u{F700}' => cur(b'A'), '\u{F701}' => cur(b'B'), '\u{F703}' => cur(b'C'), '\u{F702}' => cur(b'D'),
        '\u{F728}' => b"\x1b[3~",
        '\u{F729}' => if app_cursor { b"\x1bOH" } else { b"\x1b[H" },
        '\u{F72B}' => if app_cursor { b"\x1bOF" } else { b"\x1b[F" },
        '\u{F72C}' => b"\x1b[5~", '\u{F72D}' => b"\x1b[6~",
        '\u{F704}' => b"\x1bOP", '\u{F705}' => b"\x1bOQ", '\u{F706}' => b"\x1bOR", '\u{F707}' => b"\x1bOS",
        '\u{F708}' => b"\x1b[15~", '\u{F709}' => b"\x1b[17~", '\u{F70A}' => b"\x1b[18~", '\u{F70B}' => b"\x1b[19~",
        '\u{F70C}' => b"\x1b[20~", '\u{F70D}' => b"\x1b[21~", '\u{F70E}' => b"\x1b[23~", '\u{F70F}' => b"\x1b[24~",
        '\u{19}' if shift => b"\x1b[Z",
        _ => return None,
    })
}

/// xterm's modifier parameter for `CSI 1;m X` / `CSI n;m ~`: 1 + shift(1) + alt(2) + ctrl(4).
fn modifier_param(shift: bool, alt: bool, ctrl: bool) -> u8 {
    1 + shift as u8 + 2 * alt as u8 + 4 * ctrl as u8
}

/// The xterm sequence for a function/arrow key held with Shift, Option or Control.
/// `m` comes from `modifier_param` and is above 1; Shift+Tab is handled by `special_key`.
fn modified_key(c: char, m: u8) -> Option<Vec<u8>> {
    let ss = |fin: char| format!("\x1b[1;{m}{fin}");
    let tilde = |n: u8| format!("\x1b[{n};{m}~");
    Some(match c {
        '\u{F700}' => ss('A'), '\u{F701}' => ss('B'), '\u{F703}' => ss('C'), '\u{F702}' => ss('D'),
        '\u{F729}' => ss('H'), '\u{F72B}' => ss('F'),
        '\u{F728}' => tilde(3), '\u{F72C}' => tilde(5), '\u{F72D}' => tilde(6),
        '\u{F704}' => ss('P'), '\u{F705}' => ss('Q'), '\u{F706}' => ss('R'), '\u{F707}' => ss('S'),
        '\u{F708}' => tilde(15), '\u{F709}' => tilde(17), '\u{F70A}' => tilde(18), '\u{F70B}' => tilde(19),
        '\u{F70C}' => tilde(20), '\u{F70D}' => tilde(21), '\u{F70E}' => tilde(23), '\u{F70F}' => tilde(24),
        _ => return None,
    }.into_bytes())
}

impl Win {
    /// Redraw now, or coalesce into one deferred frame if we drew very recently.
    fn request_redraw(&mut self) {
        // Synchronized update: the program is mid-frame, so keep showing the last complete one.
        if let Some(t) = self.term.sync_since {
            if t.elapsed() < SYNC_TIMEOUT {
                if !self.sync_wait {
                    self.sync_wait = true;
                    let wait = (SYNC_TIMEOUT - t.elapsed()).as_nanos() as i64;
                    unsafe { dispatch_after_f(dispatch_time(0, wait), &_dispatch_main_q, self.id as *mut c_void, on_sync_deadline); }
                }
                return;
            }
            self.term.sync_since = None; // the program never ended it
        }
        let since = self.last_draw.elapsed();
        if since >= MIN_FRAME { self.redraw(); return; }
        if self.draw_pending { return; }
        self.draw_pending = true;
        let wait = (MIN_FRAME - since).as_nanos() as i64;
        unsafe { dispatch_after_f(dispatch_time(0, wait), &_dispatch_main_q, self.id as *mut c_void, on_deferred_draw); }
    }

    /// Show the custom title if set, else the OSC title, on the window and its tab; the agent
    /// state always comes from the OSC title.
    fn apply_title(&mut self) {
        let (title, tab, state) = resolve_window_title(self.custom_title.as_deref(), self.term.title.as_deref());
        self.window.setTitle(&NSString::from_str(&title));
        self.window.tab().setTitle(Some(&NSString::from_str(&tab)));
        self.set_agent(state);
    }

    /// Record Claude Code's state and show it as a colored dot on the tab: orange while it works,
    /// green once it finished in a tab you weren't looking at (cleared when you switch to it).
    fn set_agent(&mut self, state: AgentState) {
        let before = (self.agent, self.agent_unseen);
        if self.agent == AgentState::Working && state == AgentState::Idle && !self.window.isKeyWindow() {
            self.agent_unseen = true;
        }
        if state == AgentState::Working || state == AgentState::None { self.agent_unseen = false; }
        self.agent = state;
        self.sync_keep_awake();
        if before != (self.agent, self.agent_unseen) { self.update_agent_dot(); }
    }

    /// Is something running in this window that should keep the Mac awake? An explicit progress
    /// report (OSC 9;4) wins over the Claude Code spinner in the title.
    fn working(&self) -> bool {
        match self.term.progress {
            ProgressState::Normal(_) | ProgressState::Indeterminate => true,
            ProgressState::Error(_) | ProgressState::Paused(_) => false,
            ProgressState::None => self.agent == AgentState::Working,
        }
    }

    /// Hold or release this window's single claim on "no idle sleep" when `working()` changed.
    fn sync_keep_awake(&mut self) {
        let want = self.working();
        if want != self.keeping_awake {
            keep_awake_adjust(if want { 1 } else { -1 });
            self.keeping_awake = want;
        }
    }

    /// Rebuild the tab's accessory: a small status dot (Claude Code) and the Cmd+N shortcut hint.
    fn update_agent_dot(&mut self) {
        let Some(mtm) = MainThreadMarker::new() else { return };
        let (color, tip) = match (self.term.progress, self.agent, self.agent_unseen) {
            (ProgressState::Normal(_) | ProgressState::Indeterminate, ..) => (Some(NSColor::systemOrangeColor()), "Working"),
            (ProgressState::Error(_), ..) => (Some(NSColor::systemRedColor()), "Failed"),
            (ProgressState::Paused(_), ..) => (Some(NSColor::systemYellowColor()), "Paused"),
            (ProgressState::None, AgentState::Working, _) => (Some(NSColor::systemOrangeColor()), "Claude: working"),
            (ProgressState::None, _, true) => (Some(NSColor::systemGreenColor()), "Claude: finished"),
            _ => (None, ""),
        };
        let tab = self.window.tab();
        let mut views: Vec<Retained<NSView>> = Vec::new();
        if let Some(rgb) = self.term.theme.tab_color {
            // The profile's accent: a thin vertical pill, so it never reads as the round status dot.
            let pill = NSView::new(mtm);
            pill.setWantsLayer(true);
            if let Some(layer) = pill.layer() {
                layer.setCornerRadius(1.5);
                layer.setBackgroundColor(Some(&rgb_to_nscolor(rgb, 1.0).CGColor()));
            }
            pill.setTranslatesAutoresizingMaskIntoConstraints(false);
            NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
                pill.widthAnchor().constraintEqualToConstant(3.0),
                pill.heightAnchor().constraintEqualToConstant(11.0),
            ]));
            views.push(pill);
        }
        if let Some(c) = &color {
            // A drawn circle, not a "●" glyph: a glyph sits wherever its font's line box puts it,
            // which reads as off-center next to the title and the hint.
            let dot = NSView::new(mtm);
            dot.setWantsLayer(true);
            if let Some(layer) = dot.layer() {
                layer.setCornerRadius(3.0);
                layer.setBackgroundColor(Some(&c.CGColor()));
            }
            dot.setTranslatesAutoresizingMaskIntoConstraints(false);
            NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
                dot.widthAnchor().constraintEqualToConstant(6.0),
                dot.heightAnchor().constraintEqualToConstant(6.0),
            ]));
            views.push(dot);
        }
        if let Some(n) = self.tab_number {
            let font = NSFont::monospacedDigitSystemFontOfSize_weight(10.0, unsafe { NSFontWeightRegular });
            let hint = NSTextField::labelWithString(&NSString::from_str(&format!("\u{2318}{n}")), mtm);
            // Quieter than the title, so the hint doesn't pull the tab's visual weight to the right.
            hint.setTextColor(Some(&NSColor::secondaryLabelColor().colorWithAlphaComponent(0.8)));
            hint.setFont(Some(&font));
            // A label centers its line box (ascender..descender), but the glyphs (⌘ and digits) are
            // cap-height tall and sit low in it. Shift the label so the caps' midline is the center.
            let line_mid = (font.ascender() + font.descender()) / 2.0;
            let dy = ((line_mid - font.capHeight() / 2.0) * 2.0).round() / 2.0; // snap to device pixels
            hint.setTranslatesAutoresizingMaskIntoConstraints(false);
            let wrap = NSView::new(mtm);
            wrap.setTranslatesAutoresizingMaskIntoConstraints(false);
            wrap.addSubview(&hint);
            NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
                hint.leadingAnchor().constraintEqualToAnchor(&wrap.leadingAnchor()),
                hint.trailingAnchor().constraintEqualToAnchor(&wrap.trailingAnchor()),
                hint.centerYAnchor().constraintEqualToAnchor_constant(&wrap.centerYAnchor(), dy),
                wrap.heightAnchor().constraintEqualToAnchor(&hint.heightAnchor()),
            ]));
            views.push(wrap);
        }
        if views.is_empty() {
            tab.setAccessoryView(None);
        } else {
            let stack = NSStackView::stackViewWithViews(&NSArray::from_retained_slice(&views), mtm);
            stack.setSpacing(4.0);
            stack.setAlignment(NSLayoutAttribute::CenterY);
            tab.setAccessoryView(Some(&stack));
        }
        // The status tooltip wins while a status dot is shown; else name the profile.
        let tip = match (&color, &self.term.theme.profile_name) {
            (Some(_), _) => Some(NSString::from_str(tip)),
            (None, Some(name)) => Some(NSString::from_str(&format!("Profile: {name}"))),
            (None, None) => None,
        };
        tab.setToolTip(tip.as_deref());
    }

    /// The directory Auto profile matching looks at: the shell's OSC 7 report, else the OS, else `$HOME`.
    fn effective_cwd(&self) -> Option<PathBuf> {
        self.term.cwd.clone()
            .or_else(|| self.pty.cwd())
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
    }

    /// Show the profile's badge in the corner (hidden while the Find bar occupies the top row).
    fn update_badge(&self) {
        let t = &self.term.theme;
        match (&t.badge, self.search.is_some()) {
            (Some(text), false) => {
                self.badge_label.setStringValue(&NSString::from_str(text));
                self.badge_label.setTextColor(Some(&rgb_to_nscolor(t.badge_color.unwrap_or(t.foreground), 0.16)));
                self.badge_label.setHidden(false);
            }
            _ => self.badge_label.setHidden(true),
        }
    }

    /// The thin strip along the top edge in the profile's `tab_color` (needs top padding to sit in).
    fn update_accent_bar(&self) {
        let rgb = self.term.theme.tab_color.filter(|_| crate::config::get().padding_y > 0.0);
        match (rgb, self.accent_bar.layer()) {
            (Some(rgb), Some(layer)) => {
                layer.setBackgroundColor(Some(&rgb_to_nscolor(rgb, 0.85).CGColor()));
                self.accent_bar.setHidden(false);
            }
            _ => self.accent_bar.setHidden(true),
        }
    }

    /// Switch this window's look to `profile` (None = the global one). `flush_and_redraw` is true for
    /// user actions (menu); the PTY path leaves the flush and the single redraw to `on_pty_readable`.
    fn apply_profile(&mut self, profile: Option<&Profile>, source: ProfileSource, flush_and_redraw: bool) {
        self.profile_source = source;
        let new_theme = crate::config::get().resolve_theme(profile);
        if new_theme == self.term.theme { return; }
        let old_pt = self.font_pt;
        self.term.apply_theme(new_theme);
        self.font_pt = effective_font_pt(self.term.theme.font_size, self.zoom_offset);
        self.update_badge();
        self.update_accent_bar();
        self.update_agent_dot();
        self.ensure_blink();
        if self.font_pt != old_pt {
            let (w, h, scale) = self.live_geometry().unwrap_or((self.px.0 / self.scale, self.px.1 / self.scale, self.scale));
            if flush_and_redraw { self.resize(w, h, scale); } else { self.refit(w, h, scale); }
        }
        if flush_and_redraw {
            if !self.term.reply.is_empty() {
                let r = std::mem::take(&mut self.term.reply);
                let _ = self.pty.write_all(&r);
            }
            if self.font_pt == old_pt { self.request_redraw(); }
        }
    }

    fn set_tab_number(&mut self, n: Option<usize>) {
        if self.tab_number != n {
            self.tab_number = n;
            self.update_agent_dot();
        }
    }

    /// Cursor shape and whether it blinks: the program's DECSCUSR request, else the config.
    fn cursor_look(&self) -> (crate::config::CursorShape, bool) {
        self.term.cursor_override.unwrap_or((self.term.theme.cursor_style, self.term.theme.cursor_blink))
    }

    /// Blinking is the only thing that uses a timer: it runs only while this window is focused,
    /// visible and set to blink, and stops by itself otherwise.
    fn ensure_blink(&mut self) {
        if self.blink_pending || !self.cursor_look().1 || !self.window.isKeyWindow()
            || !self.window.occlusionState().contains(NSWindowOcclusionState::Visible) { return; }
        self.blink_pending = true;
        unsafe { dispatch_after_f(dispatch_time(0, BLINK_MS * 1_000_000), &_dispatch_main_q, self.id as *mut c_void, on_blink_tick); }
    }

    fn redraw(&mut self) { self.redraw_inner(false); }

    /// Schedule a bounded retry (0ms on first turn, then 16ms up to 4 attempts total) when a
    /// newly shown tab/window hasn't finished updating occlusionState, bounds, or Metal drawables.
    fn schedule_show_retry(&mut self) {
        if self.show_retry_pending || self.show_retries >= 4 { return; }
        self.show_retry_pending = true;
        self.show_retries += 1;
        if self.show_retries == 1 {
            unsafe { dispatch_async_f(&_dispatch_main_q, self.id as *mut c_void, on_show_retry); }
        } else {
            unsafe { dispatch_after_f(dispatch_time(0, 16_000_000), &_dispatch_main_q, self.id as *mut c_void, on_show_retry); }
        }
    }

    /// Live content view size (points) and backing scale factor, ignoring transient degenerate frames.
    fn live_geometry(&self) -> Option<(f64, f64, f64)> {
        let view = self.window.contentView()?;
        let s = view.bounds().size;
        let scale = self.window.backingScaleFactor();
        if s.width >= 1.0 && s.height >= 1.0 && scale > 0.0 { Some((s.width, s.height, scale)) } else { None }
    }

    /// Reconcile `Win`'s pixel size, backing scale, grid, and `CAMetalLayer` with the live view.
    /// Guarantees rendered pixels and mouse coordinates stay 1:1 after tab switches, tab bar changes,
    /// hidden resizes, or display scale transitions. Returns `true` if anything drifted.
    fn sync_geometry(&mut self) -> bool {
        let Some((w, h, scale)) = self.live_geometry() else { return false };
        if geometry_needs_refit(self.px, self.scale, (w, h), scale).is_some() {
            self.refit(w, h, scale);
            return true;
        }
        let mut drifted = false;
        if self.rend.layer.contentsScale() != self.scale {
            self.rend.layer.setContentsScale(self.scale);
            drifted = true;
        }
        if !self.shrunk {
            let want = NSSize::new(self.px.0, self.px.1);
            if self.rend.layer.drawableSize() != want {
                self.rend.layer.setDrawableSize(want);
                self.term.mark_all_dirty();
                drifted = true;
            }
        }
        drifted
    }

    /// Redraw because the window just became key/main, resized, changed screens, or changed occlusion.
    fn redraw_on_show(&mut self) {
        self.show_retries = 0;
        let force = self.window.isKeyWindow() && self.window.isVisible();
        let presented = self.redraw_inner(force);
        if !presented {
            if self.window.isVisible() { self.schedule_show_retry(); }
        } else if force && !self.window.occlusionState().contains(NSWindowOcclusionState::Visible) {
            // AppKit may still finish tab-switch layout/backing updates on the next turn; check once.
            self.show_retries = 3;
            self.schedule_show_retry();
        }
    }

    fn redraw_inner(&mut self, force: bool) -> bool {
        self.last_draw = std::time::Instant::now();
        self.ensure_blink();
        // Before `set_agent` below can release the claim: did this window count as working so far?
        let was_awake = self.keeping_awake;
        if self.term.title_dirty {
            self.term.title_dirty = false;
            self.apply_title();
        }
        // OSC 9;4 progress changed (or was cleared by a prompt mark, RIS, leaving the alt screen).
        if std::mem::take(&mut self.term.progress_dirty) {
            // Work that ended while you were elsewhere leaves a green dot until you look.
            if was_awake && !self.working() && self.term.progress == ProgressState::None && !self.window.isKeyWindow() {
                self.agent_unseen = true;
            }
            self.sync_keep_awake();
            self.update_agent_dot();
        }
        // A hidden tab or minimized window isn't drawn: nothing would show it, and the rows stay
        // dirty so the next visible frame catches up. (Output keeps being parsed.)
        let visible = self.window.occlusionState().contains(NSWindowOcclusionState::Visible);
        if !visible && !(force && self.window.isVisible()) {
            // A hidden tab shouldn't pin two full-size screen buffers: shrink its drawable pool to
            // 1x1 (acquiring one drawable makes the layer reallocate). Never shrink the key window
            // (occlusionState can lag briefly during a native tab switch).
            if !self.window.isKeyWindow() && !self.shrunk && self.frames > 0 {
                self.shrunk = true;
                self.rend.layer.setDrawableSize(NSSize::new(1.0, 1.0));
                drop(self.rend.layer.nextDrawable());
            }
            return false;
        }
        // Always sync against live view bounds & backing scale before acquiring a drawable so a
        // hidden resize, tab bar appearance, or display change can never stretch/blur glyphs.
        self.sync_geometry();
        let want_size = NSSize::new(self.px.0, self.px.1);
        if self.shrunk || self.rend.layer.drawableSize() != want_size || self.rend.layer.contentsScale() != self.scale {
            self.rend.layer.setContentsScale(self.scale);
            self.rend.layer.setDrawableSize(want_size);
            self.term.mark_all_dirty();
        }
        self.offset = self.offset.min(self.term.scrollback.len());
        let bar = self.search_bar();
        let (hits, cur_hit): (&[Hit], _) = match &self.search {
            Some(sr) => (&sr.hits, (!sr.hits.is_empty()).then_some(sr.cur)),
            None => (&[], None),
        };
        // Render needs &mut Term and the other fields at once; split the borrow.
        let vp = ViewParams {
            offset: self.offset,
            sel: self.sel.as_ref().map(|s| sel_range(&self.term, s)),
            sel_rect: self.sel.is_some_and(|s| s.mode == 4),
            preedit: &self.preedit,
            hits, cur_hit, bar: &bar, font_pt: self.font_pt,
            cursor_shape: self.cursor_look().0, cursor_on: !self.cursor_look().1 || self.blink_on,
        };
        let (rend, term, px, scale) = (&mut self.rend, &mut self.term, self.px, self.scale);
        let presented = with_gpu(|g| g.render(rend, term, px, scale, &vp)).unwrap_or(false);
        if presented {
            self.shrunk = false;
            self.show_retries = 0;
            self.drawn = (self.term.scrolled_total, self.offset);
            self.frames += 1;
        } else {
            // Drawable wasn't ready or had a stale size: keep `drawn` and `shrunk` honest and retry.
            self.term.mark_all_dirty();
            self.schedule_show_retry();
        }
        // Stamp the END of the frame: render blocks on the display (nextDrawable), and counting
        // that time would let the next frame start immediately, so a flood would never get a
        // stretch of unblocked draining and the child would stall on a full PTY buffer.
        self.last_draw = std::time::Instant::now();
        presented
    }

    fn sel_range(&self, s: &Selection) -> (Pos, Pos) { sel_range(&self.term, s) }

    fn resize(&mut self, w: f64, h: f64, scale: f64) {
        self.refit(w, h, scale);
        self.redraw();
    }

    /// Everything a size, scale or font change needs except drawing: cell size, grid, `TIOCSWINSZ`.
    fn refit(&mut self, w: f64, h: f64, scale: f64) {
        if scale != self.scale { self.term.mark_all_dirty(); }
        self.scale = scale;
        self.cell = with_gpu(|g| g.cell_px(scale, self.font_pt)).unwrap_or(self.cell);
        self.pad = pad_px(scale);
        self.rend.layer.setContentsScale(scale);
        self.px = ((w * scale).max(1.0).round(), (h * scale).max(1.0).round());
        if !self.shrunk { self.rend.layer.setDrawableSize(NSSize::new(self.px.0, self.px.1)); }
        let (cw, ch) = self.cell;
        let pad = self.pad;
        let cols = (((self.px.0 - 2.0 * pad.0).max(0.0) as usize) / cw).max(2);
        let rows = (((self.px.1 - 2.0 * pad.1).max(0.0) as usize) / ch).max(1);
        let cell_changed = self.term.cell_px != self.cell;
        self.term.cell_px = self.cell;
        let grid_changed = cols != self.term.cols || rows != self.term.rows;
        if grid_changed {
            self.term.resize(cols, rows);
            self.sel = None;
            self.rescan(0);
        }
        // Zoom and a move between displays change the cell size without changing the grid; the
        // child's TIOCGWINSZ pixel size and `CSI 14 t` must follow either way.
        if grid_changed || cell_changed {
            let (xpx, ypx) = pixel_size(cols, rows, self.cell);
            self.pty.resize(cols as u16, rows as u16, xpx, ypx);
        }
        self.term.mark_all_dirty();
    }

    // ---- zoom, clear, select all ----
    /// Cmd +/-/0: change this window's font size (`None` = reset) and refit the grid.
    fn zoom(&mut self, delta: Option<f64>) {
        let base = self.term.theme.font_size;
        let pt = match delta {
            Some(d) => {
                let Some((pt, offset)) = zoom_next(self.font_pt, base, d) else { return };
                self.zoom_offset = offset;
                pt
            }
            None => { self.zoom_offset = 0.0; base }
        };
        if pt == self.font_pt { return; }
        self.font_pt = pt;
        let (w, h, scale) = self.live_geometry().unwrap_or((self.px.0 / self.scale, self.px.1 / self.scale, self.scale));
        self.resize(w, h, scale);
    }

    /// Cmd+K: clear scrollback and screen, keeping the current prompt.
    fn clear_buffer(&mut self) {
        if self.term.on_alt { return; }
        self.term.clear_buffer();
        self.offset = 0;
        self.sel = None;
        self.anchor = None;
        self.rescan(0);
        self.dirty_redraw();
    }

    /// Cmd+A: select all text, scrollback included.
    fn select_all(&mut self) {
        if self.search.is_some() { return; }
        let (anchor, head) = self.term.content_range();
        self.sel = Some(Selection { anchor, head, mode: 1 });
        self.dirty_redraw();
    }

    // ---- prompt navigation (Cmd+Up / Cmd+Down, needs shell integration marks) ----
    fn jump_prompt(&mut self, dir: i32) {
        if self.term.on_alt { return; }
        self.sel = None; // navigating away from the selection (e.g. after copying it) drops it
        let sb = self.term.scrollback.len() as i64;
        let base = self.term.scrolled_total as i64 - sb;
        let top_id = (self.term.scrolled_total - self.offset as u64) as u64;
        match self.term.prompt_from(top_id, dir) {
            Some(id) => {
                let line = id as i64 - base;
                self.offset = (sb - line.clamp(0, sb)) as usize;
            }
            None if dir > 0 => self.offset = 0,
            None => return,
        }
        self.dirty_redraw();
    }

    // ---- search (Cmd+F) ----
    fn start_search(&mut self) {
        if self.search.is_none() {
            self.search = Some(Search::default());
            self.update_badge();
            self.dirty_redraw();
        }
    }

    /// Close the bar and leave the current hit selected (so Cmd+C copies it).
    fn close_search(&mut self) {
        let Some(sr) = self.search.take() else { return };
        self.update_badge();
        if let Some(&(id, c0, c1)) = sr.hits.get(sr.cur) {
            self.sel = Some(Selection { anchor: (id, c0), head: (id, c1), mode: 1 });
        }
        self.dirty_redraw();
    }

    /// Recompute hits after the query, the text or the size changed. `dir` picks the current
    /// hit relative to the previous one: 1 = next after it, -1 = previous, 0 = stay on it.
    /// A fresh query (no previous hit) lands on the last hit, nearest the prompt.
    fn rescan(&mut self, dir: i32) {
        let Some(sr) = &mut self.search else { return };
        let prev = sr.hits.get(sr.cur).copied();
        sr.hits = self.term.find_all(&sr.query);
        let n = sr.hits.len();
        sr.cur = match (prev, n) {
            (_, 0) => 0,
            (None, _) => n - 1,
            (Some(p), _) => {
                let pk = (p.0, p.1);
                let key = |h: &Hit| (h.0, h.1);
                match dir {
                    1 => sr.hits.iter().position(|h| key(h) > pk).unwrap_or(0),
                    -1 => sr.hits.iter().rposition(|h| key(h) < pk).unwrap_or(n - 1),
                    _ => sr.hits.iter().position(|h| key(h) >= pk).unwrap_or(n - 1),
                }
            }
        };
        self.reveal();
        self.dirty_redraw();
    }

    fn search_step(&mut self, dir: i32) {
        if self.search.is_some() { self.rescan(dir); }
    }

    /// Scroll so the current hit is on screen (centered when it isn't already).
    fn reveal(&mut self) {
        if self.term.on_alt { return; }
        let Some(&(id, _, _)) = self.search.as_ref().and_then(|s| s.hits.get(s.cur)) else { return };
        let sb = self.term.scrollback.len() as i64;
        let line = id as i64 - (self.term.scrolled_total as i64 - sb);
        let rows = self.term.rows as i64;
        let top = sb - self.offset as i64;
        if line < 0 || (line >= top && line < top + rows) { return; }
        self.offset = (sb - (line - rows / 2).clamp(0, sb)) as usize;
    }

    fn search_input(&mut self, text: &str) {
        let Some(sr) = &mut self.search else { return };
        sr.query.extend(text.chars().filter(|c| !c.is_control()));
        sr.cur = 0;
        sr.hits.clear(); // a changed query starts over from the last hit
        self.rescan(0);
    }

    fn search_backspace(&mut self) {
        let Some(sr) = &mut self.search else { return };
        sr.query.pop();
        sr.hits.clear();
        self.rescan(0);
    }

    /// The bar drawn on the top row: " Find: query▏    3/12 ". Empty when not searching.
    fn search_bar(&mut self) -> Vec<Cell> {
        let Some(sr) = &self.search else { return Vec::new() };
        let width = self.term.cols.min(44);
        let label = if sr.query.is_empty() { String::new() }
            else if sr.hits.is_empty() { " no matches ".to_string() }
            else { format!(" {}/{} ", sr.cur + 1, sr.hits.len()) };
        let text = format!("{}{}", sr.query, self.marked);
        let avail = width.saturating_sub(" Find: ".len() + 1 + label.len());
        let mut q = self.term.make_cells(&text, INVERSE);
        // Keep the tail of a long query visible; never start on a wide char's second half.
        let mut drop = q.len().saturating_sub(avail);
        while q.get(drop).is_some_and(|c| c.attrs & crate::term::WIDE_CONT != 0) { drop += 1; }
        q.drain(..drop.min(q.len()));
        let mut bar = self.term.make_cells(" Find: ", INVERSE);
        bar.extend(q);
        bar.extend(self.term.make_cells("\u{258F}", INVERSE));
        let tail = self.term.make_cells(&label, INVERSE);
        while bar.len() + tail.len() < width { bar.push(Cell { attrs: INVERSE, ..Cell::BLANK }); }
        bar.extend(tail);
        bar.truncate(width);
        bar
    }

    fn dirty_redraw(&mut self) { self.term.mark_all_dirty(); self.redraw(); }

    /// Send user input to the shell: snaps the view to the live screen and drops the selection.
    fn send_input(&mut self, bytes: &[u8]) {
        self.last_input = Some(std::time::Instant::now());
        self.blink_on = true; // solid while typing
        let _ = self.pty.write_all(bytes);
        if self.offset != 0 || self.sel.is_some() {
            self.offset = 0;
            self.sel = None;
            self.dirty_redraw();
        }
    }

    // ---- coordinates ----
    /// Cell under a view-space point (points, y measured from the top).
    fn cell_at(&self, x: f64, y_top: f64) -> (usize, usize) {
        let (cw, ch) = self.cell;
        let pad = self.pad;
        let col = ((x * self.scale - pad.0) / cw as f64).floor().max(0.0) as usize;
        let row = ((y_top * self.scale - pad.1) / ch as f64).floor().max(0.0) as usize;
        (row.min(self.term.rows - 1), col.min(self.term.cols - 1))
    }

    /// Stable id of the row the user sees at screen row `row` (as of the last drawn frame).
    fn row_id(&self, row: usize) -> u64 { self.drawn.0 + row as u64 - self.drawn.1 as u64 }
    /// Same, for the current (possibly not yet drawn) view; used right after we scroll it ourselves.
    fn row_id_now(&self, row: usize) -> u64 { self.term.scrolled_total + row as u64 - self.offset as u64 }

    /// Rect of a cell in view points: (x, y_from_top, w, h).
    fn cell_rect(&self, row: usize, col: usize) -> (f64, f64, f64, f64) {
        let (cw, ch) = self.cell;
        let pad = self.pad;
        let s = self.scale;
        ((pad.0 + col as f64 * cw as f64) / s, (pad.1 + row as f64 * ch as f64) / s, cw as f64 / s, ch as f64 / s)
    }

    // ---- mouse ----
    fn reporting(&self, mods: NSEventModifierFlags) -> bool {
        let cmd_opt = mods.contains(NSEventModifierFlags::Command) && mods.contains(NSEventModifierFlags::Option);
        self.term.mouse != MouseMode::Off && !mods.contains(NSEventModifierFlags::Shift) && !cmd_opt
    }

    fn report(&mut self, btn: u8, release: bool, motion: bool, mods: NSEventModifierFlags, row: usize, col: usize) {
        let mut b = btn;
        if mods.contains(NSEventModifierFlags::Option) { b |= 8; }
        if mods.contains(NSEventModifierFlags::Control) { b |= 16; }
        if motion { b |= 32; }
        let msg: Vec<u8> = if self.term.mouse_sgr {
            format!("\x1b[<{};{};{}{}", b, col + 1, row + 1, if release { 'm' } else { 'M' }).into_bytes()
        } else {
            if col > 222 || row > 222 { return; }
            let b = if release { (b & !3) | 3 } else { b };
            vec![0x1b, b'[', b'M', 32 + b, 33 + col as u8, 33 + row as u8]
        };
        self.last_input = Some(std::time::Instant::now());
        let _ = self.pty.write_all(&msg);
    }

    fn mouse_down(&mut self, btn: u8, row: usize, col: usize, mods: NSEventModifierFlags, clicks: isize) {
        if self.reporting(mods) {
            // The app owns the mouse; a selection made earlier (Cmd+Opt drag) would stay stuck on
            // grid rows the app keeps redrawing in place, so a click drops it.
            if self.sel.take().is_some() { self.dirty_redraw(); }
            self.mouse_btn = Some(btn);
            self.last_mouse_cell = Some((row, col));
            self.report(btn, false, false, mods, row, col);
            return;
        }
        if btn != 0 { return; }
        let pos = (self.row_id(row), col);
        self.anchor = Some(pos);
        self.rect_drag = clicks == 1 && mods.contains(NSEventModifierFlags::Command) && mods.contains(NSEventModifierFlags::Option);
        self.sel = match clicks {
            1 => None,
            2 => Some(Selection { anchor: pos, head: pos, mode: 2 }),
            _ => Some(Selection { anchor: pos, head: pos, mode: 3 }),
        };
        self.dirty_redraw();
    }

    /// `over` = how far (points) the pointer is past the text area: >0 above the top, <0 below the bottom.
    fn mouse_drag(&mut self, row: usize, col: usize, mods: NSEventModifierFlags, over: f64) {
        if let Some(btn) = self.mouse_btn {
            // One report per cell entered, not one per pixel of movement.
            if matches!(self.term.mouse, MouseMode::Drag | MouseMode::Motion) && self.last_mouse_cell != Some((row, col)) {
                self.last_mouse_cell = Some((row, col));
                self.report(btn, false, true, mods, row, col);
            }
            return;
        }
        if self.anchor.is_none() { return; }
        self.update_head(self.row_id(row), col);
        self.drag_col = col;
        let line_pt = self.cell.1 as f64 / self.scale;
        // Speed grows with distance: 1 line/tick at the edge, up to 6 far away.
        let speed = if over == 0.0 { 0 } else { (1 + (over.abs() / line_pt) as i64).min(6) };
        self.autoscroll = if over > 0.0 { speed } else { -speed };
        self.schedule_autoscroll();
    }

    fn update_head(&mut self, id: u64, col: usize) {
        let Some(anchor) = self.anchor else { return };
        let head = (id, col);
        let mode = if self.rect_drag { 4 } else { self.sel.map_or(1, |s| s.mode) };
        let new = if (mode == 1 || mode == 4) && head == anchor { None } else { Some(Selection { anchor, head, mode }) };
        if new.map(|s| (s.head, s.mode)) != self.sel.map(|s| (s.head, s.mode)) {
            self.sel = new;
            self.dirty_redraw();
        }
    }

    fn schedule_autoscroll(&mut self) {
        if self.autoscroll == 0 || self.autoscroll_pending { return; }
        self.autoscroll_pending = true;
        unsafe {
            let when = dispatch_time(0, AUTOSCROLL_TICK_MS * 1_000_000);
            dispatch_after_f(when, &_dispatch_main_q, self.id as *mut c_void, on_autoscroll_tick);
        }
    }

    fn autoscroll_tick(&mut self) {
        if self.autoscroll == 0 || self.anchor.is_none() { self.autoscroll = 0; return; }
        let n = self.autoscroll;
        let sb = self.term.scrollback.len();
        self.offset = if n > 0 { (self.offset + n as usize).min(sb) } else { self.offset.saturating_sub((-n) as usize) };
        // Selection head follows the edge row the pointer is past.
        let edge = if n > 0 { 0 } else { self.term.rows - 1 };
        self.update_head(self.row_id_now(edge), self.drag_col);
        self.dirty_redraw();
        self.schedule_autoscroll();
    }

    fn mouse_up(&mut self, row: usize, col: usize, mods: NSEventModifierFlags) {
        self.last_mouse_cell = None;
        if let Some(btn) = self.mouse_btn.take() {
            self.report(btn, true, false, mods, row, col);
        }
        self.anchor = None;
        self.autoscroll = 0;
    }

    /// Horizontal wheel/trackpad: buttons 66/67 for programs that asked for the mouse.
    fn hscroll(&mut self, dx_pt: f64, row: usize, col: usize, mods: NSEventModifierFlags) {
        self.scroll_acc_x += dx_pt;
        let cell_pt = self.cell.0 as f64 / self.scale;
        let n = (self.scroll_acc_x / cell_pt) as i64;
        if n == 0 { return; }
        self.scroll_acc_x -= n as f64 * cell_pt;
        let Some(btn) = hwheel_button(n as f64) else { return };
        for _ in 0..n.unsigned_abs().min(20) { self.report(btn, false, false, mods, row, col); }
    }

    fn scroll(&mut self, dy_pt: f64, row: usize, col: usize, mods: NSEventModifierFlags) {
        self.scroll_acc += dy_pt;
        let line_pt = self.cell.1 as f64 / self.scale;
        let n = (self.scroll_acc / line_pt) as i64;
        if n == 0 { return; }
        self.scroll_acc -= n as f64 * line_pt;
        if self.reporting(mods) {
            for _ in 0..n.unsigned_abs().min(20) { self.report(if n > 0 { 64 } else { 65 }, false, false, mods, row, col); }
        } else if self.term.on_alt && self.term.alt_scroll {
            // Alternate screen without mouse mode (less, man): wheel acts as arrow keys (DECSET 1007).
            let up: &[u8] = if self.term.app_cursor { b"\x1bOA" } else { b"\x1b[A" };
            let dn: &[u8] = if self.term.app_cursor { b"\x1bOB" } else { b"\x1b[B" };
            for _ in 0..n.unsigned_abs().min(20) { let _ = self.pty.write_all(if n > 0 { up } else { dn }); }
        } else if !self.term.on_alt {
            let sb = self.term.scrollback.len();
            self.offset = if n > 0 { (self.offset + n as usize).min(sb) } else { self.offset.saturating_sub((-n) as usize) };
            self.dirty_redraw();
        }
    }

    // ---- clipboard / selection ----
    fn selected_text(&self) -> Option<String> {
        let sel = self.sel.as_ref()?;
        let (s, e) = self.sel_range(sel);
        Some(if sel.mode == 4 { self.term.text_rect((s.0, e.0), (s.1, e.1)) } else { self.term.text_range(s, e) })
    }

    fn paste(&mut self, text: &str) {
        if self.search.is_some() { self.search_input(text.lines().next().unwrap_or("")); return; }
        // Strip ESC so pasted text can't close bracketed-paste early or inject sequences.
        let clean: String = text.chars().filter(|&c| c != '\x1b').collect();
        let mut out = Vec::with_capacity(clean.len() + 12);
        if self.term.bracketed_paste {
            out.extend_from_slice(b"\x1b[200~");
            out.extend_from_slice(clean.as_bytes());
            out.extend_from_slice(b"\x1b[201~");
        } else {
            out.extend_from_slice(clean.replace("\r\n", "\r").replace('\n', "\r").as_bytes());
        }
        self.send_input(&out);
    }

    // ---- IME ----
    fn set_marked(&mut self, text: &str) {
        self.marked = text.to_string();
        if self.search.is_some() { self.preedit.clear(); self.dirty_redraw(); return; }
        self.preedit = if text.is_empty() { Vec::new() } else { self.term.make_cells(text, UNDERLINE) };
        self.dirty_redraw();
    }

    fn commit(&mut self, text: &str) {
        self.marked.clear();
        self.preedit.clear();
        if self.search.is_some() { self.search_input(text); return; }
        self.send_input(text.as_bytes());
        self.dirty_redraw();
    }
}

impl Drop for Win {
    fn drop(&mut self) {
        // The cancel handler closes the fd (never close it under a live source); the child gets
        // SIGHUP from Pty::drop and is reaped automatically (SIGCHLD is ignored process-wide).
        self.pty.release_fd();
        unsafe { dispatch_source_cancel(self.src); dispatch_release(self.src); }
        if self.keeping_awake { keep_awake_adjust(-1); }
    }
}

thread_local! {
    /// (tabs whose Claude Code is working, the live "no idle sleep" activity token).
    static KEEP_AWAKE: RefCell<(usize, Option<Retained<ProtocolObject<dyn objc2::runtime::NSObjectProtocol>>>)> = const { RefCell::new((0, None)) };
}

/// Stop the Mac from idle-sleeping while any tab is working (Claude Code, or an OSC 9;4 progress), so long builds finish.
/// The display may still sleep, and closing the lid still sleeps. No timers: it only reacts to
/// the working/idle transitions already derived from the tab title.
fn keep_awake_adjust(delta: isize) {
    KEEP_AWAKE.with(|k| {
        let mut k = k.borrow_mut();
        k.0 = k.0.saturating_add_signed(delta);
        if k.0 > 0 && k.1.is_none() {
            let reason = NSString::from_str("Terminal task is working");
            k.1 = Some(NSProcessInfo::processInfo().beginActivityWithOptions_reason(NSActivityOptions::IdleSystemSleepDisabled, &reason));
        } else if k.0 == 0 {
            if let Some(token) = k.1.take() { unsafe { NSProcessInfo::processInfo().endActivity(&token) }; }
        }
    });
}

fn sel_range(term: &Term, s: &Selection) -> (Pos, Pos) {
    let ord = |a: Pos, b: Pos| if a <= b { (a, b) } else { (b, a) };
    match s.mode {
        1 => ord(s.anchor, s.head),
        2 => {
            let w = |p: Pos| { let (a, b) = term.word_bounds(p.0, p.1); ((p.0, a), (p.0, b)) };
            let (a0, a1) = w(s.anchor);
            let (h0, h1) = w(s.head);
            (a0.min(h0), a1.max(h1))
        }
        4 => {
            // Rows by id, columns by position (the two corners are not ordered together).
            let (r0, r1) = (s.anchor.0.min(s.head.0), s.anchor.0.max(s.head.0));
            let (c0, c1) = (s.anchor.1.min(s.head.1), s.anchor.1.max(s.head.1));
            ((r0, c0), (r1, c1))
        }
        _ => {
            let (lo, hi) = ord(s.anchor, s.head);
            ((lo.0, 0), (hi.0, term.cols - 1))
        }
    }
}

struct ViewIvars { id: StdCell<u64> }

define_class!(
    /// Container for the corner badge and the top accent strip. It is never a hit-test target, and
    /// AppKit only descends into subviews of a hit view, so none of its children can take a click,
    /// drag, scroll or file drop away from the terminal underneath.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "MTermOverlayView"]
    struct OverlayView;

    impl OverlayView {
        #[unsafe(method(hitTest:))]
        fn hit_test(&self, _p: NSPoint) -> *mut AnyObject { std::ptr::null_mut() }
    }
);

/// Build the overlay once per window: the container pinned to all four edges of `view`, the
/// corner badge and the top accent strip, all with their constraints. Later profile changes only
/// touch text, color and visibility.
fn make_overlay(mtm: MainThreadMarker, view: &TermView) -> (Retained<OverlayView>, Retained<NSTextField>, Retained<NSView>) {
    let cfg = crate::config::get();
    let overlay: Retained<OverlayView> = unsafe {
        let this = mtm.alloc::<OverlayView>().set_ivars(());
        msg_send![super(this), initWithFrame: NSRect::ZERO]
    };
    overlay.setTranslatesAutoresizingMaskIntoConstraints(false);
    view.addSubview(&overlay);

    let badge = NSTextField::labelWithString(&NSString::from_str(""), mtm);
    badge.setEditable(false);
    badge.setSelectable(false);
    badge.setBezeled(false);
    badge.setDrawsBackground(false);
    badge.setRefusesFirstResponder(true);
    badge.setMaximumNumberOfLines(1);
    badge.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    badge.setFont(Some(&NSFont::boldSystemFontOfSize(24.0)));
    badge.setTranslatesAutoresizingMaskIntoConstraints(false);
    badge.setHidden(true);
    overlay.addSubview(&badge);

    let bar = NSView::new(mtm);
    bar.setWantsLayer(true);
    bar.setTranslatesAutoresizingMaskIntoConstraints(false);
    bar.setHidden(true);
    overlay.addSubview(&bar);

    NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
        overlay.leadingAnchor().constraintEqualToAnchor(&view.leadingAnchor()),
        overlay.trailingAnchor().constraintEqualToAnchor(&view.trailingAnchor()),
        overlay.topAnchor().constraintEqualToAnchor(&view.topAnchor()),
        overlay.bottomAnchor().constraintEqualToAnchor(&view.bottomAnchor()),
        badge.trailingAnchor().constraintEqualToAnchor_constant(&overlay.trailingAnchor(), -(cfg.padding_x + 12.0)),
        badge.topAnchor().constraintEqualToAnchor_constant(&overlay.topAnchor(), cfg.padding_y + 8.0),
        badge.widthAnchor().constraintLessThanOrEqualToAnchor_multiplier(&overlay.widthAnchor(), 0.45),
        bar.leadingAnchor().constraintEqualToAnchor(&overlay.leadingAnchor()),
        bar.trailingAnchor().constraintEqualToAnchor(&overlay.trailingAnchor()),
        bar.topAnchor().constraintEqualToAnchor(&overlay.topAnchor()),
        bar.heightAnchor().constraintEqualToConstant(cfg.padding_y.min(2.0).max(0.0)),
    ]));
    (overlay, badge, bar)
}

/// Backslash-escape shell metacharacters in a path.
fn shell_escape(p: &str) -> String {
    let mut o = String::with_capacity(p.len() + 8);
    for c in p.chars() {
        if !(c.is_alphanumeric() || "/._-+,:@%=~".contains(c)) { o.push('\\'); }
        o.push(c);
    }
    o
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "MTermView"]
    #[ivars = ViewIvars]
    struct TermView;

    impl TermView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool { true }

        #[unsafe(method(wantsLayer))]
        fn wants_layer(&self) -> bool { true }

        #[unsafe(method(makeBackingLayer))]
        fn make_backing_layer(&self) -> *mut AnyObject {
            let l = CAMetalLayer::new();
            Retained::into_raw(l).cast()
        }

        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: NSSize) {
            let _: () = unsafe { msg_send![super(self), setFrameSize: size] };
            let scale = self.window().map(|w| w.backingScaleFactor()).unwrap_or(2.0);
            if size.width >= 1.0 && size.height >= 1.0 && scale > 0.0 {
                self.with(|st| st.resize(size.width, size.height, scale));
            }
        }

        #[unsafe(method(layout))]
        fn layout_view(&self) {
            let _: () = unsafe { msg_send![super(self), layout] };
            self.with(|st| if st.sync_geometry() { st.redraw(); });
        }

        #[unsafe(method(viewDidChangeBackingProperties))]
        fn backing_changed(&self) {
            let b = self.bounds();
            let scale = self.window().map(|w| w.backingScaleFactor()).unwrap_or(2.0);
            if b.size.width >= 1.0 && b.size.height >= 1.0 && scale > 0.0 {
                self.with(|st| st.resize(b.size.width, b.size.height, scale));
            }
        }

        // ---- keyboard ----
        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let mods = event.modifierFlags();
            if mods.contains(NSEventModifierFlags::Command) {
                // Menu shortcuts were already tried. What is left: line editing, as in iTerm2.
                let plain = !mods.intersects(NSEventModifierFlags::Shift | NSEventModifierFlags::Option | NSEventModifierFlags::Control);
                let seq: Option<&[u8]> = match event.keyCode() {
                    123 if plain => Some(b"\x01"), // Cmd+Left: start of line (Ctrl+A)
                    124 if plain => Some(b"\x05"), // Cmd+Right: end of line (Ctrl+E)
                    51 if plain => Some(b"\x15"),  // Cmd+Backspace: kill line (Ctrl+U)
                    _ => None,
                };
                if let Some(seq) = seq { self.with(|st| st.send_input(seq)); }
                return;
            }
            let composing = self.with(|st| !st.marked.is_empty()).unwrap_or(false);
            if self.with(|st| st.search.is_some()).unwrap_or(false) {
                if !composing && self.handle_search_key(event, mods) { return; }
                let events = NSArray::from_slice(&[event]);
                self.interpretKeyEvents(&events);
                return;
            }
            if !composing && self.handle_direct_key(event, mods) { return; }
            // Everything else goes through the input method (IME, dead keys, plain text).
            let events = NSArray::from_slice(&[event]);
            self.interpretKeyEvents(&events);
        }

        /// Ctrl+Tab normally switches tabs (AppKit takes it before `keyDown:`). While a program has
        /// asked for extended keys (or `ctrl_tab_to_terminal` is set) it belongs to the program.
        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> objc2::runtime::Bool {
            let mods = event.modifierFlags();
            if event.keyCode() == 48 && mods.contains(NSEventModifierFlags::Control) && !mods.contains(NSEventModifierFlags::Command) {
                let to_terminal = self.with(|st| st.term.modify_other_keys > 0 || (st.term.kitty_flags() & 1) != 0
                    || crate::config::get().ctrl_tab_to_terminal).unwrap_or(false);
                if to_terminal {
                    let _: () = unsafe { msg_send![self, keyDown: event] };
                    return true.into();
                }
            }
            unsafe { msg_send![super(self), performKeyEquivalent: event] }
        }

        /// The tab bar's "+" button and AppKit's "New Tab" route here through the responder chain.
        #[unsafe(method(newWindowForTab:))]
        fn new_window_for_tab(&self, _sender: Option<&AnyObject>) { open_window(self.mtm(), Open::Tab, None); }

        #[unsafe(method(copy:))]
        fn copy(&self, _sender: Option<&AnyObject>) {
            if let Some(Some(text)) = self.with(|st| st.selected_text()) {
                let pb = NSPasteboard::generalPasteboard();
                pb.clearContents();
                unsafe { pb.setString_forType(&NSString::from_str(&text), NSPasteboardTypeString) };
            }
        }

        #[unsafe(method(zoomIn:))]
        fn zoom_in(&self, _sender: Option<&AnyObject>) { self.with(|st| st.zoom(Some(1.0))); }

        #[unsafe(method(zoomOut:))]
        fn zoom_out(&self, _sender: Option<&AnyObject>) { self.with(|st| st.zoom(Some(-1.0))); }

        #[unsafe(method(zoomReset:))]
        fn zoom_reset(&self, _sender: Option<&AnyObject>) { self.with(|st| st.zoom(None)); }

        /// View > Switch Profile: tag -2 = Auto (match the directory), -1 = Default, i = profile i.
        #[unsafe(method(switchProfile:))]
        fn switch_profile(&self, sender: &NSMenuItem) {
            let tag = sender.tag();
            let cfg = crate::config::get();
            self.with(|st| match tag {
                -2 => {
                    let cwd = st.effective_cwd();
                    let p = cwd.as_deref().and_then(|d| cfg.match_profile_for_cwd(d));
                    st.apply_profile(p, ProfileSource::Auto, true);
                }
                -1 => st.apply_profile(None, ProfileSource::Pinned, true),
                i if i >= 0 && (i as usize) < cfg.profiles.len() => {
                    st.apply_profile(Some(&cfg.profiles[i as usize]), ProfileSource::Pinned, true);
                }
                _ => {}
            });
        }

        /// Window > Set Title…: ask for a title that overrides OSC 0/2 until reset.
        #[unsafe(method(setWindowTitle:))]
        fn set_window_title(&self, _sender: Option<&AnyObject>) {
            let mtm = self.mtm();
            prompt_custom_title(
                || self.with(|st| st.custom_title.clone()).flatten().unwrap_or_default(),
                |prefill| {
                    let alert = NSAlert::new(mtm);
                    alert.setMessageText(ns_string!("Set Window Title"));
                    alert.setInformativeText(ns_string!("The title stays until you reset it."));
                    alert.addButtonWithTitle(ns_string!("OK"));
                    alert.addButtonWithTitle(ns_string!("Cancel"));
                    let field = NSTextField::initWithFrame(
                        mtm.alloc(), NSRect::new(NSPoint::ZERO, NSSize::new(260.0, 24.0)));
                    field.setStringValue(&NSString::from_str(prefill));
                    field.setPlaceholderString(Some(ns_string!("Automatic (leave empty to reset)")));
                    alert.setAccessoryView(Some(&field));
                    alert.layout();
                    alert.window().setInitialFirstResponder(Some(&field));
                    (alert.runModal() == NSAlertFirstButtonReturn).then(|| field.stringValue().to_string())
                },
                |t| self.with(|st| { st.custom_title = t; st.apply_title(); }).is_some(),
            );
        }

        /// Window > Reset Title: back to automatic OSC titles.
        #[unsafe(method(resetWindowTitle:))]
        fn reset_window_title(&self, _sender: Option<&AnyObject>) {
            self.with(|st| { st.custom_title = None; st.apply_title(); });
        }

        #[unsafe(method(clearBuffer:))]
        fn clear_buffer(&self, _sender: Option<&AnyObject>) { self.with(|st| st.clear_buffer()); }

        #[unsafe(method(selectAll:))]
        fn select_all(&self, _sender: Option<&AnyObject>) { self.with(|st| st.select_all()); }

        #[unsafe(method(previousPrompt:))]
        fn previous_prompt(&self, _sender: Option<&AnyObject>) { self.with(|st| st.jump_prompt(-1)); }

        #[unsafe(method(nextPrompt:))]
        fn next_prompt(&self, _sender: Option<&AnyObject>) { self.with(|st| st.jump_prompt(1)); }

        #[unsafe(method(startSearch:))]
        fn start_search(&self, _sender: Option<&AnyObject>) { self.with(|st| st.start_search()); }

        #[unsafe(method(findNext:))]
        fn find_next(&self, _sender: Option<&AnyObject>) { self.with(|st| st.search_step(1)); }

        #[unsafe(method(findPrevious:))]
        fn find_previous(&self, _sender: Option<&AnyObject>) { self.with(|st| st.search_step(-1)); }

        #[unsafe(method(paste:))]
        fn paste(&self, _sender: Option<&AnyObject>) {
            let pb = NSPasteboard::generalPasteboard();
            if let Some(s) = unsafe { pb.stringForType(NSPasteboardTypeString) } {
                let text = s.to_string();
                self.with(|st| st.paste(&text));
            }
        }

        // ---- drag & drop: dropped files paste as shell-escaped paths (like iTerm) ----
        #[unsafe(method(draggingEntered:))]
        fn dragging_entered(&self, _info: &AnyObject) -> NSDragOperation { NSDragOperation::Copy }

        #[unsafe(method(performDragOperation:))]
        fn perform_drag(&self, info: &ProtocolObject<dyn NSDraggingInfo>) -> objc2::runtime::Bool {
            let pb = info.draggingPasteboard();
            let mut paths: Vec<String> = Vec::new();
            if let Some(items) = pb.pasteboardItems() {
                for item in items.iter() {
                    if let Some(u) = item.stringForType(unsafe { NSPasteboardTypeFileURL }) {
                        if let Some(url) = NSURL::URLWithString(&u) {
                            // Finder may hand over file-reference URLs (/.file/id=...); resolve to a real path.
                            let url = url.filePathURL().unwrap_or(url);
                            if let Some(p) = url.path() { paths.push(shell_escape(&p.to_string())); }
                        }
                    }
                }
            }
            let text = if !paths.is_empty() {
                paths.join(" ") + " "
            } else if let Some(s) = pb.stringForType(unsafe { NSPasteboardTypeString }) {
                s.to_string()
            } else { return false.into() };
            self.with(|st| st.paste(&text));
            true.into()
        }

        // ---- mouse ----
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, e: &NSEvent) { self.mouse(e, 0, 0); }
        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, e: &NSEvent) { self.mouse(e, 2, 0); }
        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, e: &NSEvent) { self.mouse(e, 1, 0); }
        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, e: &NSEvent) { self.mouse(e, 0, 1); }
        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, e: &NSEvent) { self.mouse(e, 2, 1); }
        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, e: &NSEvent) { self.mouse(e, 1, 1); }
        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, e: &NSEvent) { self.mouse(e, 0, 2); }
        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, e: &NSEvent) { self.mouse(e, 2, 2); }
        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, e: &NSEvent) { self.mouse(e, 1, 2); }

        /// Hover reports for programs that asked for all mouse motion (DECSET 1003).
        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, e: &NSEvent) {
            let mods = e.modifierFlags();
            let p = self.convertPoint_fromView(e.locationInWindow(), None);
            let h = self.bounds().size.height;
            let (row, col) = self.cell_of(e);
            self.with(|st| {
                if st.term.mouse != MouseMode::Motion || st.mouse_btn.is_some() || !st.reporting(mods) { return; }
                // Only the text area counts, not the padding around it.
                let (x, y) = (p.x * st.scale, (h - p.y) * st.scale);
                if x < st.pad.0 || y < st.pad.1 || x >= st.px.0 - st.pad.0 || y >= st.px.1 - st.pad.1 { return; }
                if st.last_mouse_cell == Some((row, col)) { return; }
                st.last_mouse_cell = Some((row, col));
                st.report(3, false, true, mods, row, col);
            });
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, e: &NSEvent) {
            let (row, col) = self.cell_of(e);
            let mods = e.modifierFlags();
            let precise = e.hasPreciseScrollingDeltas();
            let (dx, dy) = (e.scrollingDeltaX(), e.scrollingDeltaY());
            self.with(|st| {
                let (line_pt, cell_pt) = (st.cell.1 as f64 / st.scale, st.cell.0 as f64 / st.scale);
                // Wheel mice report whole "lines"; trackpads report points.
                if st.reporting(mods) && dx.abs() > dy.abs() {
                    // A mostly sideways swipe is only that: leftover vertical jitter sends nothing.
                    st.hscroll(if precise { dx } else { dx * cell_pt * 3.0 }, row, col, mods);
                } else {
                    st.scroll(if precise { dy } else { dy * line_pt * 3.0 }, row, col, mods);
                }
            });
        }
    }

    unsafe impl NSObjectProtocol for TermView {}

    unsafe impl NSMenuItemValidation for TermView {
        /// Checkmarks for View > Switch Profile (set lazily, so there is no menu delegate to keep alive);
        /// every other action is left alone and stays enabled.
        #[unsafe(method(validateMenuItem:))]
        fn validate_menu_item(&self, item: &NSMenuItem) -> objc2::runtime::Bool {
            if item.action() == Some(sel!(resetWindowTitle:)) {
                return self.with(|st| st.custom_title.is_some()).unwrap_or(false).into();
            }
            if item.action() != Some(sel!(switchProfile:)) { return true.into(); }
            let Some((source, name)) = self.with(|st| (st.profile_source, st.term.theme.profile_name.clone())) else { return true.into() };
            let cfg = crate::config::get();
            let tag = item.tag();
            let same = |name: &Option<String>| {
                usize::try_from(tag).ok().and_then(|i| cfg.profiles.get(i)).is_some_and(|p| name.as_deref() == Some(p.name.as_str()))
            };
            let state = match (source, tag) {
                (ProfileSource::Auto, -2) => NSControlStateValueOn,
                (ProfileSource::Pinned, -2) => NSControlStateValueOff,
                (ProfileSource::Pinned, -1) => if name.is_none() { NSControlStateValueOn } else { NSControlStateValueOff },
                (ProfileSource::Auto, -1) => NSControlStateValueOff,
                (ProfileSource::Auto, _) => if same(&name) { NSControlStateValueMixed } else { NSControlStateValueOff },
                (ProfileSource::Pinned, _) => if same(&name) { NSControlStateValueOn } else { NSControlStateValueOff },
            };
            item.setState(state);
            true.into()
        }
    }

    unsafe impl NSTextInputClient for TermView {
        #[unsafe(method(insertText:replacementRange:))]
        fn insert_text(&self, string: &AnyObject, _range: NSRange) {
            let text = text_of(string);
            self.with(|st| st.commit(&text));
        }

        #[unsafe(method(setMarkedText:selectedRange:replacementRange:))]
        fn set_marked_text(&self, string: &AnyObject, _sel: NSRange, _repl: NSRange) {
            let text = text_of(string);
            self.with(|st| st.set_marked(&text));
        }

        #[unsafe(method(unmarkText))]
        fn unmark_text(&self) {
            self.with(|st| { let t = std::mem::take(&mut st.marked); st.commit(&t) });
        }

        #[unsafe(method(hasMarkedText))]
        fn has_marked_text(&self) -> bool { self.with(|st| !st.marked.is_empty()).unwrap_or(false) }

        #[unsafe(method(markedRange))]
        fn marked_range(&self) -> NSRange {
            let n = self.with(|st| st.marked.encode_utf16().count()).unwrap_or(0);
            if n == 0 { NSRange { location: NOT_FOUND, length: 0 } } else { NSRange { location: 0, length: n } }
        }

        #[unsafe(method(selectedRange))]
        fn selected_range(&self) -> NSRange { NSRange { location: NOT_FOUND, length: 0 } }

        #[unsafe(method(attributedSubstringForProposedRange:actualRange:))]
        fn attributed_substring(&self, _r: NSRange, _actual: *mut NSRange) -> *mut AnyObject { std::ptr::null_mut() }

        #[unsafe(method(validAttributesForMarkedText))]
        fn valid_attributes(&self) -> *mut AnyObject {
            let a: Retained<NSArray<NSString>> = NSArray::new();
            Retained::autorelease_return(a).cast()
        }

        #[unsafe(method(firstRectForCharacterRange:actualRange:))]
        fn first_rect(&self, _r: NSRange, _actual: *mut NSRange) -> NSRect {
            // Anchor the candidate window under the cursor cell.
            let h = self.bounds().size.height;
            let (x, y_top, w, ch) = self.with(|st| st.cell_rect(st.term.cur_row, st.term.cur_col)).unwrap_or((0.0, 0.0, 8.0, 16.0));
            let r = self.convertRect_toView(NSRect::new(NSPoint::new(x, h - y_top - ch), NSSize::new(w, ch)), None);
            match self.window() { Some(win) => win.convertRectToScreen(r), None => r }
        }

        #[unsafe(method(characterIndexForPoint:))]
        fn character_index(&self, _p: NSPoint) -> usize { NOT_FOUND }

        #[unsafe(method(doCommandBySelector:))]
        fn do_command(&self, _s: Sel) {} // special keys are handled before the IME
    }
);

fn text_of(obj: &AnyObject) -> String {
    if let Some(a) = obj.downcast_ref::<NSAttributedString>() { a.string().to_string() }
    else if let Some(s) = obj.downcast_ref::<NSString>() { s.to_string() }
    else { String::new() }
}

impl TermView {
    fn with<R>(&self, f: impl FnOnce(&mut Win) -> R) -> Option<R> { with_win(self.ivars().id.get(), f) }

    /// Cell under the mouse event.
    fn cell_of(&self, e: &NSEvent) -> (usize, usize) {
        let p = self.convertPoint_fromView(e.locationInWindow(), None);
        let h = self.bounds().size.height;
        self.with(|st| st.cell_at(p.x, h - p.y)).unwrap_or((0, 0))
    }

    /// kind: 0 = down, 1 = drag, 2 = up
    fn mouse(&self, e: &NSEvent, btn: u8, kind: u8) {
        if kind == 0 {
            // If geometry or drawable drifted while hidden, resync before mapping the click.
            self.with(|st| if st.sync_geometry() || st.shrunk { st.redraw_inner(st.window.isVisible()); });
        }
        let (row, col) = self.cell_of(e);
        let mods = e.modifierFlags();
        let clicks = e.clickCount();
        let p = self.convertPoint_fromView(e.locationInWindow(), None);
        let h = self.bounds().size.height;
        self.with(|st| match kind {
            0 => st.mouse_down(btn, row, col, mods, clicks),
            1 => {
                // Distance past the text area, in points (>0 above, <0 below).
                let pad_y = st.pad.1;
                let (top, bottom) = (pad_y / st.scale, h - pad_y / st.scale);
                let y_top = h - p.y;
                let over = if y_top < top { top - y_top } else if y_top > bottom { bottom - y_top } else { 0.0 };
                st.mouse_drag(row, col, mods, over)
            }
            _ => st.mouse_up(row, col, mods),
        });
    }

    /// Keys the search bar handles itself: Esc closes, Return/Shift+Return step, Delete edits.
    /// Everything else (text, IME) falls through to the input method.
    fn handle_search_key(&self, event: &NSEvent, mods: NSEventModifierFlags) -> bool {
        let shift = mods.contains(NSEventModifierFlags::Shift);
        match event.keyCode() {
            53 => { self.with(|st| st.close_search()); true }
            36 | 76 => { self.with(|st| st.search_step(if shift { -1 } else { 1 })); true }
            51 => { self.with(|st| st.search_backspace()); true }
            _ => event.characters().and_then(|c| c.to_string().chars().next())
                .is_some_and(|c| ('\u{F700}'..='\u{F8FF}').contains(&c)), // swallow arrows etc.
        }
    }

    /// Keys that bypass the IME: control chars, function/arrow keys, Ctrl and Option(Meta) combos.
    /// Returns false when the key is text for the input method.
    fn handle_direct_key(&self, event: &NSEvent, mods: NSEventModifierFlags) -> bool {
        let text = |s: Option<Retained<NSString>>| s.map(|s| s.to_string());
        let chars = text(event.characters()).unwrap_or_default();
        let ign = text(event.charactersIgnoringModifiers()).unwrap_or_default();
        // The key's own character on this layout, without Shift or Option (what Ctrl+B means).
        let unshifted = text(event.charactersByApplyingModifiers(NSEventModifierFlags::empty())).unwrap_or_else(|| ign.clone());
        let cfg = crate::config::get();
        self.with(|st| {
            let action = encode_key(&KeyInput {
                key_code: event.keyCode(), chars: &chars, chars_ign_mods: &ign, chars_unshifted: &unshifted,
                shift: mods.contains(NSEventModifierFlags::Shift), opt: mods.contains(NSEventModifierFlags::Option),
                ctrl: mods.contains(NSEventModifierFlags::Control),
                app_cursor: st.term.app_cursor, option_as_meta: cfg.option_as_meta, option_arrows: cfg.option_arrows,
                ctrl_tab_to_terminal: cfg.ctrl_tab_to_terminal,
                modify_other_keys: st.term.modify_other_keys, kitty_flags: st.term.kitty_flags(),
            });
            match action {
                KeyAction::Send(bytes) => { st.send_input(&bytes); true }
                KeyAction::Swallow => true,
                KeyAction::PassToIme => false,
            }
        })
        .unwrap_or(false)
    }
}

define_class!(
    /// Per-window delegate: cleans up when the window closes and repaints when a hidden tab or
    /// minimized window becomes visible again.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MTermWinDelegate"]
    #[ivars = StdCell<u64>]
    struct WinDelegate;

    unsafe impl NSObjectProtocol for WinDelegate {}

    unsafe impl NSWindowDelegate for WinDelegate {
        /// Cmd+W and the red button. (A shell that exits closes its window directly, no prompt.)
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, sender: &NSWindow) -> objc2::runtime::Bool {
            let mode = crate::config::get().confirm_close;
            let job = with_win(self.ivars().get(), |w| w.pty.foreground_job()).flatten();
            if !should_confirm(mode, job.as_deref()) { return true.into(); }
            let tabs = sender.tabGroup().map_or(1, |g| g.windows().count());
            let what = if tabs > 1 { "tab" } else { "window" };
            let info = match &job {
                Some(j) => format!("\u{201c}{j}\u{201d} is still running in this {what}. Closing it will end the program."),
                None => format!("The shell in this {what} will be ended."),
            };
            ask(self.mtm(), &format!("Close this {what}?"), &info, "Close").into()
        }

        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _n: &NSNotification) {
            CLOSING.with(|c| c.borrow_mut().insert(self.ivars().get()));
            // Drop the Win after this call returns (the delegate is part of it).
            unsafe { dispatch_async_f(&_dispatch_main_q, self.ivars().get() as *mut c_void, on_remove_win); }
        }

        #[unsafe(method(windowDidBecomeKey:))]
        fn window_became_key(&self, _n: &NSNotification) {
            with_win(self.ivars().get(), |w| {
                w.blink_on = true;
                if w.term.focus_events { let _ = w.pty.write_all(b"\x1b[I"); }
                if w.agent_unseen { w.agent_unseen = false; w.update_agent_dot(); }
                w.redraw_on_show();
            });
            if let Some(mtm) = MainThreadMarker::new() { refresh_tab_numbers(mtm); } // also catches reordering
        }

        #[unsafe(method(windowDidResignKey:))]
        fn window_resigned_key(&self, _n: &NSNotification) {
            with_win(self.ivars().get(), |w| {
                w.blink_on = true;
                if w.term.focus_events { let _ = w.pty.write_all(b"\x1b[O"); }
                w.redraw();
            });
        }

        #[unsafe(method(windowDidBecomeMain:))]
        fn window_became_main(&self, _n: &NSNotification) {
            with_win(self.ivars().get(), |w| w.redraw_on_show());
        }

        #[unsafe(method(windowDidResize:))]
        fn window_resized(&self, _n: &NSNotification) {
            with_win(self.ivars().get(), |w| {
                if w.sync_geometry() { w.redraw_on_show(); }
            });
        }

        #[unsafe(method(windowDidChangeBackingProperties:))]
        fn window_backing_changed(&self, _n: &NSNotification) {
            with_win(self.ivars().get(), |w| {
                w.sync_geometry();
                w.redraw_on_show();
            });
        }

        #[unsafe(method(windowDidChangeScreen:))]
        fn window_screen_changed(&self, _n: &NSNotification) {
            with_win(self.ivars().get(), |w| {
                w.sync_geometry();
                w.redraw_on_show();
            });
        }

        #[unsafe(method(windowDidChangeOcclusionState:))]
        fn window_occlusion_changed(&self, _n: &NSNotification) {
            with_win(self.ivars().get(), |w| w.redraw_on_show());
        }
    }
);

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MTermAppDelegate"]
    struct AppDelegate;

    unsafe impl NSObjectProtocol for AppDelegate {}

    unsafe impl NSApplicationDelegate for AppDelegate {
        #[unsafe(method_id(applicationDockMenu:))]
        fn dock_menu(&self, _sender: &NSApplication) -> Option<Retained<NSMenu>> {
            Some(build_dock_menu(self.mtm(), self, crate::config::get()))
        }

        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn should_terminate_after_last_window(&self, _app: &NSApplication) -> bool { true }

        /// Cmd+Q (and Quit in the Dock menu).
        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _app: &NSApplication) -> NSApplicationTerminateReply {
            let closing = CLOSING.with(|c| c.borrow().clone());
            let (windows, jobs): (usize, Vec<String>) = WINS.with(|m| {
                let m = m.try_borrow();
                let Ok(m) = m else { return (0, Vec::new()) };
                let live: Vec<&Win> = m.values().filter(|w| !closing.contains(&w.id)).collect();
                (live.len(), live.iter().filter_map(|w| w.pty.foreground_job()).collect())
            });
            let job = jobs.first().map(|s| s.as_str());
            if windows == 0 || !should_confirm(crate::config::get().confirm_quit, job) {
                return NSApplicationTerminateReply::TerminateNow;
            }
            let info = if jobs.is_empty() {
                format!("{} will be closed and their shells ended.", if windows == 1 { "Its window".to_string() } else { format!("All {windows} windows") })
            } else {
                let mut names = jobs.clone();
                names.sort();
                names.dedup();
                format!("Still running: {}. Quitting will end {}.", names.join(", "), if jobs.len() == 1 { "it" } else { "them" })
            };
            if ask(self.mtm(), "Quit mTerm?", &info, "Quit") {
                NSApplicationTerminateReply::TerminateNow
            } else {
                NSApplicationTerminateReply::TerminateCancel
            }
        }
    }

    impl AppDelegate {
        #[unsafe(method(newWindow:))]
        fn new_window(&self, _sender: Option<&AnyObject>) { open_window(self.mtm(), Open::Window, None); }

        #[unsafe(method(newTab:))]
        fn new_tab(&self, _sender: Option<&AnyObject>) { open_window(self.mtm(), Open::Tab, None); }

        /// Shell > New Window with Profile: the item's tag is -1 (Default) or the profile's index.
        #[unsafe(method(newWindowWithProfile:))]
        fn new_window_with_profile(&self, sender: &NSMenuItem) { open_with_profile_tag(self.mtm(), Open::Window, sender.tag()); }

        /// Shell > New Tab with Profile.
        #[unsafe(method(newTabWithProfile:))]
        fn new_tab_with_profile(&self, sender: &NSMenuItem) { open_with_profile_tag(self.mtm(), Open::Tab, sender.tag()); }

        /// Create the config file from a commented template if needed and open it in a text editor.
        #[unsafe(method(openConfig:))]
        fn open_config(&self, _sender: Option<&AnyObject>) {
            if let Some(p) = crate::config::ensure_file() {
                let _ = std::process::Command::new("open").arg("-t").arg(p).spawn();
            }
        }

        /// mTerm > Install Zsh Integration…: confirm, then append the source snippet to `.zshrc`.
        #[unsafe(method(installZshIntegration:))]
        fn install_zsh_integration(&self, _sender: Option<&AnyObject>) {
            let mtm = self.mtm();
            let root = crate::integration::default_integration_root();
            let inform = |msg: &str, info: &str| {
                let alert = NSAlert::new(mtm);
                alert.setMessageText(&NSString::from_str(msg));
                alert.setInformativeText(&NSString::from_str(info));
                alert.runModal();
            };
            let Some(zshrc) = crate::integration::resolve_user_zshrc(&root) else {
                inform("Can\u{2019}t install zsh integration", "The HOME environment variable is not available.");
                return;
            };
            let alert = NSAlert::new(mtm);
            alert.setMessageText(ns_string!("Install zsh integration?"));
            alert.setInformativeText(&NSString::from_str(&format!(
                "This adds a line to {} that loads mTerm\u{2019}s integration script. The script runs in every interactive zsh session.",
                zshrc.display())));
            alert.addButtonWithTitle(ns_string!("Install"));
            alert.addButtonWithTitle(ns_string!("Cancel"));
            if alert.runModal() != NSAlertFirstButtonReturn { return; }
            match crate::integration::install_zsh_integration(&root, &zshrc) {
                Ok(crate::integration::ZshInstallOutcome::Installed(p)) =>
                    inform("Zsh integration installed", &format!("Added to {}. Open a new tab to use it.", p.display())),
                Ok(crate::integration::ZshInstallOutcome::AlreadyInstalled(p)) =>
                    inform("Already installed", &format!("{} already loads the integration script.", p.display())),
                Err(e) => inform("Installation failed", &e.to_string()),
            }
        }

        /// Cmd+1..9: the menu item's tag is the tab number.
        #[unsafe(method(selectTab:))]
        fn select_tab(&self, sender: &NSMenuItem) {
            let app = NSApplication::sharedApplication(self.mtm());
            let Some(group) = reference_window(&app).and_then(|w| w.tabGroup()) else { return };
            let wins = group.windows();
            let i = (sender.tag() - 1).max(0) as usize;
            if i < wins.count() { group.setSelectedWindow(Some(&wins.objectAtIndex(i))); }
        }
    }
);

#[derive(Clone, Copy, PartialEq, Debug)]
enum AgentState { None, Idle, Working }

/// Claude Code marks its state with a leading glyph in the terminal title: a star when idle and
/// a spinner (circle quarters or braille dots) while it works. Returns the state and the title
/// without the glyph. Also understands tmux's default `set-titles-string`
/// (`#S:#I:#W - "#T" #{session_alerts}`), where the title is wrapped in the quoted part.
fn split_agent_title(t: &str) -> (AgentState, std::borrow::Cow<'_, str>) {
    use std::borrow::Cow;
    fn glyph(c: char) -> Option<AgentState> {
        match c {
            '\u{2733}' => Some(AgentState::Idle),
            '\u{25D0}'..='\u{25D3}' | '\u{2800}'..='\u{28FF}' => Some(AgentState::Working),
            _ => None,
        }
    }
    let mut it = t.chars();
    if let Some(state) = it.next().and_then(glyph) {
        return (state, Cow::Borrowed(it.as_str().trim_start()));
    }
    let plain = (AgentState::None, Cow::Borrowed(t));
    // The first ` - "` starts #T (a " - " inside the title itself comes later).
    let Some(pos) = t.find(" - \"") else { return plain };
    let (prefix, after) = (&t[..pos + 3], &t[pos + 3..]);
    let Some(end) = after.rfind('"').filter(|&e| e > 0) else { return plain };
    let (inner, suffix) = (&after[1..end], &after[end + 1..]);
    if !is_session_alerts(suffix) { return plain; }
    let mut chars = inner.chars();
    let Some(state) = chars.next().and_then(glyph) else { return plain };
    let rest = chars.as_str();
    // The glyph must stand alone (followed by a space, or nothing), like Claude Code's own title.
    if !(rest.is_empty() || rest.starts_with(' ')) { return plain; }
    (state, Cow::Owned(format!("{prefix}\"{}\"{suffix}", rest.trim_start_matches(' '))))
}

/// `^ *(\d+[#!~]+(,\d+[#!~]+)*)? *$`: what tmux's `#{session_alerts}` leaves after the title.
fn is_session_alerts(s: &str) -> bool {
    let s = s.trim_matches(' ');
    if s.is_empty() { return true; }
    s.split(',').all(|item| {
        let digits = item.bytes().take_while(u8::is_ascii_digit).count();
        let marks = &item[digits..];
        digits > 0 && !marks.is_empty() && marks.bytes().all(|b| matches!(b, b'#' | b'!' | b'~'))
    })
}

/// Result of encoding one key press.
#[derive(Debug, PartialEq, Eq)]
pub enum KeyAction {
    Send(Vec<u8>),  // write bytes to PTY
    Swallow,        // handled, do not write and do not invoke IME
    PassToIme,      // forward event to interpretKeyEvents / NSTextInputClient
}

/// Everything `encode_key` needs about one key event.
pub struct KeyInput<'a> {
    pub key_code: u16,              // macOS virtual keyCode
    pub chars: &'a str,             // event.characters()
    pub chars_ign_mods: &'a str,    // event.charactersIgnoringModifiers()
    pub chars_unshifted: &'a str,   // event.charactersByApplyingModifiers(empty)
    pub shift: bool,
    pub opt: bool,
    pub ctrl: bool,
    pub app_cursor: bool,
    pub option_as_meta: bool,
    pub option_arrows: crate::config::OptionArrows,
    pub ctrl_tab_to_terminal: bool,
    pub modify_other_keys: u8,
    pub kitty_flags: u8,
}

/// The character a US keyboard would give for a macOS virtual key code (letters, digits,
/// punctuation), so shortcuts keep working on layouts that don't produce ASCII (Thai, Lao...).
fn ascii_for_keycode(code: u16) -> Option<char> {
    Some(match code {
        0 => 'a', 1 => 's', 2 => 'd', 3 => 'f', 4 => 'h', 5 => 'g', 6 => 'z', 7 => 'x', 8 => 'c', 9 => 'v',
        11 => 'b', 12 => 'q', 13 => 'w', 14 => 'e', 15 => 'r', 16 => 'y', 17 => 't',
        18 => '1', 19 => '2', 20 => '3', 21 => '4', 22 => '6', 23 => '5', 24 => '=', 25 => '9', 26 => '7',
        27 => '-', 28 => '8', 29 => '0', 30 => ']', 31 => 'o', 32 => 'u', 33 => '[', 34 => 'i', 35 => 'p',
        37 => 'l', 38 => 'j', 39 => '\'', 40 => 'k', 41 => ';', 42 => '\\', 43 => ',', 44 => '/', 45 => 'n',
        46 => 'm', 47 => '.', 50 => '`',
        _ => return None,
    })
}

/// The unshifted ASCII character of a key: from the layout when it is ASCII, else from the US
/// key code.
fn base_ascii(k: &KeyInput) -> Option<char> {
    match k.chars_unshifted.chars().next() {
        Some(c) if c.is_ascii() && !c.is_ascii_control() => Some(c.to_ascii_lowercase()),
        _ => ascii_for_keycode(k.key_code),
    }
}

/// The C0 control a Ctrl+<char> chord produces, if it has one.
fn c0_for(c: char) -> Option<u8> {
    Some(match c {
        '@' | '2' | ' ' => 0,
        'a'..='z' | 'A'..='Z' => c.to_ascii_lowercase() as u8 - b'a' + 1,
        '[' => 0x1b, '\\' => 0x1c, ']' => 0x1d, '^' | '6' => 0x1e, '_' | '-' | '/' => 0x1f,
        _ => return None,
    })
}

/// Encode one key press for the PTY. Pure: no state, no AppKit. Menu shortcuts, the search bar
/// and an active IME composition are handled before this is called.
pub fn encode_key(k: &KeyInput) -> KeyAction {
    use crate::config::OptionArrows;
    use KeyAction::{PassToIme, Send, Swallow};
    let is_func = |c: &char| ('\u{F700}'..='\u{F8FF}').contains(c);
    // AppKit's private-use character for arrows, Home, F-keys...; with Option held `characters`
    // may be composed text, so look at the unmodified one first.
    let func = k.chars_ign_mods.chars().next().filter(is_func).or_else(|| k.chars.chars().next().filter(is_func));
    let meta = k.opt && k.option_as_meta;
    let m = 1 + k.shift as u8 + 2 * meta as u8 + 4 * k.ctrl as u8;
    let m_func = modifier_param(k.shift, k.opt, k.ctrl);
    let send = |s: String| Send(s.into_bytes());

    // Rule 0: a bare Option+Left/Right is a word jump (or the xterm form) in every mode.
    if meta && !k.ctrl && !k.shift {
        let xterm = k.option_arrows == OptionArrows::Xterm;
        match func {
            Some('\u{F702}') => return Send(if xterm { b"\x1b[1;3D".to_vec() } else { b"\x1bb".to_vec() }),
            Some('\u{F703}') => return Send(if xterm { b"\x1b[1;3C".to_vec() } else { b"\x1bf".to_vec() }),
            _ => {}
        }
    }
    let ign_first = k.chars_ign_mods.chars().next();
    let is_return = matches!(k.key_code, 36 | 76);
    let printable_cp = || base_ascii(k).or_else(|| k.chars_unshifted.chars().next());

    if k.kitty_flags & 1 != 0 {
        // Kitty "disambiguate escape codes".
        if let Some(c) = func {
            let seq = if m_func > 1 { modified_key(c, m_func) } else { special_key(c, k.app_cursor, false).map(<[u8]>::to_vec) };
            return seq.map_or(Swallow, Send);
        }
        match k.key_code {
            53 => return send(format!("\x1b[27;{m}u")),
            36 | 76 => return if m > 1 { send(format!("\x1b[13;{m}u")) } else { Send(b"\r".to_vec()) },
            48 => return if m > 1 { send(format!("\x1b[9;{m}u")) } else { Send(b"\t".to_vec()) },
            51 => return if m > 1 { send(format!("\x1b[127;{m}u")) } else { Send(b"\x7f".to_vec()) },
            49 => return if k.ctrl || meta { send(format!("\x1b[32;{m}u")) } else { PassToIme },
            _ => {}
        }
        if k.ctrl || meta {
            if let Some(cp) = printable_cp() { return send(format!("\x1b[{};{m}u", cp as u32)); }
        }
        return if is_ctl_only(k.chars) { Send(k.chars.as_bytes().to_vec()) } else { PassToIme };
    }

    if k.modify_other_keys >= 1 {
        // xterm modifyOtherKeys.
        if let Some(c) = func {
            let seq = if m_func > 1 { modified_key(c, m_func) } else { special_key(c, k.app_cursor, false).map(<[u8]>::to_vec) };
            return seq.map_or(Swallow, Send);
        }
        if k.key_code == 48 && k.shift && !k.ctrl && !k.opt { return Send(b"\x1b[Z".to_vec()); }
        let code = match k.key_code { 48 => Some(9), 36 | 76 => Some(13), 53 => Some(27), 51 => Some(127), _ => None };
        if let (Some(code), true) = (code, m > 1) { return send(format!("\x1b[27;{m};{code}~")); }
        if k.key_code == 49 {
            return if k.ctrl || meta || (k.shift && k.modify_other_keys == 2) { send(format!("\x1b[27;{m};32~")) } else { PassToIme };
        }
        if k.ctrl || meta {
            // The character the chord names: the shifted one with Shift held (Ctrl+Shift+A is 'A').
            let shifted = || ign_first.filter(|c| c.is_ascii_graphic()).or_else(|| base_ascii(k).map(|c| c.to_ascii_uppercase()));
            let ch = if k.shift { shifted() } else { base_ascii(k) };
            if let Some(ch) = ch {
                if k.modify_other_keys == 2 { return send(format!("\x1b[27;{m};{}~", ch as u32)); }
                // Level 1: only chords a plain terminal cannot express get the long form.
                if k.ctrl && !meta {
                    if ch.is_ascii_alphabetic() && k.shift { return send(format!("\x1b[27;{m};{}~", ch.to_ascii_uppercase() as u32)); }
                    if c0_for(ch).is_none() { return send(format!("\x1b[27;{m};{}~", ch as u32)); }
                } else if k.ctrl {
                    return send(format!("\x1b[27;{m};{}~", ch as u32));
                }
            }
        }
    }

    // Legacy encoding (also what modifyOtherKeys level 1 falls back to).
    if meta && !k.ctrl && func.is_none() && !k.chars_ign_mods.is_empty() {
        let mut v = vec![0x1b];
        v.extend_from_slice(k.chars_ign_mods.as_bytes());
        return Send(v);
    }
    if let Some(c) = func {
        if m_func > 1 { return modified_key(c, m_func).map_or(Swallow, Send); }
    }
    if k.key_code == 48 && k.ctrl && !k.opt {
        return if k.ctrl_tab_to_terminal { send(format!("\x1b[27;{m};9~")) }
        else if k.shift { Send(b"\x1b[Z".to_vec()) } else { Send(b"\t".to_vec()) };
    }
    if k.key_code == 51 && k.ctrl { return Send(b"\x08".to_vec()); }
    // Shift+Return: ESC CR, the de-facto "insert newline" sequence (Claude Code etc.).
    if k.shift && !k.ctrl && !k.opt && is_return { return Send(b"\x1b\r".to_vec()); }
    if k.ctrl && !k.opt {
        if k.key_code == 49 { return Send(vec![0]); }
        let shifted = ign_first.filter(|_| k.shift).and_then(c0_for);
        if let Some(b) = shifted.or_else(|| base_ascii(k).and_then(c0_for)) { return Send(vec![b]); }
    }
    let first = func.or_else(|| k.chars.chars().next());
    if let Some(seq) = first.and_then(|c| special_key(c, k.app_cursor, k.shift)) { return Send(seq.to_vec()); }
    if func.is_some() { return Swallow; } // unmapped function key
    if is_ctl_only(k.chars) { return Send(k.chars.as_bytes().to_vec()); }
    PassToIme
}

/// Horizontal wheel to mouse button: AppKit's positive delta scrolls toward the start, like `dy > 0`
/// is up (64): `dx > 0` -> 66 (left), `dx < 0` -> 67 (right).
pub fn hwheel_button(dx: f64) -> Option<u8> {
    if dx > 0.0 { Some(66) } else if dx < 0.0 { Some(67) } else { None }
}

/// Text-area size in physical pixels for TIOCSWINSZ, saturating at what the field can hold.
fn pixel_size(cols: usize, rows: usize, cell: (usize, usize)) -> (u16, u16) {
    let sat = |v: usize| v.min(u16::MAX as usize) as u16;
    (sat(cols * cell.0), sat(rows * cell.1))
}

/// Who receives a menu item's action.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuTarget { Delegate, ContentView, ResponderChain }

/// Pure description of a menu entry (testable without AppKit).
#[allow(dead_code)]
#[derive(Debug, PartialEq, Eq)]
enum MenuEntry { Item { title: String, action: Sel, key: String, target: MenuTarget, tag: isize }, Separator }

fn spec_item(title: &str, action: Sel, key: &str, target: MenuTarget) -> MenuEntry {
    MenuEntry::Item { title: title.to_string(), action, key: key.to_string(), target, tag: 0 }
}

/// Items of the mTerm menu.
fn mterm_menu_spec() -> Vec<MenuEntry> {
    vec![
        spec_item("About mTerm", sel!(orderFrontStandardAboutPanel:), "", MenuTarget::ResponderChain),
        spec_item("Open Config File\u{2026}", sel!(openConfig:), ",", MenuTarget::Delegate),
        spec_item("Install Zsh Integration\u{2026}", sel!(installZshIntegration:), "", MenuTarget::Delegate),
        spec_item("Quit mTerm", sel!(terminate:), "q", MenuTarget::ResponderChain),
    ]
}

/// Items of the Window menu (before AppKit's own additions).
fn window_menu_spec() -> Vec<MenuEntry> {
    let mut v = vec![
        spec_item("Minimize", sel!(performMiniaturize:), "m", MenuTarget::ResponderChain),
        spec_item("Zoom", sel!(performZoom:), "", MenuTarget::ResponderChain),
        MenuEntry::Separator,
        spec_item("Set Title\u{2026}", sel!(setWindowTitle:), "I", MenuTarget::ResponderChain),
        spec_item("Reset Title", sel!(resetWindowTitle:), "", MenuTarget::ResponderChain),
    ];
    for n in 1..=9isize {
        v.push(MenuEntry::Item {
            title: format!("Tab {n}"), action: sel!(selectTab:), key: n.to_string(),
            target: MenuTarget::Delegate, tag: n,
        });
    }
    v
}

/// Items of the titlebar right-click menu.
fn titlebar_context_menu_spec() -> Vec<MenuEntry> {
    vec![
        spec_item("Set Title\u{2026}", sel!(setWindowTitle:), "", MenuTarget::ContentView),
        spec_item("Reset Title", sel!(resetWindowTitle:), "", MenuTarget::ContentView),
    ]
}

/// Build the AppKit item for a spec entry. `delegate` / `content_view` resolve the explicit targets.
fn menu_item_from_spec(
    mtm: MainThreadMarker, e: &MenuEntry, delegate: Option<&AppDelegate>, content_view: Option<&NSView>,
) -> Retained<NSMenuItem> {
    match e {
        MenuEntry::Separator => NSMenuItem::separatorItem(mtm),
        MenuEntry::Item { title, action, key, target, tag } => {
            let i = menu_item(mtm, title, *action, key);
            unsafe {
                match target {
                    MenuTarget::Delegate => i.setTarget(delegate.map(|d| -> &AnyObject { d })),
                    MenuTarget::ContentView => i.setTarget(content_view.map(|v| -> &AnyObject { v })),
                    MenuTarget::ResponderChain => {}
                }
            }
            if *tag != 0 { i.setTag(*tag); }
            i
        }
    }
}

/// Set Title flow: read the prefill (borrow released on return), run the modal (`None` = cancel,
/// else the entered text), then apply the normalized title; `apply` returns false if the window
/// closed meanwhile. Returns true iff a title was applied.
fn prompt_custom_title(
    prefill: impl FnOnce() -> String,
    run_modal: impl FnOnce(&str) -> Option<String>,
    apply: impl FnOnce(Option<String>) -> bool,
) -> bool {
    let prefill = prefill();
    match run_modal(&prefill) {
        Some(text) => apply(normalize_custom_title(&text)),
        None => false,
    }
}

/// Strip control characters and surrounding whitespace; blank -> None.
fn normalize_custom_title(input: &str) -> Option<String> {
    let cleaned: String = input.chars().filter(|c| !c.is_control()).collect();
    let t = cleaned.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// (window title, tab title, agent state) from a custom title and the OSC title.
fn resolve_window_title(custom: Option<&str>, osc: Option<&str>) -> (String, String, AgentState) {
    let agent = osc.map(split_agent_title).map(|(s, _)| s).unwrap_or(AgentState::None);
    if let Some(s) = custom.filter(|s| !s.is_empty()) {
        return (s.to_string(), s.to_string(), agent);
    }
    match osc {
        Some(t) => {
            let (state, text) = split_agent_title(t);
            (text.to_string(), short_tab_title(&text), state)
        }
        None => ("mTerm".into(), "mTerm".into(), AgentState::None),
    }
}

/// Y range (bottom, top) of the titlebar row in window coordinates.
fn titlebar_band(win_h: f64, content_top: f64, close_btn_y: Option<(f64, f64)>) -> (f64, f64) {
    match close_btn_y {
        Some((by0, by1)) if by1 > by0 && win_h >= by1 => {
            let top_pad = win_h - by1;
            ((by0 - top_pad).max(content_top), win_h)
        }
        _ => (content_top, win_h),
    }
}

fn is_titlebar_hit(point: (f64, f64), win_w: f64, y_band: (f64, f64), exclude_max_x: f64) -> bool {
    win_w > 0.0 && y_band.1 > y_band.0
        && point.0 >= exclude_max_x && point.0 <= win_w
        && point.1 >= y_band.0 && point.1 <= y_band.1
}

fn is_context_click(is_right_down: bool, is_left_down: bool, ctrl_held: bool) -> bool {
    is_right_down || (is_left_down && ctrl_held)
}

define_class!(
    /// Terminal window; right-clicking its titlebar offers Set Title / Reset Title.
    #[unsafe(super(NSWindow))]
    #[thread_kind = MainThreadOnly]
    #[name = "MTermWindow"]
    struct TermWindow;

    impl TermWindow {
        #[unsafe(method(sendEvent:))]
        fn send_event(&self, event: &NSEvent) {
            let ty = event.r#type();
            let ctrl = event.modifierFlags().contains(NSEventModifierFlags::Control);
            if is_context_click(ty == NSEventType::RightMouseDown, ty == NSEventType::LeftMouseDown, ctrl) {
                if let Some(content_view) = self.contentView() {
                    let frame = self.frame();
                    let btn_rect = |b: NSWindowButton| self.standardWindowButton(b).map(|b| b.convertRect_toView(b.bounds(), None));
                    let close = btn_rect(NSWindowButton::CloseButton);
                    let exclude_max_x = [close, btn_rect(NSWindowButton::MiniaturizeButton), btn_rect(NSWindowButton::ZoomButton)]
                        .into_iter().flatten().map(|r| r.origin.x + r.size.width).fold(0.0, f64::max);
                    let clr = self.contentLayoutRect();
                    let content_top = clr.origin.y + clr.size.height;
                    let band = titlebar_band(
                        frame.size.height, content_top, close.map(|r| (r.origin.y, r.origin.y + r.size.height)));
                    let p = event.locationInWindow();
                    if is_titlebar_hit((p.x, p.y), frame.size.width, band, exclude_max_x) {
                        let mtm = self.mtm();
                        let menu = NSMenu::initWithTitle(mtm.alloc(), ns_string!(""));
                        for e in titlebar_context_menu_spec() {
                            menu.addItem(&menu_item_from_spec(mtm, &e, None, Some(&content_view)));
                        }
                        NSMenu::popUpContextMenu_withEvent_forView(&menu, event, &content_view);
                        return;
                    }
                }
            }
            unsafe { let _: () = msg_send![super(self), sendEvent: event]; }
        }
    }
);

/// "user@host:~/a/b/c" -> "…/b/c": drop the user@host prefix and keep the last two path parts.
fn short_tab_title(t: &str) -> String {
    let t = match t.split_once(':') {
        Some((pre, rest)) if pre.contains('@') && !pre.contains(' ') => rest,
        _ => t,
    };
    let parts: Vec<&str> = t.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() > 2 && (t.starts_with('/') || t.starts_with('~')) {
        format!("…/{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
    } else {
        t.to_string()
    }
}

fn menu_item(mtm: MainThreadMarker, title: &str, action: Sel, key: &str) -> Retained<NSMenuItem> {
    unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            mtm.alloc(), &NSString::from_str(title), Some(action), &NSString::from_str(key),
        )
    }
}

/// A menu item that opens a submenu of `items`.
fn submenu_item(mtm: MainThreadMarker, title: &str, items: &[Retained<NSMenuItem>]) -> Retained<NSMenuItem> {
    let top = NSMenuItem::new(mtm);
    top.setTitle(&NSString::from_str(title));
    let m = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str(title));
    for i in items { m.addItem(i); }
    top.setSubmenu(Some(&m));
    top
}

fn build_menu(mtm: MainThreadMarker, app: &NSApplication, delegate: &AppDelegate) {
    let menubar = NSMenu::new(mtm);
    let add = |title: &str, items: &[Retained<NSMenuItem>]| -> Retained<NSMenu> {
        let top = NSMenuItem::new(mtm);
        let m = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str(title));
        for i in items { m.addItem(i); }
        top.setSubmenu(Some(&m));
        menubar.addItem(&top);
        m
    };
    // Items with an explicit target work with or without a window; the rest go through the
    // responder chain to the key window.
    let targeted = |title: &str, action: Sel, key: &str| {
        let i = menu_item(mtm, title, action, key);
        unsafe { i.setTarget(Some(delegate)) };
        i
    };
    let from_spec = |spec: Vec<MenuEntry>| -> Vec<Retained<NSMenuItem>> {
        spec.iter().map(|e| menu_item_from_spec(mtm, e, Some(delegate), None)).collect()
    };
    add("mTerm", &from_spec(mterm_menu_spec()));
    let cfg = crate::config::get();
    let mut shell = vec![
        targeted("New Window", sel!(newWindow:), "n"),
        targeted("New Tab", sel!(newTab:), "t"),
    ];
    if !cfg.profiles.is_empty() {
        for (title, action) in [("New Window with Profile", sel!(newWindowWithProfile:)), ("New Tab with Profile", sel!(newTabWithProfile:))] {
            let mut items = vec![targeted("Default", action, "")];
            items[0].setTag(-1);
            items.push(NSMenuItem::separatorItem(mtm));
            for (i, p) in cfg.profiles.iter().enumerate() {
                let item = targeted(&p.name, action, "");
                item.setTag(i as isize);
                items.push(item);
            }
            shell.push(submenu_item(mtm, title, &items));
        }
    }
    shell.push(menu_item(mtm, "Close", sel!(performClose:), "w"));
    add("Shell", &shell);
    add("Edit", &[
        menu_item(mtm, "Copy", sel!(copy:), "c"),
        menu_item(mtm, "Paste", sel!(paste:), "v"),
        menu_item(mtm, "Select All", sel!(selectAll:), "a"),
        menu_item(mtm, "Clear Buffer", sel!(clearBuffer:), "k"),
    ]);
    let mut view_items = vec![
        menu_item(mtm, "Bigger", sel!(zoomIn:), "+"),
        menu_item(mtm, "Smaller", sel!(zoomOut:), "-"),
        menu_item(mtm, "Actual Size", sel!(zoomReset:), "0"),
    ];
    if !cfg.profiles.is_empty() {
        // Untargeted: goes through the responder chain to the key terminal, which also checkmarks it.
        let auto = menu_item(mtm, "Auto (Match Directory)", sel!(switchProfile:), "");
        auto.setTag(-2);
        let default = menu_item(mtm, "Default", sel!(switchProfile:), "");
        default.setTag(-1);
        let mut items = vec![auto, default, NSMenuItem::separatorItem(mtm)];
        for (i, p) in cfg.profiles.iter().enumerate() {
            let item = menu_item(mtm, &p.name, sel!(switchProfile:), "");
            item.setTag(i as isize);
            items.push(item);
        }
        view_items.push(NSMenuItem::separatorItem(mtm));
        view_items.push(submenu_item(mtm, "Switch Profile", &items));
    }
    add("View", &view_items);
    add("Find", &[
        menu_item(mtm, "Find…", sel!(startSearch:), "f"),
        menu_item(mtm, "Find Next", sel!(findNext:), "g"),
        menu_item(mtm, "Find Previous", sel!(findPrevious:), "G"),
    ]);
    add("Navigate", &[
        menu_item(mtm, "Previous Prompt", sel!(previousPrompt:), "\u{F700}"),
        menu_item(mtm, "Next Prompt", sel!(nextPrompt:), "\u{F701}"),
    ]);
    let window_menu = add("Window", &from_spec(window_menu_spec()));
    // AppKit adds Show Tab Bar / Merge All Windows / Move Tab to New Window itself.
    app.setWindowsMenu(Some(&window_menu));
    app.setMainMenu(Some(&menubar));
}

#[derive(Clone, Copy, PartialEq)]
enum Open { Window, Tab }

/// Shell > New Window / Tab with Profile: tag -1 is Default, 0..N a profile; anything else is ignored.
fn open_with_profile_tag(mtm: MainThreadMarker, mode: Open, tag: isize) {
    let cfg = crate::config::get();
    if tag == -1 {
        open_window(mtm, mode, Some(None));
    } else if let Some(p) = usize::try_from(tag).ok().and_then(|i| cfg.profiles.get(i)) {
        open_window(mtm, mode, Some(Some(p)));
    }
}

/// Create a terminal window (or a tab in the key window) with its own shell. Every window,
/// including the first, goes through here. `explicit_profile`: `None` = no explicit choice (Auto,
/// or a tab inherits a pinned profile), `Some(None)` = Default, `Some(Some(p))` = profile `p`.
fn open_window(mtm: MainThreadMarker, mode: Open, explicit_profile: Option<Option<&Profile>>) {
    let app = NSApplication::sharedApplication(mtm);
    let cfg = crate::config::get();
    // The window to inherit size/cwd from and to attach a tab to: the key window, else the main
    // window, else any terminal window (e.g. New Tab from the Dock while another app is frontmost).
    let key = reference_window(&app);
    // A new shell starts where the current one is, and a new tab keeps a pinned profile.
    let reference = key.as_ref().and_then(|w| win_id_of(w)).and_then(|id| with_win(id, |w| {
        // The shell's own OSC 7 report wins (it follows `cd` inside subshells too); else ask the OS.
        let dir = w.term.cwd.clone().filter(|p| p.is_dir()).or_else(|| w.pty.cwd()).filter(|p| p.is_dir());
        (dir, w.profile_source, w.term.theme.profile_name.clone())
    }));
    let inherited = reference.as_ref().and_then(|r| r.0.clone());
    let (cwd, profile, source): (Option<PathBuf>, Option<&Profile>, ProfileSource) = match explicit_profile {
        // A profile whose `cwd` is missing still pins; the shell just starts where it would have.
        Some(Some(p)) => (p.cwd.clone().filter(|d| d.is_dir()).or(inherited), Some(p), ProfileSource::Pinned),
        Some(None) => (inherited, None, ProfileSource::Pinned),
        None => match (mode, &reference) {
            (Open::Tab, Some((_, ProfileSource::Pinned, name))) => {
                (inherited, name.as_deref().and_then(|n| cfg.profile_by_name(n)), ProfileSource::Pinned)
            }
            _ => {
                let match_dir = inherited.clone().or_else(|| std::env::var_os("HOME").map(PathBuf::from));
                (inherited, match_dir.as_deref().and_then(|d| cfg.match_profile_for_cwd(d)), ProfileSource::Auto)
            }
        },
    };
    let theme = cfg.resolve_theme(profile);

    let build = || {
        let id = NEXT_ID.with(|n| { let v = n.get(); n.set(v + 1); v });
        let scale = key.as_ref().map(|w| w.backingScaleFactor())
            .or_else(|| NSScreen::screens(mtm).firstObject().map(|s| s.backingScaleFactor()))
            .or_else(|| NSScreen::mainScreen(mtm).map(|s| s.backingScaleFactor()))
            .unwrap_or(2.0);
        let Some((cw, ch)) = with_gpu(|g| g.cell_px(scale, theme.font_size)) else { return None };
        let pad = pad_px(scale);
        // Same size as the current window; otherwise an 80x24 grid using the real font metrics.
        let (w, h) = match key.as_ref().and_then(|k| k.contentView()) {
            Some(v) => { let s = v.bounds().size; (s.width, s.height) }
            None => ((80.0 * cw as f64 + 2.0 * pad.0) / scale, (24.0 * ch as f64 + 2.0 * pad.1) / scale),
        };

        let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable | NSWindowStyleMask::Resizable;
        let window = unsafe {
            let this = mtm.alloc::<TermWindow>();
            let w: Retained<TermWindow> = msg_send![this, initWithContentRect: NSRect::new(NSPoint::new(200.0, 200.0), NSSize::new(w, h)),
                styleMask: style, backing: NSBackingStoreType::Buffered, defer: false];
            w.into_super()
        };
        window.setTitle(ns_string!("mTerm"));
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTabbingIdentifier(ns_string!("mterm"));

        let view: Retained<TermView> = unsafe {
            let this = mtm.alloc::<TermView>().set_ivars(ViewIvars { id: StdCell::new(id) });
            msg_send![super(this), initWithFrame: NSRect::new(NSPoint::ZERO, NSSize::new(w, h))]
        };
        view.setWantsLayer(true);
        view.registerForDraggedTypes(&NSArray::from_slice(&[unsafe { NSPasteboardTypeFileURL }, unsafe { NSPasteboardTypeString }]));
        window.setContentView(Some(&view));
        let (overlay, badge_label, accent_bar) = make_overlay(mtm, &view);
        // Mouse-moved events for DECSET 1003, only while this window is key and only over the view.
        unsafe {
            let area = NSTrackingArea::initWithRect_options_owner_userInfo(
                mtm.alloc(), NSRect::ZERO,
                NSTrackingAreaOptions::MouseMoved | NSTrackingAreaOptions::ActiveInKeyWindow | NSTrackingAreaOptions::InVisibleRect,
                Some(&view), None);
            view.addTrackingArea(&area);
        }
        let layer: Retained<CAMetalLayer> = unsafe {
            let l: Retained<AnyObject> = msg_send![&*view, layer];
            Retained::cast_unchecked(l)
        };
        let Some(rend) = with_gpu(|g| Renderer::new(layer, g)) else { return None };

        let (cols, rows) = ((((w * scale - 2.0 * pad.0) as usize) / cw).max(2), (((h * scale - 2.0 * pad.1) as usize) / ch).max(1));
        let (xpx, ypx) = pixel_size(cols, rows, (cw, ch));
        let Ok(pty) = Pty::spawn(cols as u16, rows as u16, xpx, ypx, cwd.as_deref()) else { return None };
        let fd = pty.fd;

        let delegate: Retained<WinDelegate> = unsafe {
            let this = mtm.alloc::<WinDelegate>().set_ivars(StdCell::new(id));
            msg_send![super(this), init]
        };
        window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));

        // Read source: wakes this process only when this shell has output.
        let src = unsafe {
            let src = dispatch_source_create(&_dispatch_source_type_read, fd as usize, 0, &_dispatch_main_q);
            dispatch_set_context(src, Box::into_raw(Box::new(SrcCtx { id, fd })).cast());
            dispatch_source_set_event_handler_f(src, on_pty_readable);
            dispatch_source_set_cancel_handler_f(src, on_pty_cancel);
            src
        };

        WINS.with(|m| m.borrow_mut().insert(id, Win {
            id, term: {
                let mut t = Term::new(cols, rows, cfg.scrollback);
                t.base_palette = Box::new(build_palette_from(&theme.ansi));
                t.theme = theme.clone();
                t.cell_px = (cw, ch);
                t
            }, parser: vte::Parser::new(), pty, rend,
            window: window.clone(), _delegate: delegate, src,
            px: (w * scale, h * scale), scale, cell: (cw, ch), pad,
            offset: 0, font_pt: theme.font_size, profile_source: source, zoom_offset: 0.0,
            _overlay: overlay, badge_label, accent_bar, drawn: (0, 0), search: None, sel: None, anchor: None, rect_drag: false, scroll_acc: 0.0, scroll_acc_x: 0.0, mouse_btn: None,
            last_mouse_cell: None, last_mouse_mode: MouseMode::Off, keeping_awake: false, last_notify: None,
            last_draw: std::time::Instant::now(), last_input: None, draw_pending: false, sync_wait: false, blink_on: true, blink_pending: false, agent: AgentState::None, agent_unseen: false, custom_title: None, tab_number: None,
            autoscroll: 0, autoscroll_pending: false, drag_col: 0,
            marked: String::new(), preedit: Vec::new(), frames: 0, shrunk: false,
            show_retry_pending: false, show_retries: 0,
        }));
        unsafe { dispatch_resume(src) };
        Some((window, view, id, w, h, scale))
    };
    let present = |(window, view, id, w, h, scale): (Retained<NSWindow>, Retained<TermView>, u64, f64, f64, f64)| {
        match (mode, key.as_ref()) {
            (Open::Tab, Some(parent)) => {
                if parent.isMiniaturized() { parent.deminiaturize(None); }
                parent.addTabbedWindow_ordered(&window, NSWindowOrderingMode::Above);
            }
            (_, Some(parent)) => {
                // Offset from the current window so they don't stack exactly.
                let f = parent.frame();
                window.setFrameOrigin(NSPoint::new(f.origin.x + 26.0, f.origin.y - 26.0));
            }
            _ => window.center(),
        }
        window.makeKeyAndOrderFront(None);
        window.makeFirstResponder(Some(&view));
        with_win(id, |st| {
            st.update_badge();
            st.update_accent_bar();
            st.update_agent_dot();
            // Use the live post-tab-bar bounds and backing scale (not the pre-tab-bar `(w, h, scale)`):
            // adding the second tab shrinks the content view by the tab bar height (~28pt).
            let (lw, lh, lscale) = st.live_geometry().unwrap_or((w, h, scale));
            st.refit(lw, lh, lscale);
            st.redraw_inner(true);
        });
        refresh_tab_numbers(mtm);
    };
    open_and_present(
        build,
        || app.isActive(),
        || {
            // Activate after setup succeeds, before deminiaturize/makeKeyAndOrderFront, so key status
            // is not restored to a previously key window and they take effect on an active app.
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
        },
        present,
    );
}

// ---- developer test hook: MTERM_TEST_SCRIPT="w,t,t,p,c,p,q" ----
// w = new window, t = new tab, c = close key window, p = print state to stderr, q = quit.
thread_local! { static SCRIPT: RefCell<Vec<char>> = const { RefCell::new(Vec::new()) }; }

extern "C" fn run_script_step(_: *mut c_void) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let Some(action) = SCRIPT.with(|s| { let mut s = s.borrow_mut(); if s.is_empty() { None } else { Some(s.remove(0)) } }) else { return };
    let app = NSApplication::sharedApplication(mtm);
    match action {
        'w' => open_window(mtm, Open::Window, None),
        't' => open_window(mtm, Open::Tab, None),
        'c' => if let Some(w) = app.keyWindow() { w.close(); },
        'p' => {
            let (n, frames): (usize, Vec<(u64, u64)>) = WINS.with(|m| {
                let m = m.borrow();
                let mut f: Vec<(u64, u64)> = m.values().map(|w| (w.id, w.frames * 100 + (w.shrunk as u64) * 10 + w.window.occlusionState().contains(NSWindowOcclusionState::Visible) as u64)).collect();
                f.sort();
                (m.len(), f)
            });
            // Tab-group size of each terminal window: three tabs together read [3, 3, 3].
            let tabs: Vec<usize> = app.windows().iter().filter(|w| win_id_of(w).is_some())
                .map(|w| w.tabGroup().map(|g| g.windows().count()).unwrap_or(1)).collect();
            let selected: Vec<u64> = app.windows().iter().filter(|w| win_id_of(w).is_some())
                .filter_map(|w| w.tabGroup().and_then(|g| g.selectedWindow()).and_then(|s| win_id_of(&s))).collect();
            let mut nums: Vec<(u64, Option<usize>)> = WINS.with(|m| m.borrow().values().map(|w| (w.id, w.tab_number)).collect());
            nums.sort();
            eprintln!("TABNUMS {nums:?}");
            eprintln!("STATE selected_tab={selected:?} wins={n} tab_group_sizes={tabs:?} app_windows={} (id, frames*100+shrunk*10+visible)={frames:?}", app.windows().count());
        }
        // Real action routes (what the menu and the tab bar's "+" button use):
        // W = newWindow:, T = newTab: (both targeted at the app delegate), K = newWindowForTab:
        // through the responder chain (the "+" button), 2 = the "Tab 2" menu item (Cmd+2).
        'W' | 'T' => if let Some(d) = app.delegate() {
            let target: &AnyObject = d.as_ref();
            let sel = if action == 'W' { sel!(newWindow:) } else { sel!(newTab:) };
            eprintln!("sendAction {:?} handled={}", sel, unsafe { app.sendAction_to_from(sel, Some(target), None) });
        },
        'D' => if let Some(d) = app.delegate() {
            let target: &AnyObject = d.as_ref();
            let menu: Option<Retained<NSMenu>> = unsafe { msg_send![target, applicationDockMenu: &*app] };
            let first = menu.as_ref().and_then(|m| m.itemAtIndex(0));
            let title = first.as_ref().map(|i| i.title().to_string()).unwrap_or_default();
            let ok = first.as_ref().is_some_and(|i| title == "New Window" && i.action() == Some(sel!(newWindow:)));
            let n = menu.as_ref().map(|m| m.numberOfItems()).unwrap_or(0);
            eprintln!("DOCK_MENU ok={ok} items={n} title={title}");
            if let (true, Some(m)) = (ok, menu.as_ref()) { m.performActionForItemAtIndex(0); }
        },
        'K' => {
            // Exactly what the tab bar's "+" does, minus needing the app to be frontmost.
            let view = app.windows().iter().find_map(|w| w.contentView().filter(|v| v.downcast_ref::<TermView>().is_some()));
            if let Some(v) = view {
                eprintln!("TermView responds to newWindowForTab: {}", v.respondsToSelector(sel!(newWindowForTab:)));
                let _: () = unsafe { msg_send![&*v, newWindowForTab: Option::<&AnyObject>::None] };
            }
        }
        'M' => {
            // click "Tab 2" in the Window menu
            let menu = app.windowsMenu();
            let titles: Vec<String> = menu.as_ref().map(|m| (0..m.numberOfItems()).filter_map(|i| m.itemAtIndex(i)).map(|it| it.title().to_string()).collect()).unwrap_or_default();
            eprintln!("windows menu items: {titles:?}");
            if let Some(menu) = menu {
                if let Some(i) = (0..menu.numberOfItems()).find(|&i| menu.itemAtIndex(i).is_some_and(|it| it.title().to_string() == "Tab 2")) {
                    let it = menu.itemAtIndex(i).unwrap();
                    eprintln!("Tab 2 item: tag={} enabled={} has_target={} action={:?}", it.tag(), it.isEnabled(), it.target().is_some(), it.action());
                    menu.performActionForItemAtIndex(i);
                }
            }
        }
        // x = type `exit` into the key window's shell
        'x' => if let Some(id) = app.keyWindow().and_then(|w| win_id_of(&w)) { with_win(id, |w| w.send_input(b"exit\r")); },
        // Search: f = open bar, H = type "hello", n/N = next/previous, E = close (Esc), S = print state.
        'f' | 'H' | 'n' | 'N' | 'E' | 'S' => if let Some(id) = app.keyWindow().and_then(|w| win_id_of(&w)).or_else(|| WINS.with(|m| m.borrow().keys().next().copied())) {
            with_win(id, |w| {
                match action {
                    'f' => w.start_search(),
                    'H' => w.search_input("hello"),
                    'n' => w.search_step(1),
                    'N' => w.search_step(-1),
                    'E' => w.close_search(),
                    _ => {}
                }
                let bar: String = w.search_bar().iter().filter(|c| c.attrs & crate::term::WIDE_CONT == 0).map(|c| c.ch).collect();
                let (q, n, cur) = w.search.as_ref().map(|s| (s.query.clone(), s.hits.len(), s.cur)).unwrap_or_default();
                eprintln!("SEARCH {action}: query={q:?} hits={n} cur={cur} offset={} sel={} bar={bar:?}", w.offset, w.sel.is_some());
            });
        },
        'q' => app.terminate(None),
        d @ '1'..='9' => {
            // select tab N in the key window's group
            if let Some(g) = reference_window(&app).and_then(|w| w.tabGroup()) {
                let ws = g.windows();
                let i = d as usize - '1' as usize;
                if i < ws.count() { g.setSelectedWindow(Some(&ws.objectAtIndex(i))); }
            }
        }
        _ => {}
    }
    if SCRIPT.with(|s| !s.borrow().is_empty()) {
        unsafe { dispatch_after_f(dispatch_time(0, 500_000_000), &_dispatch_main_q, std::ptr::null_mut(), run_script_step); }
    }
}

/// Decide whether `Win` must refit for a live `(bounds, scale)` change.
/// Ignores transient degenerate frames (`< 1pt` or non-positive scale).
fn geometry_needs_refit(cur_px: (f64, f64), cur_scale: f64, bounds: (f64, f64), scale: f64) -> Option<(f64, f64)> {
    if bounds.0 < 1.0 || bounds.1 < 1.0 || scale <= 0.0 { return None; }
    let want = ((bounds.0 * scale).max(1.0).round(), (bounds.1 * scale).max(1.0).round());
    (want != cur_px || scale != cur_scale).then_some(want)
}

pub fn run(initial_profile: Option<String>) {
    let mtm = MainThreadMarker::new().expect("main thread");
    // Children are never waited on individually; let the kernel reap them. (Pty::spawn resets
    // this to the default in the child so shells and their jobs behave normally.)
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    let delegate: Retained<AppDelegate> = unsafe { msg_send![mtm.alloc::<AppDelegate>(), init] };
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    build_menu(mtm, &app, &delegate);

    GPU.with(|g| *g.borrow_mut() = Some(Gpu::new().expect("no Metal device")));
    let cfg = crate::config::get();
    let explicit = initial_profile.as_deref().and_then(|name| match cfg.profile_by_name(name) {
        Some(p) => Some(Some(p)),
        None => { eprintln!("mterm: unknown profile '{name}'"); None }
    });
    open_window(mtm, Open::Window, explicit);
    if let Ok(script) = std::env::var("MTERM_TEST_SCRIPT") {
        SCRIPT.with(|s| *s.borrow_mut() = script.split(',').filter_map(|x| x.trim().chars().next()).collect());
        unsafe { dispatch_after_f(dispatch_time(0, 1_500_000_000), &_dispatch_main_q, std::ptr::null_mut(), run_script_step); }
    }
    app.run();
}

/// Pure description of the Dock icon menu (testable without AppKit).
#[derive(Debug, PartialEq, Eq)]
enum DockMenuItem {
    Action { title: String, action: Sel, tag: isize },
    Separator,
    Submenu { title: String, items: Vec<DockMenuItem> },
}

fn dock_menu_spec(profile_names: &[&str]) -> Vec<DockMenuItem> {
    let act = |title: &str, action: Sel, tag: isize| DockMenuItem::Action { title: title.to_string(), action, tag };
    let mut v = vec![act("New Window", sel!(newWindow:), 0), act("New Tab", sel!(newTab:), 0)];
    if !profile_names.is_empty() {
        for (title, action) in [("New Window with Profile", sel!(newWindowWithProfile:)), ("New Tab with Profile", sel!(newTabWithProfile:))] {
            let mut items = vec![act("Default", action, -1), DockMenuItem::Separator];
            items.extend(profile_names.iter().enumerate().map(|(i, n)| act(n, action, i as isize)));
            v.push(DockMenuItem::Submenu { title: title.to_string(), items });
        }
    }
    v
}

fn dock_menu_item(mtm: MainThreadMarker, delegate: &AppDelegate, spec: &DockMenuItem) -> Retained<NSMenuItem> {
    match spec {
        DockMenuItem::Action { title, action, tag } => {
            let i = menu_item(mtm, title, *action, "");
            unsafe { i.setTarget(Some(delegate)) };
            i.setTag(*tag);
            i
        }
        DockMenuItem::Separator => NSMenuItem::separatorItem(mtm),
        DockMenuItem::Submenu { title, items } => {
            let children: Vec<Retained<NSMenuItem>> = items.iter().map(|c| dock_menu_item(mtm, delegate, c)).collect();
            submenu_item(mtm, title, &children)
        }
    }
}

fn build_dock_menu(mtm: MainThreadMarker, delegate: &AppDelegate, cfg: &crate::config::Config) -> Retained<NSMenu> {
    let names: Vec<&str> = cfg.profiles.iter().map(|p| p.name.as_str()).collect();
    let menu = NSMenu::new(mtm);
    for it in dock_menu_spec(&names) { menu.addItem(&dock_menu_item(mtm, delegate, &it)); }
    menu
}

/// Run fallible window setup (`build`) before checking activation state and presenting (`present`).
/// Returns `true` iff `build` returned `Some` and `present` ran.
fn open_and_present<T>(
    build: impl FnOnce() -> Option<T>,
    is_active: impl FnOnce() -> bool,
    activate: impl FnOnce(),
    present: impl FnOnce(T),
) -> bool {
    let Some(built) = build() else { return false };
    if !is_active() { activate(); }
    present(built);
    true
}

/// Reference window choice. Priority: key > main > first non-minimized in `ordered` (front-to-back)
/// > first in `ordered` > first non-minimized in `all` > first in `all`. Tuples: `(win_id, minimized)`.
fn pick_reference_id(key: Option<u64>, main: Option<u64>, ordered: &[(u64, bool)], all: &[(u64, bool)]) -> Option<u64> {
    key.or(main)
        .or_else(|| ordered.iter().find(|w| !w.1).or(ordered.first()).map(|w| w.0))
        .or_else(|| all.iter().find(|w| !w.1).or(all.first()).map(|w| w.0))
}

#[cfg(test)]
mod key_tests {
    use super::{modified_key, modifier_param};
    fn k(c: char, shift: bool, alt: bool, ctrl: bool) -> String {
        String::from_utf8(modified_key(c, modifier_param(shift, alt, ctrl)).unwrap()).unwrap()
    }
    #[test]
    fn modifier_sequences_match_xterm() {
        assert_eq!(k('\u{F703}', false, false, true), "\x1b[1;5C"); // Ctrl+Right
        assert_eq!(k('\u{F702}', true, false, false), "\x1b[1;2D"); // Shift+Left
        assert_eq!(k('\u{F700}', false, true, false), "\x1b[1;3A"); // Option+Up
        assert_eq!(k('\u{F701}', true, true, true), "\x1b[1;8B");   // Shift+Option+Ctrl+Down
        assert_eq!(k('\u{F729}', true, false, false), "\x1b[1;2H"); // Shift+Home
        assert_eq!(k('\u{F72B}', false, false, true), "\x1b[1;5F"); // Ctrl+End
        assert_eq!(k('\u{F728}', false, false, true), "\x1b[3;5~"); // Ctrl+Delete
        assert_eq!(k('\u{F704}', true, false, false), "\x1b[1;2P"); // Shift+F1
        assert_eq!(k('\u{F70F}', false, false, true), "\x1b[24;5~"); // Ctrl+F12
        assert!(modified_key('a', 5).is_none());
    }
}

#[cfg(test)]
mod title_tests {
    use super::short_tab_title;
    #[test]
    fn shortens() {
        assert_eq!(short_tab_title("kpping@Krittanans-MBP:~/programming/mac_terminal"), "…/programming/mac_terminal");
        assert_eq!(short_tab_title("kpping@host:~"), "~");
        assert_eq!(short_tab_title("kpping@host:~/src"), "~/src");
        assert_eq!(short_tab_title("vim file.rs"), "vim file.rs");
    }

    #[test]
    fn splits_claude_state_from_title() {
        use super::{split_agent_title, AgentState::*};
        use std::borrow::Cow;
        assert_eq!(split_agent_title("\u{2733} Claude Code"), (Idle, Cow::Borrowed("Claude Code")));
        assert_eq!(split_agent_title("\u{25D0} Claude Code"), (Working, Cow::Borrowed("Claude Code")));
        assert_eq!(split_agent_title("\u{25D1} Ok"), (Working, Cow::Borrowed("Ok")));
        assert_eq!(split_agent_title("\u{2802} Fix bug"), (Working, Cow::Borrowed("Fix bug")));
        assert_eq!(split_agent_title("~/src"), (None, Cow::Borrowed("~/src")));
        assert_eq!(split_agent_title(""), (None, Cow::Borrowed("")));
    }
}

/// Phase 2 (RED) tests for the pure key encoder and the tmux-aware title splitter
/// (`.workflow/spec.md` §3.3.2, §3.4.4, §3.6.2, §6.2). `encode_key` and `hwheel_button` are stubs.
#[cfg(test)]
mod tmux_tests {
    use super::*;
    use crate::config::OptionArrows;
    use std::borrow::Cow;
    use KeyAction::{PassToIme, Send, Swallow};

    // macOS ANSI virtual key codes.
    const K_A: u16 = 0; const K_B: u16 = 11; const K_RETURN: u16 = 36; const K_TAB: u16 = 48;
    const K_SPACE: u16 = 49; const K_BACKSPACE: u16 = 51; const K_ESC: u16 = 53; const K_KP_ENTER: u16 = 76;
    const K_6: u16 = 22; const K_RBRACKET: u16 = 30; const K_SLASH: u16 = 44; const K_PERIOD: u16 = 47;
    const K_1: u16 = 18; const K_0: u16 = 29; const K_LBRACKET: u16 = 33; const K_BACKSLASH: u16 = 42;
    const K_2: u16 = 19; const K_MINUS: u16 = 27; const K_COMMA: u16 = 43; const K_SEMI: u16 = 41; const K_W: u16 = 13;
    const K_LEFT: u16 = 123; const K_RIGHT: u16 = 124; const K_DOWN: u16 = 125; const K_UP: u16 = 126;
    const K_F1: u16 = 122; const K_F3: u16 = 99; const K_F5: u16 = 96; const K_HOME: u16 = 115; const K_END: u16 = 119;
    const K_PGUP: u16 = 116; const K_DEL: u16 = 117;

    // AppKit private-use function-key characters.
    const UP: &str = "\u{F700}"; const DOWN: &str = "\u{F701}"; const LEFT: &str = "\u{F702}"; const RIGHT: &str = "\u{F703}";
    const F1: &str = "\u{F704}"; const F3: &str = "\u{F706}"; const F5: &str = "\u{F708}"; const DELETE: &str = "\u{F728}";
    const HOME: &str = "\u{F729}"; const END: &str = "\u{F72B}"; const PGUP: &str = "\u{F72C}";
    const UNMAPPED: &str = "\u{F746}";

    /// The modes and settings under test.
    #[derive(Clone, Copy)]
    struct Mode { kitty: u8, mok: u8, arrows: OptionArrows, meta: bool, ctt: bool, app: bool }
    const LEGACY: Mode = Mode { kitty: 0, mok: 0, arrows: OptionArrows::Word, meta: true, ctt: false, app: false };
    const KITTY: Mode = Mode { kitty: 1, ..LEGACY };
    const MOK2: Mode = Mode { mok: 2, ..LEGACY };
    const MOK1: Mode = Mode { mok: 1, ..LEGACY };
    const XTERM: OptionArrows = OptionArrows::Xterm;

    /// One key event. `chars` / `ign` / `unshifted` are what AppKit would report.
    #[derive(Clone, Copy)]
    struct Ev { code: u16, chars: &'static str, ign: &'static str, unshifted: &'static str, shift: bool, opt: bool, ctrl: bool }
    const fn ev(code: u16, chars: &'static str, ign: &'static str, unshifted: &'static str) -> Ev {
        Ev { code, chars, ign, unshifted, shift: false, opt: false, ctrl: false }
    }
    impl Ev {
        const fn shift(self) -> Ev { Ev { shift: true, ..self } }
        const fn opt(self) -> Ev { Ev { opt: true, ..self } }
        const fn ctrl(self) -> Ev { Ev { ctrl: true, ..self } }
    }
    fn enc(e: Ev, m: Mode) -> KeyAction {
        encode_key(&KeyInput {
            key_code: e.code, chars: e.chars, chars_ign_mods: e.ign, chars_unshifted: e.unshifted,
            shift: e.shift, opt: e.opt, ctrl: e.ctrl, app_cursor: m.app, option_as_meta: m.meta,
            option_arrows: m.arrows, ctrl_tab_to_terminal: m.ctt, modify_other_keys: m.mok, kitty_flags: m.kitty,
        })
    }
    fn s(b: &str) -> KeyAction { Send(b.as_bytes().to_vec()) }
    /// Like `enc` for a plain key on the A keycode, with runtime strings (nothing leaked).
    fn enc_owned(chars: &str, ign: &str, unshifted: &str, shift: bool, m: Mode) -> KeyAction {
        encode_key(&KeyInput {
            key_code: K_A, chars, chars_ign_mods: ign, chars_unshifted: unshifted, shift, opt: false, ctrl: false,
            app_cursor: m.app, option_as_meta: m.meta, option_arrows: m.arrows, ctrl_tab_to_terminal: m.ctt,
            modify_other_keys: m.mok, kitty_flags: m.kitty,
        })
    }

    /// Spec §3.6.4: a dropped `2026l` may freeze a pane for at most 250 ms.
    #[test]
    fn sync_timeout_is_250ms() {
        assert_eq!(SYNC_TIMEOUT, std::time::Duration::from_millis(250));
    }

    // Keys.
    const A: Ev = ev(K_A, "a", "a", "a");
    const SHIFT_A: Ev = Ev { code: K_A, chars: "A", ign: "A", unshifted: "a", shift: true, opt: false, ctrl: false };
    const B_CTRL: Ev = Ev { code: K_B, chars: "\u{2}", ign: "b", unshifted: "b", shift: false, opt: false, ctrl: true };
    const B_CTRL_THAI: Ev = Ev { code: K_B, chars: "\u{2}", ign: "ิ", unshifted: "ิ", shift: false, opt: false, ctrl: true };
    const CTRL_SHIFT_A: Ev = Ev { code: K_A, chars: "\u{1}", ign: "A", unshifted: "a", shift: true, opt: false, ctrl: true };
    const ESC: Ev = ev(K_ESC, "\u{1b}", "\u{1b}", "\u{1b}");
    const RETURN: Ev = ev(K_RETURN, "\r", "\r", "\r");
    const TAB: Ev = ev(K_TAB, "\t", "\t", "\t");
    const SHIFT_TAB: Ev = Ev { code: K_TAB, chars: "\u{19}", ign: "\u{19}", unshifted: "\t", shift: true, opt: false, ctrl: false };
    const BACKSPACE: Ev = ev(K_BACKSPACE, "\u{7f}", "\u{7f}", "\u{7f}");
    const SPACE: Ev = ev(K_SPACE, " ", " ", " ");
    const LEFT_K: Ev = ev(K_LEFT, LEFT, LEFT, LEFT);
    const RIGHT_K: Ev = ev(K_RIGHT, RIGHT, RIGHT, RIGHT);
    const UP_K: Ev = ev(K_UP, UP, UP, UP);
    const DOWN_K: Ev = ev(K_DOWN, DOWN, DOWN, DOWN);
    const HOME_K: Ev = ev(K_HOME, HOME, HOME, HOME);
    const END_K: Ev = ev(K_END, END, END, END);
    const F1_KEY: Ev = ev(K_F1, F1, F1, F1);

    #[test]
    fn encode_key_matrix_kitty_disambiguate() {
        let m = KITTY;
        assert_eq!(enc(ESC, m), s("\x1b[27;1u"));
        assert_eq!(enc(RETURN.shift(), m), s("\x1b[13;2u"));
        assert_eq!(enc(RETURN.ctrl(), m), s("\x1b[13;5u"));
        assert_eq!(enc(ev(K_KP_ENTER, "\u{3}", "\u{3}", "\u{3}").shift(), m), s("\x1b[13;2u"), "keypad Enter too");
        assert_eq!(enc(RETURN, m), s("\r"));
        assert_eq!(enc(TAB.ctrl(), m), s("\x1b[9;5u"));
        assert_eq!(enc(SHIFT_TAB.ctrl(), m), s("\x1b[9;6u"));
        assert_eq!(enc(SHIFT_TAB, m), s("\x1b[9;2u"));
        assert_eq!(enc(TAB, m), s("\t"));
        assert_eq!(enc(BACKSPACE, m), s("\x7f"));
        assert_eq!(enc(BACKSPACE.ctrl(), m), s("\x1b[127;5u"));
        assert_eq!(enc(B_CTRL, m), s("\x1b[98;5u"));
        assert_eq!(enc(B_CTRL_THAI, m), s("\x1b[98;5u"), "Thai layout: the US keycode supplies the base char");
        assert_eq!(enc(CTRL_SHIFT_A, m), s("\x1b[97;6u"));
        assert_eq!(enc(B_CTRL.opt(), m), s("\x1b[98;7u"), "Ctrl+Opt+B");
        assert_eq!(enc(A.opt(), m), s("\x1b[97;3u"));
        assert_eq!(enc(A.opt(), Mode { meta: false, ..m }), PassToIme, "Option composes text when it is not Meta");
        assert_eq!(enc(SPACE.ctrl(), m), s("\x1b[32;5u"));
        assert_eq!(enc(SPACE.opt(), m), s("\x1b[32;3u"));
        assert_eq!(enc(SPACE, m), PassToIme);
        assert_eq!(enc(SPACE.shift(), m), PassToIme);
        assert_eq!(enc(ev(K_F3, F3, F3, F3).shift(), m), s("\x1b[1;2R"), "F3 uses the xterm 1;m R form everywhere");
        assert_eq!(enc(ev(K_F3, F3, F3, F3), m), s("\x1bOR"));
        assert_eq!(enc(ev(K_F1, F1, F1, F1).ctrl(), m), s("\x1b[1;5P"));
        assert_eq!(enc(ev(K_F5, F5, F5, F5).shift(), m), s("\x1b[15;2~"));
        assert_eq!(enc(ev(K_DEL, DELETE, DELETE, DELETE), m), s("\x1b[3~"));
        assert_eq!(enc(UP_K, m), s("\x1b[A"));
        assert_eq!(enc(UP_K, Mode { app: true, ..m }), s("\x1bOA"));
        assert_eq!(enc(HOME_K, Mode { app: true, ..m }), s("\x1bOH"));
        assert_eq!(enc(END_K, Mode { app: true, ..m }), s("\x1bOF"));
        assert_eq!(enc(UP_K.ctrl(), m), s("\x1b[1;5A"));
        assert_eq!(enc(UP_K.opt(), m), s("\x1b[1;3A"));
        assert_eq!(enc(UP_K.opt(), Mode { meta: false, ..m }), s("\x1b[1;3A"), "function keys count Option as Alt regardless");
        // Option+Left/Right: rule 0 beats Kitty encoding.
        assert_eq!(enc(LEFT_K.opt(), m), s("\x1bb"));
        assert_eq!(enc(RIGHT_K.opt(), m), s("\x1bf"));
        assert_eq!(enc(LEFT_K.opt(), Mode { arrows: XTERM, ..m }), s("\x1b[1;3D"));
        assert_eq!(enc(RIGHT_K.opt(), Mode { arrows: XTERM, ..m }), s("\x1b[1;3C"));
        assert_eq!(enc(LEFT_K.opt().shift(), m), s("\x1b[1;4D"));
        assert_eq!(enc(RIGHT_K.opt().shift(), m), s("\x1b[1;4C"));
        assert_eq!(enc(LEFT_K.opt().ctrl(), m), s("\x1b[1;7D"), "rule 0 needs a bare Option");
        assert_eq!(enc(A, m), PassToIme);
        assert_eq!(enc(SHIFT_A, m), PassToIme);
        assert_eq!(enc(ev(K_A, UNMAPPED, UNMAPPED, UNMAPPED), m), Swallow, "unmapped function key");
    }

    #[test]
    fn encode_key_matrix_modify_other_keys_2() {
        let m = MOK2;
        assert_eq!(enc(RETURN.shift(), m), s("\x1b[27;2;13~"));
        assert_eq!(enc(RETURN.ctrl(), m), s("\x1b[27;5;13~"));
        assert_eq!(enc(SHIFT_TAB, m), s("\x1b[Z"));
        assert_eq!(enc(TAB.ctrl(), m), s("\x1b[27;5;9~"));
        assert_eq!(enc(SHIFT_TAB.ctrl(), m), s("\x1b[27;6;9~"));
        assert_eq!(enc(ESC.ctrl(), m), s("\x1b[27;5;27~"));
        assert_eq!(enc(BACKSPACE.shift(), m), s("\x1b[27;2;127~"));
        assert_eq!(enc(B_CTRL, m), s("\x1b[27;5;98~"));
        assert_eq!(enc(B_CTRL_THAI, m), s("\x1b[27;5;98~"), "Thai layout");
        assert_eq!(enc(SPACE.ctrl(), m), s("\x1b[27;5;32~"));
        assert_eq!(enc(SPACE.shift(), m), s("\x1b[27;2;32~"));
        assert_eq!(enc(SPACE, m), PassToIme);
        assert_eq!(enc(CTRL_SHIFT_A, m), s("\x1b[27;6;65~"));
        assert_eq!(enc(A.opt(), m), s("\x1b[27;3;97~"));
        assert_eq!(enc(A.opt(), Mode { meta: false, ..m }), PassToIme);
        assert_eq!(enc(LEFT_K.opt(), m), s("\x1bb"));
        assert_eq!(enc(RIGHT_K.opt(), m), s("\x1bf"));
        assert_eq!(enc(LEFT_K.opt(), Mode { arrows: XTERM, ..m }), s("\x1b[1;3D"));
        assert_eq!(enc(LEFT_K.opt().shift(), m), s("\x1b[1;4D"));
        assert_eq!(enc(UP_K, m), s("\x1b[A"));
        assert_eq!(enc(UP_K.shift(), m), s("\x1b[1;2A"));
        assert_eq!(enc(HOME_K, Mode { app: true, ..m }), s("\x1bOH"));
        assert_eq!(enc(A, m), PassToIme);
        assert_eq!(enc(SHIFT_A, m), PassToIme);
        assert_eq!(enc(ev(K_A, UNMAPPED, UNMAPPED, UNMAPPED), m), Swallow);
    }

    #[test]
    fn encode_key_matrix_modify_other_keys_1() {
        let m = MOK1;
        assert_eq!(enc(B_CTRL, m), s("\x02"), "level 1 keeps plain Ctrl+letter as C0");
        assert_eq!(enc(B_CTRL_THAI, m), s("\x02"));
        assert_eq!(enc(RETURN.shift(), m), s("\x1b[27;2;13~"));
        assert_eq!(enc(CTRL_SHIFT_A, m), s("\x1b[27;6;65~"));
        assert_eq!(enc(TAB.ctrl(), m), s("\x1b[27;5;9~"));
        assert_eq!(enc(SHIFT_TAB, m), s("\x1b[Z"));
        assert_eq!(enc(ev(K_PERIOD, ".", ".", ".").ctrl(), m), s("\x1b[27;5;46~"), "Ctrl+. has no C0 code");
        assert_eq!(enc(ev(K_COMMA, ",", ",", ",").ctrl(), m), s("\x1b[27;5;44~"));
        assert_eq!(enc(ev(K_SEMI, ";", ";", ";").ctrl(), m), s("\x1b[27;5;59~"));
        assert_eq!(enc(ev(K_1, "1", "1", "1").ctrl(), m), s("\x1b[27;5;49~"));
        assert_eq!(enc(ev(K_0, "0", "0", "0").ctrl(), m), s("\x1b[27;5;48~"));
        assert_eq!(enc(ev(K_RBRACKET, "\u{1d}", "]", "]").ctrl(), m), s("\x1d"), "Ctrl+] has a C0 code");
        assert_eq!(enc(A.opt(), m), s("\x1ba"), "level 1: Option+key is ESC-prefixed");
        assert_eq!(enc(A.opt(), Mode { meta: false, ..m }), PassToIme);
        assert_eq!(enc(LEFT_K.opt(), m), s("\x1bb"));
        assert_eq!(enc(LEFT_K.opt().shift(), m), s("\x1b[1;4D"));
        assert_eq!(enc(A, m), PassToIme);
        assert_eq!(enc(SHIFT_A, m), PassToIme);
    }

    #[test]
    fn encode_key_matrix_legacy() {
        let m = LEGACY;
        assert_eq!(enc(RETURN.shift(), m), s("\x1b\r"), "Shift+Return keeps the Claude Code newline");
        assert_eq!(enc(ev(K_KP_ENTER, "\u{3}", "\u{3}", "\u{3}").shift(), m), s("\x1b\r"));
        assert_eq!(enc(RETURN, m), s("\r"));
        assert_eq!(enc(TAB, m), s("\t"));
        assert_eq!(enc(SHIFT_TAB, m), s("\x1b[Z"));
        assert_eq!(enc(ESC, m), s("\x1b"));
        assert_eq!(enc(BACKSPACE, m), s("\x7f"));
        assert_eq!(enc(BACKSPACE.ctrl(), m), s("\x08"));
        // Ctrl -> C0.
        assert_eq!(enc(SPACE.ctrl(), m), s("\x00"));
        assert_eq!(enc(B_CTRL, m), s("\x02"));
        assert_eq!(enc(B_CTRL_THAI, m), s("\x02"), "Ctrl+B tmux prefix works on the Thai layout");
        assert_eq!(enc(CTRL_SHIFT_A, m), s("\x01"));
        assert_eq!(enc(ev(K_A, "\u{1}", "a", "a").ctrl(), m), s("\x01"));
        assert_eq!(enc(ev(K_RBRACKET, "\u{1d}", "]", "]").ctrl(), m), s("\x1d"));
        assert_eq!(enc(ev(K_LBRACKET, "\u{1b}", "[", "[").ctrl(), m), s("\x1b"));
        assert_eq!(enc(ev(K_BACKSLASH, "\u{1c}", "\\", "\\").ctrl(), m), s("\x1c"));
        assert_eq!(enc(ev(K_6, "6", "6", "6").ctrl(), m), s("\x1e"));
        assert_eq!(enc(ev(K_6, "\u{1e}", "^", "6").ctrl().shift(), m), s("\x1e"), "Ctrl+^");
        assert_eq!(enc(ev(K_SLASH, "/", "/", "/").ctrl(), m), s("\x1f"));
        assert_eq!(enc(ev(K_MINUS, "-", "-", "-").ctrl(), m), s("\x1f"));
        assert_eq!(enc(ev(K_MINUS, "_", "_", "-").ctrl().shift(), m), s("\x1f"), "Ctrl+_");
        assert_eq!(enc(ev(K_2, "2", "2", "2").ctrl(), m), s("\x00"));
        // Option.
        assert_eq!(enc(LEFT_K.opt(), m), s("\x1bb"));
        assert_eq!(enc(RIGHT_K.opt(), m), s("\x1bf"));
        assert_eq!(enc(LEFT_K.opt(), Mode { arrows: XTERM, ..m }), s("\x1b[1;3D"));
        assert_eq!(enc(RIGHT_K.opt(), Mode { arrows: XTERM, ..m }), s("\x1b[1;3C"));
        assert_eq!(enc(LEFT_K.opt().shift(), m), s("\x1b[1;4D"));
        assert_eq!(enc(RIGHT_K.opt().shift(), m), s("\x1b[1;4C"));
        assert_eq!(enc(LEFT_K.opt(), Mode { meta: false, ..m }), s("\x1b[1;3D"), "function keys count Option as Alt regardless");
        assert_eq!(enc(ev(K_PGUP, PGUP, PGUP, PGUP).opt(), m), s("\x1b[5;3~"), "Option+PageUp used to be swallowed");
        assert_eq!(enc(ev(K_F1, F1, F1, F1).opt(), m), s("\x1b[1;3P"));
        assert_eq!(enc(ev(K_F5, F5, F5, F5).opt(), m), s("\x1b[15;3~"));
        assert_eq!(enc(ev(K_DEL, DELETE, DELETE, DELETE).opt(), m), s("\x1b[3;3~"));
        assert_eq!(enc(HOME_K.opt(), m), s("\x1b[1;3H"));
        assert_eq!(enc(END_K.opt().shift(), m), s("\x1b[1;4F"));
        assert_eq!(enc(UP_K.opt(), m), s("\x1b[1;3A"));
        assert_eq!(enc(DOWN_K.opt().shift(), m), s("\x1b[1;4B"));
        assert_eq!(enc(ev(K_1, "¡", "1", "1").opt(), m), s("\x1b1"));
        assert_eq!(enc(ev(K_W, "∑", "w", "w").opt(), m), s("\x1bw"));
        assert_eq!(enc(ev(K_COMMA, "≤", "<", ",").opt().shift(), m), s("\x1b<"));
        assert_eq!(enc(BACKSPACE.opt(), m), s("\x1b\x7f"));
        assert_eq!(enc(A.opt(), Mode { meta: false, ..m }), PassToIme);
        // Home / End honor application cursor mode.
        assert_eq!(enc(HOME_K, m), s("\x1b[H"));
        assert_eq!(enc(END_K, m), s("\x1b[F"));
        assert_eq!(enc(HOME_K, Mode { app: true, ..m }), s("\x1bOH"));
        assert_eq!(enc(END_K, Mode { app: true, ..m }), s("\x1bOF"));
        assert_eq!(enc(UP_K, m), s("\x1b[A"));
        assert_eq!(enc(UP_K, Mode { app: true, ..m }), s("\x1bOA"));
        assert_eq!(enc(F1_KEY, m), s("\x1bOP"));
        assert_eq!(enc(ev(K_DEL, DELETE, DELETE, DELETE), m), s("\x1b[3~"));
        assert_eq!(enc(UP_K.ctrl(), m), s("\x1b[1;5A"));
        assert_eq!(enc(UP_K.shift(), m), s("\x1b[1;2A"));
        // Ctrl+Tab: without extended keys it is only delivered here when AppKit let it through.
        assert_eq!(enc(TAB.ctrl(), m), s("\t"));
        assert_eq!(enc(SHIFT_TAB.ctrl(), m), s("\x1b[Z"));
        assert_eq!(enc(TAB.ctrl(), Mode { ctt: true, ..m }), s("\x1b[27;5;9~"));
        assert_eq!(enc(SHIFT_TAB.ctrl(), Mode { ctt: true, ..m }), s("\x1b[27;6;9~"));
        // Text and unknown keys.
        assert_eq!(enc(A, m), PassToIme);
        assert_eq!(enc(SHIFT_A, m), PassToIme);
        assert_eq!(enc(SPACE, m), PassToIme);
        assert_eq!(enc(ev(K_A, UNMAPPED, UNMAPPED, UNMAPPED), m), Swallow);
        assert_eq!(enc(ev(K_A, UNMAPPED, UNMAPPED, UNMAPPED).opt(), m), Swallow, "an unknown function key stays swallowed with Option");
    }

    /// Every mode combination the encoder can be in.
    fn all_modes() -> Vec<Mode> {
        let mut v = Vec::new();
        for kitty in [0u8, 1] {
            for mok in [0u8, 1, 2] {
                for arrows in [OptionArrows::Word, OptionArrows::Xterm] {
                    for meta in [false, true] {
                        for ctt in [false, true] {
                            for app in [false, true] { v.push(Mode { kitty, mok, arrows, meta, ctt, app }); }
                        }
                    }
                }
            }
        }
        v
    }

    #[test]
    fn encode_key_property_invariants() {
        let modes = all_modes();
        assert_eq!(modes.len(), 2 * 3 * 2 * 2 * 2 * 2);
        for m in &modes {
            let ctx = format!("kitty {} mok {} arrows {:?} meta {} ctt {} app {}", m.kitty, m.mok, m.arrows, m.meta, m.ctt, m.app);
            // Plain text always goes to the IME.
            for c in (0x21u8..=0x7e).map(|b| b as char) {
                let st = c.to_string();
                assert_eq!(enc_owned(&st, &st, &st, false, *m), PassToIme, "{c:?}: {ctx}");
                if c.is_ascii_alphabetic() {
                    let upper = c.to_ascii_uppercase().to_string();
                    assert_eq!(enc_owned(&upper, &upper, &st, true, *m), PassToIme, "Shift+{c:?}: {ctx}");
                }
            }
            assert_eq!(enc(A, *m), PassToIme, "{ctx}");
            assert_eq!(enc(SHIFT_A, *m), PassToIme, "{ctx}");
            assert_eq!(enc(SPACE, *m), PassToIme, "{ctx}");
            assert_eq!(enc(ev(K_A, "ก", "ก", "ก"), *m), PassToIme, "Thai text: {ctx}");
            assert_eq!(enc(ev(K_A, "日", "日", "日"), *m), PassToIme, "CJK text: {ctx}");
            // Rule 0 needs option_as_meta: without it Option counts as Alt on function keys, in every mode.
            if !m.meta {
                assert_eq!(enc(LEFT_K.opt(), *m), s("\x1b[1;3D"), "Opt+Left without Meta: {ctx}");
                assert_eq!(enc(RIGHT_K.opt(), *m), s("\x1b[1;3C"), "Opt+Right without Meta: {ctx}");
            }
            // Option+Left/Right (rule 0) is identical in every mode.
            if m.meta {
                let (l, r) = if m.arrows == OptionArrows::Word { ("\x1bb", "\x1bf") } else { ("\x1b[1;3D", "\x1b[1;3C") };
                assert_eq!(enc(LEFT_K.opt(), *m), s(l), "Opt+Left: {ctx}");
                assert_eq!(enc(RIGHT_K.opt(), *m), s(r), "Opt+Right: {ctx}");
                assert_eq!(enc(LEFT_K.opt().shift(), *m), s("\x1b[1;4D"), "Opt+Shift+Left: {ctx}");
                assert_eq!(enc(RIGHT_K.opt().shift(), *m), s("\x1b[1;4C"), "Opt+Shift+Right: {ctx}");
            }
            // Ctrl+B (tmux prefix) on both layouts.
            let want_ctrl_b = if m.kitty & 1 != 0 { "\x1b[98;5u" } else if m.mok == 2 { "\x1b[27;5;98~" } else { "\x02" };
            assert_eq!(enc(B_CTRL, *m), s(want_ctrl_b), "Ctrl+B: {ctx}");
            assert_eq!(enc(B_CTRL_THAI, *m), s(want_ctrl_b), "Ctrl+B (Thai): {ctx}");
            // Ctrl+Tab.
            let want_ctrl_tab = if m.kitty & 1 != 0 { "\x1b[9;5u" } else if m.mok > 0 || m.ctt { "\x1b[27;5;9~" } else { "\t" };
            assert_eq!(enc(TAB.ctrl(), *m), s(want_ctrl_tab), "Ctrl+Tab: {ctx}");
            // Home/End honor application cursor everywhere (unmodified).
            let (h, e) = if m.app { ("\x1bOH", "\x1bOF") } else { ("\x1b[H", "\x1b[F") };
            assert_eq!(enc(HOME_K, *m), s(h), "Home: {ctx}");
            assert_eq!(enc(END_K, *m), s(e), "End: {ctx}");
            // Unmapped function-key characters never leak.
            assert_eq!(enc(ev(K_A, UNMAPPED, UNMAPPED, UNMAPPED), *m), Swallow, "{ctx}");
        }
        // `option_arrows` and `ctrl_tab_to_terminal` only change what they are named for.
        for m in &modes {
            let other = Mode { arrows: if m.arrows == OptionArrows::Word { OptionArrows::Xterm } else { OptionArrows::Word }, ..*m };
            for e in [A, SHIFT_A, B_CTRL, HOME_K, UP_K.opt(), LEFT_K.opt().shift(), RETURN.shift(), CTRL_SHIFT_A, F1_KEY.ctrl(), SPACE.ctrl()] {
                assert_eq!(enc(e, *m), enc(e, other), "option_arrows must only affect Option+Left/Right");
            }
            let other = Mode { ctt: !m.ctt, ..*m };
            for e in [A, B_CTRL, LEFT_K.opt(), RETURN.shift(), HOME_K, SHIFT_TAB] {
                assert_eq!(enc(e, *m), enc(e, other), "ctrl_tab_to_terminal must only affect Ctrl+Tab");
            }
        }
        // Random events: never panic, never send nothing, and the encoder is a pure function.
        let strs: [&'static str; 12] = ["", "a", "A", "\u{1}", "\u{1b}", "\r", "\t", "\u{7f}", "ก", "\u{F700}", "\u{F746}", "日本"];
        let mut seed = 0xBADC0FFEE0DDF00Du64;
        let mut rnd = |n: usize| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; (seed % n as u64) as usize };
        for _ in 0..20_000 {
            let e = Ev { code: rnd(130) as u16, chars: strs[rnd(strs.len())], ign: strs[rnd(strs.len())], unshifted: strs[rnd(strs.len())],
                         shift: rnd(2) == 1, opt: rnd(2) == 1, ctrl: rnd(2) == 1 };
            let m = modes[rnd(modes.len())];
            let a = enc(e, m);
            assert_eq!(a, enc(e, m), "encode_key must be pure");
            if let Send(v) = &a { assert!(!v.is_empty(), "Send(empty) for {:?} {:?}", e.code, e.chars); }
        }
    }

    #[test]
    fn hwheel_button_direction() {
        assert_eq!(hwheel_button(1.0), Some(66));
        assert_eq!(hwheel_button(-1.0), Some(67));
        assert_eq!(hwheel_button(0.0), None);
        assert_eq!(hwheel_button(-0.0), None);
        assert_eq!(hwheel_button(0.001), Some(66));
        assert_eq!(hwheel_button(-250.0), Some(67));
        assert_eq!(hwheel_button(f64::NAN), None);
    }

    #[test]
    fn split_agent_title_tmux_formats() {
        use AgentState::{Idle, None as NoAgent, Working};
        let borrowed = |(state, t): (AgentState, Cow<str>), want_state: AgentState, want: &str| {
            assert_eq!((state, &*t), (want_state, want));
            assert!(matches!(t, Cow::Borrowed(_)), "{want:?} should not allocate");
        };
        let owned = |(state, t): (AgentState, Cow<str>), want_state: AgentState, want: &str| {
            assert_eq!((state, &*t), (want_state, want));
        };
        // Direct titles (Claude Code in a plain terminal).
        borrowed(split_agent_title("\u{2810} Claude Code"), Working, "Claude Code");
        borrowed(split_agent_title("\u{2733} Claude Code"), Idle, "Claude Code");
        borrowed(split_agent_title("\u{25D1} Claude Code"), Working, "Claude Code");
        // tmux's default set-titles-string: #S:#I:#W - "#T" #{session_alerts}
        owned(split_agent_title("sess:0:bash - \"\u{2810} Claude Code\" "), Working, "sess:0:bash - \"Claude Code\" ");
        owned(split_agent_title("sess:0:bash - \"\u{2810} Claude Code\" 1!"), Working, "sess:0:bash - \"Claude Code\" 1!");
        owned(split_agent_title("sess:0:bash - \"\u{2810} Claude Code\" 1!,3#"), Working, "sess:0:bash - \"Claude Code\" 1!,3#");
        owned(split_agent_title("sess:0:bash - \"\u{2810} Fix login - add tests\" "), Working, "sess:0:bash - \"Fix login - add tests\" ");
        owned(split_agent_title("sess:1:zsh - \"\u{2733} Claude Code\" "), Idle, "sess:1:zsh - \"Claude Code\" ");
        owned(split_agent_title("sess:0:bash - \"\u{2810} Claude Code\""), Working, "sess:0:bash - \"Claude Code\"");
        owned(split_agent_title("sess:0:bash - \"\u{2810} x\"   12#~,4!  "), Working, "sess:0:bash - \"x\"   12#~,4!  ");
        owned(split_agent_title("s:0:b - \"\u{2810} say \"hi\" now\" "), Working, "s:0:b - \"say \"hi\" now\" ");
        owned(split_agent_title("s:0:x - \"\u{2810}\" "), Working, "s:0:x - \"\" ");
        owned(split_agent_title("a - b:0:c - \"\u{25D2}   Spaced\" 2~"), Working, "a - b:0:c - \"Spaced\" 2~");
        // Not an agent: untouched, and borrowed.
        borrowed(split_agent_title("sess:0:bash - \"vim file.rs\" "), NoAgent, "sess:0:bash - \"vim file.rs\" ");
        borrowed(split_agent_title("~/src"), NoAgent, "~/src");
        borrowed(split_agent_title(""), NoAgent, "");
        borrowed(split_agent_title("a - b"), NoAgent, "a - b");
        // Close, but not the tmux format: leave alone.
        borrowed(split_agent_title("sess:0:bash - \"\u{2810}Claude\" "), NoAgent, "sess:0:bash - \"\u{2810}Claude\" ");
        borrowed(split_agent_title("sess:0:bash - \"\u{2810} Claude Code\" garbage"), NoAgent, "sess:0:bash - \"\u{2810} Claude Code\" garbage");
        borrowed(split_agent_title("sess:0:bash - \"\u{2810} Claude Code\" 1"), NoAgent, "sess:0:bash - \"\u{2810} Claude Code\" 1");
        borrowed(split_agent_title("sess:0:bash - \"\u{2810} Claude Code\" 1!x"), NoAgent, "sess:0:bash - \"\u{2810} Claude Code\" 1!x");
        borrowed(split_agent_title("sess:0:bash - \"\u{2810} Claude Code\" !"), NoAgent, "sess:0:bash - \"\u{2810} Claude Code\" !");
        borrowed(split_agent_title("sess:0:bash - \"\u{2810} Claude Code"), NoAgent, "sess:0:bash - \"\u{2810} Claude Code");
        borrowed(split_agent_title("sess:0:bash - \u{2810} Claude Code"), NoAgent, "sess:0:bash - \u{2810} Claude Code");
        borrowed(split_agent_title("sess:0:bash - \"Claude Code\" "), NoAgent, "sess:0:bash - \"Claude Code\" ");
    }
}

#[cfg(test)]
mod geometry_tests {
    use super::geometry_needs_refit;

    #[test]
    fn geometry_needs_refit_detects_tab_bar_resize_scale_and_ignores_degenerate() {
        // Exact match -> no refit.
        assert_eq!(geometry_needs_refit((1600.0, 1200.0), 2.0, (800.0, 600.0), 2.0), None);
        // Tab bar appeared (28pt height drop) -> must refit.
        assert_eq!(geometry_needs_refit((1600.0, 1200.0), 2.0, (800.0, 572.0), 2.0), Some((1600.0, 1144.0)));
        // Display scale changed (2x -> 1x) even if pixel count matched -> must refit.
        assert_eq!(geometry_needs_refit((1600.0, 1200.0), 2.0, (1600.0, 1200.0), 1.0), Some((1600.0, 1200.0)));
        // Display scale changed (1x -> 2x) at same point bounds -> must refit.
        assert_eq!(geometry_needs_refit((800.0, 600.0), 1.0, (800.0, 600.0), 2.0), Some((1600.0, 1200.0)));
        // Transient 0x0 or sub-1pt layout frames are ignored.
        assert_eq!(geometry_needs_refit((1600.0, 1200.0), 2.0, (0.0, 0.0), 2.0), None);
        assert_eq!(geometry_needs_refit((1600.0, 1200.0), 2.0, (800.0, 0.5), 2.0), None);
        assert_eq!(geometry_needs_refit((1600.0, 1200.0), 2.0, (800.0, 600.0), 0.0), None);
    }
}

/// Phase 2 (RED) tests for the pure zoom helpers behind per-profile `font_size`
/// (`.workflow/spec.md` §5.1, §6.9, §8).
#[cfg(test)]
mod profile_tests {
    use super::*;

    #[test]
    fn effective_font_pt_is_unclamped_until_zoomed() {
        // Offset 0: the profile's font_size as written (4..=200), never clamped to the zoom rails.
        for base in [4.0, 6.0, 12.0, 13.5, 72.0, 80.0, 200.0] {
            assert_eq!(effective_font_pt(base, 0.0), base, "base {base}");
        }
        assert_eq!(effective_font_pt(80.0, 0.0), 80.0, "font_size = 80 opens at 80pt, as today");
        assert_eq!(effective_font_pt(4.0, 0.0), 4.0);
        // Offset != 0: base + offset, clamped to 6..=72.
        assert_eq!(effective_font_pt(12.0, 2.0), 14.0);
        assert_eq!(effective_font_pt(12.0, -3.0), 9.0);
        assert_eq!(effective_font_pt(70.0, 5.0), 72.0);
        assert_eq!(effective_font_pt(10.0, -8.0), 6.0);
        assert_eq!(effective_font_pt(80.0, -8.0), 72.0, "a big-font profile zoomed out lands on the rail");
        assert_eq!(effective_font_pt(4.0, 1.0), 6.0, "a tiny-font profile zoomed in lands on the rail");
        assert_eq!(effective_font_pt(200.0, 1.0), 72.0);
        // Profile switch keeps the offset: 12pt zoomed +2 -> a 16pt profile shows 18pt.
        assert_eq!(effective_font_pt(16.0, 2.0), 18.0);
        assert_eq!(effective_font_pt(12.0, 2.0), 14.0);
        assert_eq!(effective_font_pt(16.0, 0.0), 16.0, "Cmd+0 (offset 0) shows the new profile's size");
    }

    #[test]
    fn zoom_next_rails_directions_and_offsets() {
        // --- font_size = 80 is above the rail: Cmd+ must not shrink it to 72, Cmd- steps down to 72.
        assert_eq!(zoom_next(80.0, 80.0, 1.0), None, "Cmd+ at 80pt does nothing");
        assert_eq!(zoom_next(80.0, 80.0, -1.0), Some((72.0, -8.0)), "Cmd- at 80pt moves to 72pt (offset -8)");
        assert_eq!(zoom_next(200.0, 200.0, 1.0), None);
        assert_eq!(zoom_next(200.0, 200.0, -1.0), Some((72.0, -128.0)));
        assert_eq!(zoom_next(80.0, 80.0, 5.0), None);

        // --- font_size = 4 is below the rail: Cmd- must not grow it to 6, Cmd+ steps up to 6.
        assert_eq!(zoom_next(4.0, 4.0, -1.0), None, "Cmd- at 4pt does nothing");
        assert_eq!(zoom_next(4.0, 4.0, 1.0), Some((6.0, 2.0)), "Cmd+ at 4pt moves to 6pt (offset +2)");
        assert_eq!(zoom_next(5.0, 5.0, -1.0), None);
        assert_eq!(zoom_next(5.5, 5.5, 1.0), Some((6.5, 1.0)), "inside the rails again: a normal step");

        // --- Ordinary steps.
        assert_eq!(zoom_next(12.0, 12.0, 1.0), Some((13.0, 1.0)));
        assert_eq!(zoom_next(12.0, 12.0, -1.0), Some((11.0, -1.0)));
        assert_eq!(zoom_next(13.0, 12.0, 1.0), Some((14.0, 2.0)));
        assert_eq!(zoom_next(14.0, 12.0, -1.0), Some((13.0, 1.0)));
        assert_eq!(zoom_next(13.0, 12.0, -1.0), Some((12.0, 0.0)), "stepping back to the base returns to offset 0");
        assert_eq!(zoom_next(12.0, 12.0, 2.5), Some((14.5, 2.5)), "any delta size works");

        // --- Rails: holding Cmd+ at 72 and Cmd- at 6 never builds a phantom offset.
        for base in [12.0, 16.0] {
            assert_eq!(zoom_next(72.0, base, 1.0), None, "Cmd+ at 72pt");
            assert_eq!(zoom_next(6.0, base, -1.0), None, "Cmd- at 6pt");
            assert_eq!(zoom_next(71.5, base, 1.0), Some((72.0, 72.0 - base)), "the last step lands exactly on the rail");
            assert_eq!(zoom_next(6.5, base, -1.0), Some((6.0, 6.0 - base)));
            assert_eq!(zoom_next(72.0, base, -1.0), Some((71.0, 71.0 - base)), "and the other direction still works");
            assert_eq!(zoom_next(6.0, base, 1.0), Some((7.0, 7.0 - base)));
        }
        // Repeated presses: the first walks to the rail, every later one is a no-op.
        let (mut pt, base, mut off) = (60.0, 12.0, 48.0);
        let mut moves = 0;
        for _ in 0..40 {
            match zoom_next(pt, base, 1.0) { Some((p, o)) => { pt = p; off = o; moves += 1; } None => {} }
        }
        assert_eq!((pt, off, moves), (72.0, 60.0, 12), "12 steps from 60 to 72, then nothing");
        let (mut pt, mut off, mut moves) = (9.0, -3.0, 0);
        for _ in 0..40 {
            match zoom_next(pt, 12.0, -1.0) { Some((p, o)) => { pt = p; off = o; moves += 1; } None => {} }
        }
        assert_eq!((pt, off, moves), (6.0, -6.0, 3));
    }

    #[test]
    fn zoom_offset_survives_profile_switches_and_round_trips() {
        // 12pt profile, zoomed in twice: offset +2.
        let (mut pt, mut off) = (12.0, 0.0);
        for _ in 0..2 { let (p, o) = zoom_next(pt, 12.0, 1.0).unwrap(); pt = p; off = o; }
        assert_eq!((pt, off), (14.0, 2.0));
        // Switch to a 16pt profile: the offset is kept, so 18pt.
        pt = effective_font_pt(16.0, off);
        assert_eq!(pt, 18.0);
        // Zooming continues from there, relative to the NEW base.
        assert_eq!(zoom_next(pt, 16.0, 1.0), Some((19.0, 3.0)));
        // Switch to a profile whose size would leave the rails: clamp.
        assert_eq!(effective_font_pt(72.0, off), 72.0);
        assert_eq!(effective_font_pt(4.0, -5.0), 6.0);
        // Zoomed out and back in to exactly the base: offset 0 means "follow the profile unclamped".
        let (p, o) = zoom_next(13.0, 12.0, -1.0).unwrap();
        assert_eq!((p, o), (12.0, 0.0));
        assert_eq!(effective_font_pt(80.0, o), 80.0, "offset 0 on a big-font profile is unclamped again");

        // Property: for any base, zoom start and sequence of steps, `effective_font_pt(base, offset)` is the pt we are at,
        // pt stays within the rails once it has moved, and the offset equals `pt - base`.
        let mut seed = 0x2545F4914F6CDD1Du64;
        let mut next = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed };
        for _ in 0..300 {
            let base = 4.0 + (next() % 393) as f64 * 0.5; // 4.0 ..= 200.0 in half steps
            let (mut pt, mut off) = (base, 0.0);
            for _ in 0..60 {
                let delta = [1.0, -1.0, 2.0, -0.5][(next() % 4) as usize];
                let before = (pt, off);
                match zoom_next(pt, base, delta) {
                    Some((p, o)) => {
                        assert!((6.0..=72.0).contains(&p), "base {base} pt {} delta {delta}: {p}", before.0);
                        assert!(if delta > 0.0 { p > before.0 } else { p < before.0 }, "a step moves in its own direction");
                        assert!((o - (p - base)).abs() < 1e-9, "offset is pt - base");
                        assert!((effective_font_pt(base, o) - p).abs() < 1e-9, "the offset reproduces the size");
                        pt = p; off = o;
                    }
                    None => {
                        // Blocked only at a rail in the direction of travel.
                        let cand = (pt + delta).clamp(6.0, 72.0);
                        assert!(if delta > 0.0 { cand <= pt } else { cand >= pt }, "base {base} pt {pt} delta {delta} blocked for no reason");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod dock_menu_tests {
    use super::*;
    use objc2::ClassType;

    fn act(title: &str, action: Sel, tag: isize) -> DockMenuItem {
        DockMenuItem::Action { title: title.to_string(), action, tag }
    }

    #[test]
    fn dock_menu_spec_without_profiles() {
        assert_eq!(dock_menu_spec(&[]), vec![
            act("New Window", sel!(newWindow:), 0),
            act("New Tab", sel!(newTab:), 0),
        ]);
    }

    #[test]
    fn dock_menu_spec_with_profiles() {
        let sub = |title: &str, a: Sel| DockMenuItem::Submenu { title: title.to_string(), items: vec![
            act("Default", a, -1),
            DockMenuItem::Separator,
            act("work", a, 0),
            act("prod", a, 1),
        ]};
        assert_eq!(dock_menu_spec(&["work", "prod"]), vec![
            act("New Window", sel!(newWindow:), 0),
            act("New Tab", sel!(newTab:), 0),
            sub("New Window with Profile", sel!(newWindowWithProfile:)),
            sub("New Tab with Profile", sel!(newTabWithProfile:)),
        ]);
    }

    #[test]
    fn dock_menu_spec_preserves_order_and_unicode_names() {
        let names = ["งาน", "zeta", "🚀 Prod", "alpha"];
        let spec = dock_menu_spec(&names);
        assert_eq!(spec.len(), 4);
        assert_eq!(spec[0], act("New Window", sel!(newWindow:), 0));
        assert_eq!(spec[1], act("New Tab", sel!(newTab:), 0));
        for (idx, (title, sel)) in [("New Window with Profile", sel!(newWindowWithProfile:)),
                                    ("New Tab with Profile", sel!(newTabWithProfile:))].into_iter().enumerate() {
            match &spec[2 + idx] {
                DockMenuItem::Submenu { title: t, items } => {
                    assert_eq!(t, title);
                    assert_eq!(items.len(), 2 + names.len());
                    assert_eq!(items[0], act("Default", sel, -1));
                    assert_eq!(items[1], DockMenuItem::Separator);
                    for (i, n) in names.iter().enumerate() {
                        assert_eq!(items[2 + i], act(n, sel, i as isize));
                    }
                }
                other => panic!("expected submenu, got {other:?}"),
            }
        }
    }

    #[test]
    fn open_and_present_skips_activation_on_build_failure() {
        let log = std::cell::RefCell::new(Vec::<&'static str>::new());
        let r = open_and_present(
            || { log.borrow_mut().push("build"); None::<i32> },
            || { log.borrow_mut().push("is_active"); false },
            || log.borrow_mut().push("activate"),
            |_v| log.borrow_mut().push("present"),
        );
        assert!(!r);
        assert_eq!(*log.borrow(), vec!["build"]);
    }

    #[test]
    fn open_and_present_activates_inactive_app_after_build_before_present() {
        let log = std::cell::RefCell::new(Vec::<&'static str>::new());
        let r = open_and_present(
            || { log.borrow_mut().push("build"); Some(42) },
            || { log.borrow_mut().push("is_active"); false },
            || log.borrow_mut().push("activate"),
            |val| { assert_eq!(val, 42); log.borrow_mut().push("present"); },
        );
        assert!(r);
        assert_eq!(*log.borrow(), vec!["build", "is_active", "activate", "present"]);
    }

    #[test]
    fn open_and_present_skips_activate_when_already_active() {
        let log = std::cell::RefCell::new(Vec::<&'static str>::new());
        let r = open_and_present(
            || { log.borrow_mut().push("build"); Some(42) },
            || { log.borrow_mut().push("is_active"); true },
            || log.borrow_mut().push("activate"),
            |val| { assert_eq!(val, 42); log.borrow_mut().push("present"); },
        );
        assert!(r);
        assert_eq!(*log.borrow(), vec!["build", "is_active", "present"]);
    }

    #[test]
    fn pick_reference_id_priority() {
        // key wins over everything, even when absent from ordered/all
        assert_eq!(pick_reference_id(Some(9), Some(2), &[(1, false)], &[(1, false)]), Some(9));
        assert_eq!(pick_reference_id(Some(9), None, &[(1, false)], &[(1, false)]), Some(9));
        assert_eq!(pick_reference_id(Some(9), None, &[], &[]), Some(9));
        assert_eq!(pick_reference_id(None, Some(7), &[], &[]), Some(7));
        // key/main win even when their own id is miniaturized in ordered/all
        assert_eq!(pick_reference_id(Some(9), Some(2), &[(1, false), (9, true), (3, false)], &[(1, false), (9, true), (3, false)]), Some(9));
        assert_eq!(pick_reference_id(None, Some(2), &[(1, false), (2, true), (3, false)], &[(1, false), (2, true), (3, false)]), Some(2));
        // main wins next, even when absent from ordered/all
        assert_eq!(pick_reference_id(None, Some(7), &[(1, false)], &[(1, false)]), Some(7));
        // frontmost non-minimized in ordered (skips minimized front window)
        assert_eq!(pick_reference_id(None, None, &[(1, true), (2, false), (3, false)], &[(5, false)]), Some(2));
        // all minimized in ordered: first in ordered
        assert_eq!(pick_reference_id(None, None, &[(4, true), (3, true)], &[(5, false)]), Some(4));
        // empty ordered: first non-minimized in all
        assert_eq!(pick_reference_id(None, None, &[], &[(5, true), (6, false), (7, false)]), Some(6));
        // empty ordered, all minimized: first in all
        assert_eq!(pick_reference_id(None, None, &[], &[(5, true), (6, true)]), Some(5));
        // empty inputs
        assert_eq!(pick_reference_id(None, None, &[], &[]), None);
    }

    #[test]
    fn app_delegate_responds_to_application_dock_menu() {
        let cls = AppDelegate::class();
        for s in [sel!(applicationDockMenu:), sel!(newWindow:), sel!(newTab:),
                  sel!(newWindowWithProfile:), sel!(newTabWithProfile:)] {
            assert!(cls.responds_to(s), "AppDelegate must respond to {s:?}");
        }
    }

    // ---- zsh menu + custom title (AC-5..AC-9) ----
    #[test]
    fn app_delegate_responds_to_install_zsh_integration() {
        assert!(AppDelegate::class().responds_to(sel!(installZshIntegration:)));
    }

    #[test]
    fn normalize_custom_title_cases() {
        assert_eq!(normalize_custom_title("  build  "), Some("build".to_string()));
        assert_eq!(normalize_custom_title("a\u{7}b\nc\td"), Some("abcd".to_string()));
        assert_eq!(normalize_custom_title("\u{1b}[31m x"), Some("[31m x".to_string()));
        assert_eq!(normalize_custom_title("\u{7} x \u{7}"), Some("x".to_string()));
        assert_eq!(normalize_custom_title(""), None);
        assert_eq!(normalize_custom_title(" \t\n\u{7} "), None);
        assert_eq!(normalize_custom_title("  日本語 ✳ "), Some("日本語 ✳".to_string()));
    }

    #[test]
    fn resolve_window_title_custom_pins_window_and_tab() {
        let (w, t, a) = resolve_window_title(Some("Mine"), Some("user@host:~/a/b/c"));
        assert_eq!((w.as_str(), t.as_str(), a), ("Mine", "Mine", AgentState::None));
        let (w, t, a) = resolve_window_title(Some("Mine"), None);
        assert_eq!((w.as_str(), t.as_str(), a), ("Mine", "Mine", AgentState::None));
    }

    #[test]
    fn resolve_window_title_custom_still_extracts_agent_state() {
        let (w, t, a) = resolve_window_title(Some("Mine"), Some("\u{2733} Claude Code"));
        assert_eq!((w.as_str(), t.as_str(), a), ("Mine", "Mine", AgentState::Idle));
        let (_, _, a) = resolve_window_title(Some("Mine"), Some("\u{280B} Claude Code"));
        assert_eq!(a, AgentState::Working);
    }

    #[test]
    fn resolve_window_title_automatic_when_custom_none_or_empty() {
        for custom in [None, Some("")] {
            let (w, t, a) = resolve_window_title(custom, Some("user@host:~/a/b/c"));
            assert_eq!((w.as_str(), t.as_str(), a), ("user@host:~/a/b/c", "…/b/c", AgentState::None));
            let (w, t, a) = resolve_window_title(custom, Some("\u{2733} Claude Code"));
            assert_eq!((w.as_str(), t.as_str(), a), ("Claude Code", "Claude Code", AgentState::Idle));
            let (w, t, a) = resolve_window_title(custom, None);
            assert_eq!((w.as_str(), t.as_str(), a), ("mTerm", "mTerm", AgentState::None));
        }
    }

    #[test]
    fn term_view_responds_to_title_actions() {
        let cls = TermView::class();
        assert!(cls.responds_to(sel!(setWindowTitle:)));
        assert!(cls.responds_to(sel!(resetWindowTitle:)));
    }

    #[test]
    fn term_window_subclasses_nswindow() {
        let sup = TermWindow::class().superclass().expect("TermWindow has a superclass");
        assert_eq!(sup, NSWindow::class());
    }

    #[test]
    fn titlebar_band_with_and_without_tab_bar() {
        // no tab bar: content starts right under the titlebar row
        assert_eq!(titlebar_band(600.0, 568.0, Some((574.0, 592.0))), (568.0, 600.0));
        // tab bar between content_top and titlebar row is excluded
        assert_eq!(titlebar_band(600.0, 540.0, Some((574.0, 592.0))), (566.0, 600.0));
    }

    #[test]
    fn titlebar_band_falls_back_to_content_top() {
        assert_eq!(titlebar_band(600.0, 568.0, None), (568.0, 600.0));
        assert_eq!(titlebar_band(600.0, 568.0, Some((592.0, 574.0))), (568.0, 600.0));
        assert_eq!(titlebar_band(580.0, 540.0, Some((574.0, 592.0))), (540.0, 580.0));
    }

    #[test]
    fn titlebar_hit_classification() {
        let band = (566.0, 600.0);
        let excl = 70.0; // right edge of traffic lights
        assert!(is_titlebar_hit((300.0, 585.0), 800.0, band, excl));
        assert!(is_titlebar_hit((70.0, 566.0), 800.0, band, excl)); // inclusive edges
        assert!(is_titlebar_hit((800.0, 600.0), 800.0, band, excl));
        assert!(!is_titlebar_hit((300.0, 550.0), 800.0, band, excl)); // tab bar
        assert!(!is_titlebar_hit((300.0, 200.0), 800.0, band, excl)); // content
        assert!(!is_titlebar_hit((30.0, 585.0), 800.0, band, excl)); // traffic lights
        assert!(!is_titlebar_hit((801.0, 585.0), 800.0, band, excl)); // out of bounds
        assert!(!is_titlebar_hit((300.0, 601.0), 800.0, band, excl));
        assert!(!is_titlebar_hit((300.0, 585.0), 0.0, band, excl)); // zero width
        assert!(!is_titlebar_hit((300.0, 585.0), 800.0, (600.0, 600.0), excl)); // empty band
    }

    #[test]
    fn context_click_truth_table() {
        assert!(!is_context_click(false, false, false));
        assert!(!is_context_click(false, false, true));
        assert!(!is_context_click(false, true, false));
        assert!(is_context_click(false, true, true));
        assert!(is_context_click(true, false, false));
        assert!(is_context_click(true, false, true));
        assert!(is_context_click(true, true, false));
        assert!(is_context_click(true, true, true));
    }

    #[test]
    fn resolve_window_title_pins_verbatim_and_handles_tmux_osc() {
        let (w, t, a) = resolve_window_title(Some("user@host:~/a/b/c"), Some("other"));
        assert_eq!((w.as_str(), t.as_str(), a), ("user@host:~/a/b/c", "user@host:~/a/b/c", AgentState::None));
        let osc = "sess:0:bash - \"\u{2733} Claude Code\" ";
        let (w, t, a) = resolve_window_title(None, Some(osc));
        assert_eq!(a, AgentState::Idle);
        assert_eq!(w, "sess:0:bash - \"Claude Code\" ");
        assert_eq!(t, "sess:0:bash - \"Claude Code\" ");
        let (w, t, a) = resolve_window_title(Some("user@host:~/a/b/c"), Some(osc));
        assert_eq!((w.as_str(), t.as_str(), a), ("user@host:~/a/b/c", "user@host:~/a/b/c", AgentState::Idle));
    }

    fn item<'a>(spec: &'a [MenuEntry], title: &str) -> (usize, &'a MenuEntry) {
        spec.iter().enumerate().find(|(_, e)| matches!(e, MenuEntry::Item { title: t, .. } if t == title))
            .unwrap_or_else(|| panic!("menu has {title:?}"))
    }

    fn entry(title: &str, action: Sel, key: &str, target: MenuTarget) -> MenuEntry {
        MenuEntry::Item { title: title.to_string(), action, key: key.to_string(), target, tag: 0 }
    }

    fn fn_body<'a>(src: &'a str, sig: &str, end: &str) -> &'a str {
        let src = &src[..src.find("mod dock_menu_tests").unwrap()];
        let start = src.find(sig).unwrap_or_else(|| panic!("source has {sig}"));
        let rest = &src[start..];
        &rest[..rest.find(end).unwrap_or(rest.len())]
    }

    #[test]
    fn mterm_menu_has_install_zsh_integration_below_open_config() {
        let spec = mterm_menu_spec();
        let (cfg_i, _) = item(&spec, "Open Config File\u{2026}");
        let (i, e) = item(&spec, "Install Zsh Integration\u{2026}");
        assert_eq!(i, cfg_i + 1);
        assert_eq!(e, &entry("Install Zsh Integration\u{2026}", sel!(installZshIntegration:), "", MenuTarget::Delegate));
    }

    #[test]
    fn window_menu_has_title_items_after_zoom_separator_before_tabs() {
        let spec = window_menu_spec();
        let (zoom, _) = item(&spec, "Zoom");
        let (set, e) = item(&spec, "Set Title\u{2026}");
        let (reset, r) = item(&spec, "Reset Title");
        let (tab1, _) = item(&spec, "Tab 1");
        assert_eq!(e, &entry("Set Title\u{2026}", sel!(setWindowTitle:), "I", MenuTarget::ResponderChain));
        assert_eq!(r, &entry("Reset Title", sel!(resetWindowTitle:), "", MenuTarget::ResponderChain));
        assert!(spec[zoom + 1..set].contains(&MenuEntry::Separator), "separator between Zoom and Set Title");
        assert!(zoom < set && set < reset && reset < tab1);
        item(&spec, "Minimize");
        for n in 1..=9isize {
            let title = format!("Tab {n}");
            let (i, e) = item(&spec, &title);
            assert!(i > reset, "{title} after Reset Title");
            assert_eq!(e, &MenuEntry::Item {
                title: title.clone(), action: sel!(selectTab:), key: n.to_string(),
                target: MenuTarget::Delegate, tag: n,
            });
        }
    }

    #[test]
    fn menus_are_built_from_their_specs() {
        let src = include_str!("view.rs");
        let build = fn_body(src, "fn build_menu(", "\n}\n");
        assert!(build.contains("mterm_menu_spec()"), "build_menu must use mterm_menu_spec()");
        assert!(build.contains("window_menu_spec()"), "build_menu must use window_menu_spec()");
    }

    #[test]
    fn set_window_title_uses_prompt_custom_title() {
        let src = include_str!("view.rs");
        let body = fn_body(src, "fn set_window_title(", "\n        }\n");
        assert!(body.contains("prompt_custom_title("), "set_window_title must call prompt_custom_title(");
    }

    #[test]
    fn term_window_send_event_uses_titlebar_context_menu_spec() {
        let src = include_str!("view.rs");
        let body = fn_body(src, "struct TermWindow;", "\n);");
        assert!(body.contains("titlebar_context_menu_spec()"), "TermWindow must build its menu from titlebar_context_menu_spec()");
    }

    #[test]
    fn titlebar_context_menu_items_target_content_view() {
        assert_eq!(titlebar_context_menu_spec(), vec![
            entry("Set Title\u{2026}", sel!(setWindowTitle:), "", MenuTarget::ContentView),
            entry("Reset Title", sel!(resetWindowTitle:), "", MenuTarget::ContentView),
        ]);
    }

    #[test]
    fn open_window_builds_term_window() {
        let src = include_str!("view.rs");
        let body = &src[src.find("fn open_window(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("alloc::<TermWindow>()") || body.contains("TermWindow::alloc"), "open_window must allocate a TermWindow");
    }

    #[test]
    fn prompt_custom_title_drops_borrow_before_modal_and_reacquires_after() {
        use std::cell::RefCell;
        let state = RefCell::new(Some("old".to_string()));
        let mut applied = None;
        let ok = prompt_custom_title(
            || state.borrow().clone().unwrap_or_default(),
            |prefill| {
                assert_eq!(prefill, "old");
                assert!(state.try_borrow_mut().is_ok(), "WINS borrow must be released before run_modal");
                Some("  new\u{7} ".to_string())
            },
            |t| { *state.borrow_mut() = t.clone(); applied = t; true },
        );
        assert!(ok);
        assert_eq!(applied.as_deref(), Some("new"));
        assert_eq!(state.borrow().as_deref(), Some("new"));
    }

    #[test]
    fn prompt_custom_title_cancel_and_closed_window() {
        let mut called = false;
        assert!(!prompt_custom_title(|| String::new(), |_| None, |_| { called = true; true }));
        assert!(!called, "cancel must not apply");
        // blank input applies None (reset)
        let mut got = Some("x".to_string());
        assert!(prompt_custom_title(|| "p".into(), |_| Some("  ".into()), |t| { got = t; true }));
        assert_eq!(got, None);
        // window closed during the modal: apply reports false
        assert!(!prompt_custom_title(|| String::new(), |_| Some("t".into()), |_| false));
    }
}
