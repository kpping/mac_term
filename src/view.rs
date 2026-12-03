//! AppKit window, view, input, and the event loop (libdispatch read source on the PTY fd).
//! Idle cost: zero — the process sleeps in the run loop until the PTY, a key,
//! or a window event wakes it.
use std::cell::{Cell as StdCell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_foundation::*;
use objc2_quartz_core::CAMetalLayer;

use crate::gpu::{pad_px, Gpu, Renderer, ViewParams};
use crate::pty::Pty;
use crate::term::{Cell, Hit, MouseMode, Term, INVERSE, UNDERLINE};

/// Minimum time between frames while output streams in (~125 fps). Input-driven redraws are never delayed.
const READ_BUDGET: std::time::Duration = std::time::Duration::from_millis(4);
/// How long after the last keypress/click a program may set the clipboard (OSC 52).
const OSC52_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);
/// Half-period of a blinking cursor.
const BLINK_MS: i64 = 530;
const MIN_FRAME: std::time::Duration = std::time::Duration::from_millis(8);
/// How long a synchronized update (DECSET 2026) may hold back drawing before we show the screen anyway.
const SYNC_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1000);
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
    /// `scrolled_total` and `offset` as of the last frame actually drawn. Mouse positions refer to
    /// what the user saw, so they map through these, not through newer unseen output.
    drawn: (u64, usize),
    search: Option<Search>,
    sel: Option<Selection>,
    anchor: Option<Pos>,
    /// The drag in progress started with Cmd+Option: select a rectangle.
    rect_drag: bool,
    scroll_acc: f64,
    mouse_btn: Option<u8>,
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

/// The terminal window actions should apply to: key, else main, else any.
fn reference_window(app: &NSApplication) -> Option<Retained<NSWindow>> {
    app.keyWindow().filter(|w| win_id_of(w).is_some())
        .or_else(|| app.mainWindow().filter(|w| win_id_of(w).is_some()))
        .or_else(|| app.windows().iter().find(|w| win_id_of(w).is_some()))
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
        if !st.term.reply.is_empty() {
            let r = std::mem::take(&mut st.term.reply);
            let _ = st.pty.write_all(&r);
        }
        if std::mem::take(&mut st.term.bell) { ring_bell(); }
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
            let delta = (st.term.scrolled_total - before) as usize;
            st.offset = (st.offset + delta).min(st.term.scrollback.len());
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

/// One-shot follow-up after a tab/window was shown but its occlusion state hadn't caught up yet.
extern "C" fn on_show_retry(ctx: *mut c_void) {
    with_win(ctx as u64, |st| {
        if !st.shrunk { return; } // something already redrew it
        // A key window that is on screen is showing, whatever occlusionState still says.
        let force = st.window.isKeyWindow() && st.window.isVisible();
        st.redraw_inner(force);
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
        '\u{F728}' => b"\x1b[3~", '\u{F729}' => b"\x1b[H", '\u{F72B}' => b"\x1b[F",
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

    /// Record Claude Code's state and show it as a colored dot on the tab: orange while it works,
    /// green once it finished in a tab you weren't looking at (cleared when you switch to it).
    fn set_agent(&mut self, state: AgentState) {
        let before = (self.agent, self.agent_unseen);
        if self.agent == AgentState::Working && state == AgentState::Idle && !self.window.isKeyWindow() {
            self.agent_unseen = true;
        }
        if state == AgentState::Working || state == AgentState::None { self.agent_unseen = false; }
        if (self.agent == AgentState::Working) != (state == AgentState::Working) {
            keep_awake_adjust(if state == AgentState::Working { 1 } else { -1 });
        }
        self.agent = state;
        if before != (self.agent, self.agent_unseen) { self.update_agent_dot(); }
    }

    /// Rebuild the tab's accessory: a small status dot (Claude Code) and the Cmd+N shortcut hint.
    fn update_agent_dot(&mut self) {
        let Some(mtm) = MainThreadMarker::new() else { return };
        let (color, tip) = match (self.agent, self.agent_unseen) {
            (AgentState::Working, _) => (Some(NSColor::systemOrangeColor()), "Claude: working"),
            (_, true) => (Some(NSColor::systemGreenColor()), "Claude: finished"),
            _ => (None, ""),
        };
        let tab = self.window.tab();
        let mut views: Vec<Retained<NSView>> = Vec::new();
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
        let tip = NSString::from_str(tip);
        tab.setToolTip(if color.is_some() { Some(&tip) } else { None });
    }

    fn set_tab_number(&mut self, n: Option<usize>) {
        if self.tab_number != n {
            self.tab_number = n;
            self.update_agent_dot();
        }
    }

    /// Cursor shape and whether it blinks: the program's DECSCUSR request, else the config.
    fn cursor_look(&self) -> (crate::config::CursorShape, bool) {
        let cfg = crate::config::get();
        self.term.cursor_override.unwrap_or((cfg.cursor_style, cfg.cursor_blink))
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

    /// Redraw because the window just became key or its occlusion changed. A native tab switch can
    /// deliver these before AppKit marks the window Visible, which would skip the draw and leave the
    /// shrunk 1x1 drawable stretched on screen; so retry once on the next main-queue turn.
    fn redraw_on_show(&mut self) {
        let before = self.frames;
        self.redraw();
        if self.frames == before && self.shrunk {
            unsafe { dispatch_async_f(&_dispatch_main_q, self.id as *mut c_void, on_show_retry); }
        }
    }

    fn redraw_inner(&mut self, force: bool) {
        self.last_draw = std::time::Instant::now();
        self.ensure_blink();
        if self.term.title_dirty {
            self.term.title_dirty = false;
            if let Some(t) = self.term.title.clone() {
                // Claude Code puts its state in the title as a leading glyph (a spinner while it
                // works, a star when idle). Show that as a dot on the tab instead of letting the
                // glyph flicker in the title text.
                let (state, text) = split_agent_title(&t);
                self.window.setTitle(&NSString::from_str(text));
                // Tabs truncate from the end, so keep them short and informative.
                self.window.tab().setTitle(Some(&NSString::from_str(&short_tab_title(text))));
                self.set_agent(state);
            }
        }
        // A hidden tab or minimized window isn't drawn: nothing would show it, and the rows stay
        // dirty so the next visible frame catches up. (Output keeps being parsed.)
        if !force && !self.window.occlusionState().contains(NSWindowOcclusionState::Visible) {
            // A hidden tab shouldn't pin two full-size screen buffers: shrink its drawable pool to
            // 1x1 (acquiring one drawable makes the layer reallocate). The next visible frame
            // restores the size and redraws everything.
            if !self.shrunk && self.frames > 0 {
                self.shrunk = true;
                self.rend.layer.setDrawableSize(NSSize::new(1.0, 1.0));
                drop(self.rend.layer.nextDrawable());
            }
            return;
        }
        if self.shrunk {
            self.shrunk = false;
            self.rend.layer.setDrawableSize(NSSize::new(self.px.0, self.px.1));
        }
        self.offset = self.offset.min(self.term.scrollback.len());
        self.drawn = (self.term.scrolled_total, self.offset);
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
        self.frames += 1;
        let (rend, term, px, scale) = (&mut self.rend, &mut self.term, self.px, self.scale);
        with_gpu(|g| g.render(rend, term, px, scale, &vp));
        // Stamp the END of the frame: render blocks on the display (nextDrawable), and counting
        // that time would let the next frame start immediately, so a flood would never get a
        // stretch of unblocked draining and the child would stall on a full PTY buffer.
        self.last_draw = std::time::Instant::now();
    }

    fn sel_range(&self, s: &Selection) -> (Pos, Pos) { sel_range(&self.term, s) }

    fn resize(&mut self, w: f64, h: f64, scale: f64) {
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
        if cols != self.term.cols || rows != self.term.rows {
            self.term.resize(cols, rows);
            self.pty.resize(cols as u16, rows as u16);
            self.sel = None;
            self.rescan(0);
        }
        self.term.mark_all_dirty();
        self.redraw();
    }

    // ---- zoom, clear, select all ----
    /// Cmd +/-/0: change this window's font size (`None` = reset) and refit the grid.
    fn zoom(&mut self, delta: Option<f64>) {
        let pt = match delta { Some(d) => (self.font_pt + d).clamp(6.0, 72.0), None => crate::config::get().font_size };
        if pt == self.font_pt { return; }
        self.font_pt = pt;
        let (w, h) = (self.px.0 / self.scale, self.px.1 / self.scale);
        self.resize(w, h, self.scale);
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
            self.dirty_redraw();
        }
    }

    /// Close the bar and leave the current hit selected (so Cmd+C copies it).
    fn close_search(&mut self) {
        let Some(sr) = self.search.take() else { return };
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
            if matches!(self.term.mouse, MouseMode::Drag | MouseMode::Motion) {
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
        if let Some(btn) = self.mouse_btn.take() {
            self.report(btn, true, false, mods, row, col);
        }
        self.anchor = None;
        self.autoscroll = 0;
    }

    fn scroll(&mut self, dy_pt: f64, row: usize, col: usize, mods: NSEventModifierFlags) {
        self.scroll_acc += dy_pt;
        let line_pt = self.cell.1 as f64 / self.scale;
        let n = (self.scroll_acc / line_pt) as i64;
        if n == 0 { return; }
        self.scroll_acc -= n as f64 * line_pt;
        if self.reporting(mods) {
            for _ in 0..n.unsigned_abs().min(20) { self.report(if n > 0 { 64 } else { 65 }, false, false, mods, row, col); }
        } else if self.term.on_alt {
            // Alternate screen without mouse mode (less, man): wheel acts as arrow keys.
            let up: &[u8] = if self.term.app_cursor { b"\x1bOA" } else { b"\x1b[A" };
            let dn: &[u8] = if self.term.app_cursor { b"\x1bOB" } else { b"\x1b[B" };
            for _ in 0..n.unsigned_abs().min(20) { let _ = self.pty.write_all(if n > 0 { up } else { dn }); }
        } else {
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
        if self.agent == AgentState::Working { keep_awake_adjust(-1); }
    }
}

thread_local! {
    /// (tabs whose Claude Code is working, the live "no idle sleep" activity token).
    static KEEP_AWAKE: RefCell<(usize, Option<Retained<ProtocolObject<dyn objc2::runtime::NSObjectProtocol>>>)> = const { RefCell::new((0, None)) };
}

/// Stop the Mac from idle-sleeping while any tab's Claude Code is working, so long builds finish.
/// The display may still sleep, and closing the lid still sleeps. No timers: it only reacts to
/// the working/idle transitions already derived from the tab title.
fn keep_awake_adjust(delta: isize) {
    KEEP_AWAKE.with(|k| {
        let mut k = k.borrow_mut();
        k.0 = k.0.saturating_add_signed(delta);
        if k.0 > 0 && k.1.is_none() {
            let reason = NSString::from_str("Claude Code is working");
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
            self.with(|st| st.resize(size.width, size.height, scale));
        }

        #[unsafe(method(viewDidChangeBackingProperties))]
        fn backing_changed(&self) {
            let b = self.bounds();
            let scale = self.window().map(|w| w.backingScaleFactor()).unwrap_or(2.0);
            self.with(|st| st.resize(b.size.width, b.size.height, scale));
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

        /// The tab bar's "+" button and AppKit's "New Tab" route here through the responder chain.
        #[unsafe(method(newWindowForTab:))]
        fn new_window_for_tab(&self, _sender: Option<&AnyObject>) { open_window(self.mtm(), Open::Tab); }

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

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, e: &NSEvent) {
            let (row, col) = self.cell_of(e);
            let mods = e.modifierFlags();
            let precise = e.hasPreciseScrollingDeltas();
            let dy = e.scrollingDeltaY();
            self.with(|st| {
                let line_pt = st.cell.1 as f64 / st.scale;
                // Wheel mice report whole "lines"; trackpads report points.
                let pts = if precise { dy } else { dy * line_pt * 3.0 };
                st.scroll(pts, row, col, mods);
            });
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
    fn handle_direct_key(&self, event: &NSEvent, mods: NSEventModifierFlags) -> bool {
        let Some(chars) = event.characters() else { return false };
        let s = chars.to_string();
        let Some(first) = s.chars().next() else { return false };
        let shift = mods.contains(NSEventModifierFlags::Shift);
        let opt = mods.contains(NSEventModifierFlags::Option);
        self.with(|st| {
            let app = st.term.app_cursor;
            if opt && crate::config::get().option_as_meta && !mods.contains(NSEventModifierFlags::Control) {
                let base = event.charactersIgnoringModifiers().map(|c| c.to_string()).unwrap_or_default();
                let seq: Vec<u8> = match base.chars().next() {
                    Some('\u{F702}') => b"\x1bb".to_vec(),
                    Some('\u{F703}') => b"\x1bf".to_vec(),
                    Some('\u{F700}') => b"\x1b[1;3A".to_vec(),
                    Some('\u{F701}') => b"\x1b[1;3B".to_vec(),
                    Some(c) if !('\u{F700}'..='\u{F8FF}').contains(&c) => {
                        let mut v = vec![0x1b];
                        v.extend_from_slice(base.as_bytes());
                        v
                    }
                    _ => return false,
                };
                st.send_input(&seq);
                return true;
            }
            // Shift/Option/Control with arrows, Home/End, Delete, Page keys and F-keys.
            let m = modifier_param(shift, opt, mods.contains(NSEventModifierFlags::Control));
            if m > 1 {
                if let Some(seq) = modified_key(first, m) { st.send_input(&seq); return true; }
            }
            // Ctrl+Backspace is ^H (xterm), distinct from plain Backspace (^?).
            if event.keyCode() == 51 && mods.contains(NSEventModifierFlags::Control) { st.send_input(b"\x08"); return true; }
            // Shift+Return: ESC CR, the de-facto "insert newline" sequence (Claude Code etc.).
            if shift && matches!(event.keyCode(), 36 | 76) { st.send_input(b"\x1b\r"); return true; }
            if let Some(seq) = special_key(first, app, shift) { st.send_input(seq); return true; }
            if ('\u{F700}'..='\u{F8FF}').contains(&first) { return true; } // unmapped function key: swallow
            if is_ctl_only(&s) { st.send_input(s.as_bytes()); return true; }
            false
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
        fn new_window(&self, _sender: Option<&AnyObject>) { open_window(self.mtm(), Open::Window); }

        #[unsafe(method(newTab:))]
        fn new_tab(&self, _sender: Option<&AnyObject>) { open_window(self.mtm(), Open::Tab); }

        /// Create the config file from a commented template if needed and open it in a text editor.
        #[unsafe(method(openConfig:))]
        fn open_config(&self, _sender: Option<&AnyObject>) {
            if let Some(p) = crate::config::ensure_file() {
                let _ = std::process::Command::new("open").arg("-t").arg(p).spawn();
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
/// without the glyph.
fn split_agent_title(t: &str) -> (AgentState, &str) {
    let mut it = t.chars();
    let state = match it.next() {
        Some('\u{2733}') => AgentState::Idle,
        Some('\u{25D0}'..='\u{25D3}' | '\u{2800}'..='\u{28FF}') => AgentState::Working,
        _ => return (AgentState::None, t),
    };
    (state, it.as_str().trim_start())
}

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
    add("mTerm", &[
        menu_item(mtm, "About mTerm", sel!(orderFrontStandardAboutPanel:), ""),
        targeted("Open Config File\u{2026}", sel!(openConfig:), ","),
        menu_item(mtm, "Quit mTerm", sel!(terminate:), "q"),
    ]);
    add("Shell", &[
        targeted("New Window", sel!(newWindow:), "n"),
        targeted("New Tab", sel!(newTab:), "t"),
        menu_item(mtm, "Close", sel!(performClose:), "w"),
    ]);
    add("Edit", &[
        menu_item(mtm, "Copy", sel!(copy:), "c"),
        menu_item(mtm, "Paste", sel!(paste:), "v"),
        menu_item(mtm, "Select All", sel!(selectAll:), "a"),
        menu_item(mtm, "Clear Buffer", sel!(clearBuffer:), "k"),
    ]);
    add("View", &[
        menu_item(mtm, "Bigger", sel!(zoomIn:), "+"),
        menu_item(mtm, "Smaller", sel!(zoomOut:), "-"),
        menu_item(mtm, "Actual Size", sel!(zoomReset:), "0"),
    ]);
    add("Find", &[
        menu_item(mtm, "Find…", sel!(startSearch:), "f"),
        menu_item(mtm, "Find Next", sel!(findNext:), "g"),
        menu_item(mtm, "Find Previous", sel!(findPrevious:), "G"),
    ]);
    add("Navigate", &[
        menu_item(mtm, "Previous Prompt", sel!(previousPrompt:), "\u{F700}"),
        menu_item(mtm, "Next Prompt", sel!(nextPrompt:), "\u{F701}"),
    ]);
    let tabs: Vec<_> = (1..=9).map(|n| {
        let i = targeted(&format!("Tab {n}"), sel!(selectTab:), &n.to_string());
        i.setTag(n);
        i
    }).collect();
    let window_menu = add("Window", &[
        menu_item(mtm, "Minimize", sel!(performMiniaturize:), "m"),
        menu_item(mtm, "Zoom", sel!(performZoom:), ""),
    ]);
    for t in &tabs { window_menu.addItem(t); }
    // AppKit adds Show Tab Bar / Merge All Windows / Move Tab to New Window itself.
    app.setWindowsMenu(Some(&window_menu));
    app.setMainMenu(Some(&menubar));
}

#[derive(Clone, Copy, PartialEq)]
enum Open { Window, Tab }

/// Create a terminal window (or a tab in the key window) with its own shell. Every window,
/// including the first, goes through here.
fn open_window(mtm: MainThreadMarker, mode: Open) {
    let app = NSApplication::sharedApplication(mtm);
    // The window to inherit size/cwd from and to attach a tab to: the key window, else the main
    // window, else any terminal window (e.g. New Tab from the Dock while another app is frontmost).
    let key = reference_window(&app);
    // A new shell starts where the current one is.
    let cwd = key.as_ref().and_then(|w| win_id_of(w)).and_then(|id| with_win(id, |w| {
        // The shell's own OSC 7 report wins (it follows `cd` inside subshells too); else ask the OS.
        w.term.cwd.clone().filter(|p| p.is_dir()).or_else(|| w.pty.cwd())
    }).flatten());

    let id = NEXT_ID.with(|n| { let v = n.get(); n.set(v + 1); v });
    let scale = key.as_ref().map(|w| w.backingScaleFactor())
        .or_else(|| NSScreen::mainScreen(mtm).map(|s| s.backingScaleFactor()))
        .unwrap_or(2.0);
    let Some((cw, ch)) = with_gpu(|g| g.cell_px(scale, crate::config::get().font_size)) else { return };
    let pad = pad_px(scale);
    // Same size as the current window; otherwise an 80x24 grid using the real font metrics.
    let (w, h) = match key.as_ref().and_then(|k| k.contentView()) {
        Some(v) => { let s = v.bounds().size; (s.width, s.height) }
        None => ((80.0 * cw as f64 + 2.0 * pad.0) / scale, (24.0 * ch as f64 + 2.0 * pad.1) / scale),
    };

    let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable
        | NSWindowStyleMask::Miniaturizable | NSWindowStyleMask::Resizable;
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            mtm.alloc(), NSRect::new(NSPoint::new(200.0, 200.0), NSSize::new(w, h)),
            style, NSBackingStoreType::Buffered, false,
        )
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
    let layer: Retained<CAMetalLayer> = unsafe {
        let l: Retained<AnyObject> = msg_send![&*view, layer];
        Retained::cast_unchecked(l)
    };
    let Some(rend) = with_gpu(|g| Renderer::new(layer, g)) else { return };

    let (cols, rows) = ((((w * scale - 2.0 * pad.0) as usize) / cw).max(2), (((h * scale - 2.0 * pad.1) as usize) / ch).max(1));
    let Ok(pty) = Pty::spawn(cols as u16, rows as u16, cwd.as_deref()) else { return };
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
        id, term: Term::new(cols, rows, crate::config::get().scrollback), parser: vte::Parser::new(), pty, rend,
        window: window.clone(), _delegate: delegate, src,
        px: (w * scale, h * scale), scale, cell: (cw, ch), pad,
        offset: 0, font_pt: crate::config::get().font_size, drawn: (0, 0), search: None, sel: None, anchor: None, rect_drag: false, scroll_acc: 0.0, mouse_btn: None,
        last_draw: std::time::Instant::now(), last_input: None, draw_pending: false, sync_wait: false, blink_on: true, blink_pending: false, agent: AgentState::None, agent_unseen: false, tab_number: None,
        autoscroll: 0, autoscroll_pending: false, drag_col: 0,
        marked: String::new(), preedit: Vec::new(), frames: 0, shrunk: false,
    }));
    unsafe { dispatch_resume(src) };

    match (mode, key.as_ref()) {
        (Open::Tab, Some(parent)) => {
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
    with_win(id, |st| { st.resize(w, h, scale); st.redraw_inner(true); });
    refresh_tab_numbers(mtm);
}

// ---- developer test hook: MTERM_TEST_SCRIPT="w,t,t,p,c,p,q" ----
// w = new window, t = new tab, c = close key window, p = print state to stderr, q = quit.
thread_local! { static SCRIPT: RefCell<Vec<char>> = const { RefCell::new(Vec::new()) }; }

extern "C" fn run_script_step(_: *mut c_void) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let Some(action) = SCRIPT.with(|s| { let mut s = s.borrow_mut(); if s.is_empty() { None } else { Some(s.remove(0)) } }) else { return };
    let app = NSApplication::sharedApplication(mtm);
    match action {
        'w' => open_window(mtm, Open::Window),
        't' => open_window(mtm, Open::Tab),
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

pub fn run() {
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
    open_window(mtm, Open::Window);
    if let Ok(script) = std::env::var("MTERM_TEST_SCRIPT") {
        SCRIPT.with(|s| *s.borrow_mut() = script.split(',').filter_map(|x| x.trim().chars().next()).collect());
        unsafe { dispatch_after_f(dispatch_time(0, 1_500_000_000), &_dispatch_main_q, std::ptr::null_mut(), run_script_step); }
    }
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    app.run();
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
        assert_eq!(split_agent_title("\u{2733} Claude Code"), (Idle, "Claude Code"));
        assert_eq!(split_agent_title("\u{25D0} Claude Code"), (Working, "Claude Code"));
        assert_eq!(split_agent_title("\u{25D1} Ok"), (Working, "Ok"));
        assert_eq!(split_agent_title("\u{2802} Fix bug"), (Working, "Fix bug"));
        assert_eq!(split_agent_title("~/src"), (None, "~/src"));
        assert_eq!(split_agent_title(""), (None, ""));
    }
}
