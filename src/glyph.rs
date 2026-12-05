//! CoreText glyph rasterization (raw FFI; tiny surface, no extra crates).
//! Each glyph cluster is laid out with CTLine, so system font fallback and
//! Thai mark stacking / CJK come for free.
use std::ffi::c_void;

type CF = *const c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize { w: f64, h: f64 }
#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect { x: f64, y: f64, w: f64, h: f64 }

#[link(name = "CoreFoundation", kind = "framework")]
#[link(name = "CoreText", kind = "framework")]
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: CF);
    fn CFStringCreateWithBytes(alloc: CF, bytes: *const u8, n: isize, enc: u32, ext: u8) -> CF;
    fn CFDictionaryCreate(alloc: CF, keys: *const CF, vals: *const CF, n: isize, kcb: *const c_void, vcb: *const c_void) -> CF;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFAttributedStringCreate(alloc: CF, s: CF, attrs: CF) -> CF;
    static kCTFontAttributeName: CF;
    static kCTForegroundColorFromContextAttributeName: CF;
    static kCFBooleanTrue: CF;
    fn CTFontCreateWithName(name: CF, size: f64, m: *const c_void) -> CF;
    fn CTFontCreateCopyWithSymbolicTraits(f: CF, size: f64, m: *const c_void, value: u32, mask: u32) -> CF;
    fn CTFontGetAscent(f: CF) -> f64;
    fn CTFontGetDescent(f: CF) -> f64;
    fn CTFontGetLeading(f: CF) -> f64;
    fn CTFontGetGlyphsForCharacters(f: CF, chars: *const u16, glyphs: *mut u16, n: isize) -> u8;
    fn CTFontGetAdvancesForGlyphs(f: CF, orient: u32, glyphs: *const u16, adv: *mut CGSize, n: isize) -> f64;
    fn CTLineCreateWithAttributedString(a: CF) -> CF;
    fn CTLineDraw(line: CF, ctx: CF);
    fn CGColorSpaceCreateDeviceGray() -> CF;
    fn CGBitmapContextCreate(data: *mut c_void, w: usize, h: usize, bpc: usize, bpr: usize, cs: CF, info: u32) -> CF;
    fn CGContextSetGrayFillColor(c: CF, g: f64, a: f64);
    fn CGContextSetTextPosition(c: CF, x: f64, y: f64);
    fn CGContextFillRect(c: CF, r: CGRect);
    fn CGContextSetTextDrawingMode(c: CF, mode: i32);
    fn CGContextSetLineWidth(c: CF, w: f64);
    fn CGContextSetGrayStrokeColor(c: CF, g: f64, a: f64);
    fn CGContextSetShouldSmoothFonts(c: CF, v: bool);
    fn CGContextSetAllowsFontSmoothing(c: CF, v: bool);
    fn CGContextSetShouldAntialias(c: CF, v: bool);
    fn CGContextBeginPath(c: CF);
    fn CGContextMoveToPoint(c: CF, x: f64, y: f64);
    fn CGContextAddLineToPoint(c: CF, x: f64, y: f64);
    fn CGContextStrokePath(c: CF);
}

const SMOOTH_FONTS: bool = false;

pub const STYLE_BOLD: u8 = 1;
pub const STYLE_ITALIC: u8 = 2;
pub const STYLE_UNDERLINE: u8 = 4;
pub const STYLE_STRIKE: u8 = 8;
/// Underline style (UL_* in term.rs) in bits 4-6.
pub const STYLE_UL_SHIFT: u8 = 4;

struct Canvas { ctx: CF, buf: Box<[u8]>, w: usize }

pub struct Font {
    fonts: [CF; 4], // regular, bold, italic, bold+italic
    pub cell_w: usize, // pixels
    pub cell_h: usize,
    descent: f64,
    /// Stroke width (px) added around glyph fills to thicken them on low-DPI displays; 0 = none.
    embolden: f64,
    canvases: [Canvas; 2], // span 1 and span 2
}

impl Font {
    /// `pt` is the point size, `scale` the backing scale; everything is rasterized in pixels.
    /// `name`: a font family, or None for the system monospaced font (SF Mono on modern macOS).
    pub fn new(name: Option<&str>, pt: f64, scale: f64, line_gap_pt: f64) -> Font {
        unsafe {
            let size = pt * scale;
            let regular = match name {
                Some(n) => {
                    let cname = CFStringCreateWithBytes(std::ptr::null(), n.as_ptr(), n.len() as isize, 0x0800_0100, 0);
                    let f = CTFontCreateWithName(cname, size, std::ptr::null());
                    CFRelease(cname);
                    f
                }
                // NSFont is toll-free bridged to CTFont. (CTFontCreateWithName can't reach the
                // system font by name, and the "user fixed-pitch" UI font is just Menlo.)
                None => {
                    let f = objc2_app_kit::NSFont::monospacedSystemFontOfSize_weight(
                        size, objc2_app_kit::NSFontWeightRegular);
                    objc2::rc::Retained::into_raw(f) as CF
                }
            };
            let variant = |traits: u32| {
                let f = CTFontCreateCopyWithSymbolicTraits(regular, size, std::ptr::null(), traits, traits);
                if f.is_null() { CFRelease_retain(regular) } else { f }
            };
            let fonts = [CFRelease_retain(regular), variant(2), variant(1), variant(3)];
            CFRelease(regular);

            let (m, mut adv) = (b'M' as u16, CGSize { w: 0.0, h: 0.0 });
            let mut g = 0u16;
            CTFontGetGlyphsForCharacters(fonts[0], &m, &mut g, 1);
            CTFontGetAdvancesForGlyphs(fonts[0], 0, &g, &mut adv, 1);
            let (asc, desc, lead) = (CTFontGetAscent(fonts[0]), CTFontGetDescent(fonts[0]), CTFontGetLeading(fonts[0]));
            let cell_w = adv.w.round().max(1.0) as usize;
            let gap = (line_gap_pt * scale).round().max(0.0);
            let cell_h = (asc + desc + lead + gap).ceil().max(1.0) as usize;
            let cs = CGColorSpaceCreateDeviceGray();
            let mk = |span: usize| {
                let w = cell_w * span;
                let mut buf = vec![0u8; w * cell_h].into_boxed_slice();
                let ctx = CGBitmapContextCreate(buf.as_mut_ptr().cast(), w, cell_h, 8, w, cs, 0);
                assert!(!ctx.is_null(), "CGBitmapContextCreate failed");
                CGContextSetGrayFillColor(ctx, 1.0, 1.0);
                // Thin strokes: smoothing dilates glyphs; off matches iTerm's "thin strokes" look.
                CGContextSetAllowsFontSmoothing(ctx, SMOOTH_FONTS);
                CGContextSetShouldSmoothFonts(ctx, SMOOTH_FONTS);
                Canvas { ctx, buf, w }
            };
            let canvases = [mk(1), mk(2)];
            CFRelease(cs);
            // Extra line gap is split evenly above and below the glyph.
            // Non-retina: thin stems look too light, so thicken with a faint stroke.
            let embolden = 0.0;
            Font { fonts, cell_w, cell_h, descent: desc + lead / 2.0 + gap / 2.0, embolden, canvases }
        }
    }

    /// Rasterize `text` into a (cell_w*span) x cell_h coverage bitmap (0..255).
    pub fn rasterize(&mut self, text: &str, style: u8, span: usize) -> &[u8] {
        let font = self.fonts[(style & 3) as usize];
        let (cell_h, descent) = (self.cell_h, self.descent);
        let cv = &mut self.canvases[span - 1];
        cv.buf.fill(0);
        if let Some((rects, alpha)) = block_element(text) {
            // Block elements are drawn as exact cell fractions so they tile with no seams,
            // regardless of the font's line gap (font glyphs leave gaps in the logo).
            let (w, h) = (cv.w as f64, cell_h as f64);
            unsafe {
                CGContextSetGrayFillColor(cv.ctx, 1.0, alpha);
                for (x0, y0, x1, y1) in rects {
                    let (px0, px1) = ((x0 * w).round(), (x1 * w).round());
                    let (py0, py1) = ((y0 * h).round(), (y1 * h).round());
                    CGContextFillRect(cv.ctx, CGRect { x: px0, y: h - py1, w: px1 - px0, h: py1 - py0 });
                }
                CGContextSetGrayFillColor(cv.ctx, 1.0, 1.0);
            }
            return &cv.buf;
        }
        if span == 1 {
            let light = ((cv.w as f64 / 8.0).round() as usize).max(1);
            if draw_box_drawing(cv.ctx, text, cv.w, cell_h, light) { return &cv.buf; }
        }
        unsafe {
            let s = CFStringCreateWithBytes(std::ptr::null(), text.as_ptr(), text.len() as isize, 0x0800_0100, 0);
            let keys = [kCTFontAttributeName, kCTForegroundColorFromContextAttributeName];
            let vals = [font, kCFBooleanTrue];
            let attrs = CFDictionaryCreate(std::ptr::null(), keys.as_ptr(), vals.as_ptr(), 2,
                &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
            let astr = CFAttributedStringCreate(std::ptr::null(), s, attrs);
            let line = CTLineCreateWithAttributedString(astr);
            CGContextSetGrayFillColor(cv.ctx, 1.0, 1.0);
            CGContextSetTextPosition(cv.ctx, 0.0, descent);
            if self.embolden > 0.0 {
                CGContextSetGrayStrokeColor(cv.ctx, 1.0, 1.0);
                CGContextSetLineWidth(cv.ctx, self.embolden);
                CGContextSetTextDrawingMode(cv.ctx, 2); // fill + stroke
            }
            CTLineDraw(line, cv.ctx);
            CGContextSetTextDrawingMode(cv.ctx, 0);
            CGContextSetGrayFillColor(cv.ctx, 1.0, 1.0);
            let w = cv.w as f64;
            let th = (cell_h as f64 / 18.0).max(1.0).round();
            if style & STYLE_UNDERLINE != 0 {
                let y = (descent - th * 1.5).max(0.0);
                let rect = |x: f64, y: f64, w: f64, h: f64| CGContextFillRect(cv.ctx, CGRect { x, y, w, h });
                match (style >> STYLE_UL_SHIFT) & 7 {
                    1 => { rect(0.0, y, w, th); rect(0.0, y + th * 2.0, w, th); } // double
                    2 => { // curly: a triangle wave, one step per pixel column
                        let amp = (th * 1.5).max(2.0);
                        let period = (amp * 4.0).max(4.0);
                        let mut x = 0.0;
                        while x < w {
                            let t = (x % period) / period;
                            let wave = if t < 0.5 { t * 2.0 } else { 2.0 - t * 2.0 };
                            rect(x, y + wave * amp, 1.0, th);
                            x += 1.0;
                        }
                    }
                    3 => { // dotted
                        let d = (th * 2.0).max(2.0);
                        let mut x = 0.0;
                        while x < w { rect(x, y, th, th); x += d; }
                    }
                    4 => { // dashed
                        let d = (th * 4.0).max(4.0);
                        let mut x = 0.0;
                        while x < w { rect(x, y, d * 0.6, th); x += d; }
                    }
                    _ => rect(0.0, y, w, th),
                }
            }
            if style & STYLE_STRIKE != 0 {
                CGContextFillRect(cv.ctx, CGRect { x: 0.0, y: cell_h as f64 * 0.38, w, h: th });
            }
            for o in [line, astr, attrs, s] { CFRelease(o); }
        }
        // Bitmap memory row 0 is already the top row (CG flips for us).
        &cv.buf
    }
}

/// U+2580..U+259F as (x0, y0, x1, y1) fractions of the cell (y down) plus fill alpha.
fn block_element(text: &str) -> Option<(Vec<(f64, f64, f64, f64)>, f64)> {
    let mut it = text.chars();
    let c = it.next()?;
    if it.next().is_some() { return None; }
    let n = (c as u32).checked_sub(0x2580)?;
    const UL: (f64, f64, f64, f64) = (0.0, 0.0, 0.5, 0.5);
    const UR: (f64, f64, f64, f64) = (0.5, 0.0, 1.0, 0.5);
    const LL: (f64, f64, f64, f64) = (0.0, 0.5, 0.5, 1.0);
    const LR: (f64, f64, f64, f64) = (0.5, 0.5, 1.0, 1.0);
    let k = n as f64;
    Some(match n {
        0 => (vec![(0.0, 0.0, 1.0, 0.5)], 1.0),
        1..=8 => (vec![(0.0, 1.0 - k / 8.0, 1.0, 1.0)], 1.0),
        9..=15 => (vec![(0.0, 0.0, (16.0 - k) / 8.0, 1.0)], 1.0),
        16 => (vec![(0.5, 0.0, 1.0, 1.0)], 1.0),
        17 => (vec![(0.0, 0.0, 1.0, 1.0)], 0.25),
        18 => (vec![(0.0, 0.0, 1.0, 1.0)], 0.5),
        19 => (vec![(0.0, 0.0, 1.0, 1.0)], 0.75),
        20 => (vec![(0.0, 0.0, 1.0, 0.125)], 1.0),
        21 => (vec![(0.875, 0.0, 1.0, 1.0)], 1.0),
        22 => (vec![LL], 1.0),
        23 => (vec![LR], 1.0),
        24 => (vec![UL], 1.0),
        25 => (vec![UL, LL, LR], 1.0),
        26 => (vec![UL, LR], 1.0),
        27 => (vec![UL, UR, LL], 1.0),
        28 => (vec![UL, UR, LR], 1.0),
        29 => (vec![UR], 1.0),
        30 => (vec![UR, LL], 1.0),
        31 => (vec![UR, LL, LR], 1.0),
        _ => return None,
    })
}

/// Arms (up, right, down, left) of the box-drawing characters that are made of straight lines:
/// 0 none, 1 light, 2 heavy, 3 double. One digit per arm, in that order.
fn box_arms(c: char) -> Option<[u8; 4]> {
    const JUNCTIONS: [&str; 64] = [ // U+250C..=U+254B
        "0110", "0210", "0120", "0220", "0011", "0012", "0021", "0022", "1100", "1200", "2100", "2200", "1001", "1002", "2001", "2002",
        "1110", "1210", "2110", "1120", "2120", "2210", "1220", "2220", "1011", "1012", "2011", "1021", "2021", "2012", "1022", "2022",
        "0111", "0112", "0211", "0212", "0121", "0122", "0221", "0222", "1101", "1102", "1201", "1202", "2101", "2102", "2201", "2202",
        "1111", "1112", "1211", "1212", "2111", "1121", "2121", "2112", "2211", "1122", "1221", "2212", "1222", "2122", "2221", "2222",
    ];
    const DOUBLES: [&str; 29] = [ // U+2550..=U+256C
        "0303", "3030", "0310", "0130", "0330", "0013", "0031", "0033", "1300", "3100", "3300", "1003", "3001", "3003",
        "1310", "3130", "3330", "1013", "3031", "3033", "0313", "0131", "0333", "1303", "3101", "3303", "1313", "3131", "3333",
    ];
    const HALVES: [&str; 12] = [ // U+2574..=U+257F
        "0001", "1000", "0100", "0010", "0002", "2000", "0200", "0020", "0201", "1020", "0102", "2010",
    ];
    let u = c as u32;
    let s = match u {
        0x2500 => "0101", 0x2501 => "0202", 0x2502 => "1010", 0x2503 => "2020",
        0x250C..=0x254B => JUNCTIONS[(u - 0x250C) as usize],
        0x2550..=0x256C => DOUBLES[(u - 0x2550) as usize],
        0x2574..=0x257F => HALVES[(u - 0x2574) as usize],
        _ => return None,
    };
    let b = s.as_bytes();
    Some([b[0] - b'0', b[1] - b'0', b[2] - b'0', b[3] - b'0'])
}

/// Draw U+2500..=U+257F (box drawing) with exact integer geometry so neighbouring cells tile with
/// no seams whatever the font or line gap. Straight lines are non-antialiased rectangles that run
/// flush to the cell edges; rounded corners and diagonals use antialiased strokes. Returns false
/// (drawing nothing) if `text` is not one of these characters.
fn draw_box_drawing(ctx: CF, text: &str, w: usize, h: usize, light: usize) -> bool {
    let mut it = text.chars();
    let (Some(c), None) = (it.next(), it.next()) else { return false };
    if !('\u{2500}'..='\u{257F}').contains(&c) { return false; }
    let u = c as u32;
    let fill = |x0: usize, y0: usize, x1: usize, y1: usize| {
        if x1 > x0 && y1 > y0 {
            unsafe { CGContextFillRect(ctx, CGRect { x: x0 as f64, y: (h - y1.min(h)) as f64, w: (x1 - x0) as f64, h: (y1 - y0) as f64 }) };
        }
    };
    let heavy = light * 2;
    unsafe { CGContextSetShouldAntialias(ctx, false) };
    match u {
        // Dashes: n segments that start flush at one edge and end flush at the other.
        0x2504..=0x250B | 0x254C..=0x254F => {
            let (n, vertical, thick) = if u >= 0x254C {
                (2, u >= 0x254E, u & 1 == 1)
            } else {
                (if (u - 0x2504) < 4 { 3 } else { 4 }, (u - 0x2504) % 4 >= 2, u & 1 == 1)
            };
            let t = if thick { heavy } else { light };
            let len = if vertical { h } else { w };
            let pieces = 2 * n - 1;
            for i in 0..n {
                let a = 2 * i * len / pieces;
                let b = if i == n - 1 { len } else { ((2 * i + 1) * len + pieces / 2) / pieces };
                if vertical { let x0 = (w.saturating_sub(t)) / 2; fill(x0, a, x0 + t, b.max(a + 1)); }
                else { let y0 = (h.saturating_sub(t)) / 2; fill(a, y0, b.max(a + 1), y0 + t); }
            }
        }
        // Rounded corners: two arms to the cell edges and an antialiased quarter circle between them.
        0x256D..=0x2570 => {
            let (right, down) = match u { 0x256D => (true, true), 0x256E => (false, true), 0x256F => (false, false), _ => (true, false) };
            let (cx, cy) = ((w.saturating_sub(light)) / 2, (h.saturating_sub(light)) / 2);
            let (vx, hy) = (cx as f64 + light as f64 / 2.0, cy as f64 + light as f64 / 2.0);
            let (sx, sy) = (if right { 1.0 } else { -1.0 }, if down { 1.0 } else { -1.0 });
            let room = (if right { w as f64 - vx } else { vx }).min(if down { h as f64 - hy } else { hy });
            let r = (room * 0.75).max(1.0);
            // Arms start inside the arc's ends so the join has no gap.
            let ax = vx + sx * r;
            let ay = hy + sy * r;
            if right { fill(ax.floor() as usize, cy, w, cy + light); } else { fill(0, cy, ax.ceil() as usize, cy + light); }
            if down { fill(cx, ay.floor() as usize, cx + light, h); } else { fill(cx, 0, cx + light, ay.ceil() as usize); }
            unsafe {
                CGContextSetShouldAntialias(ctx, true);
                CGContextSetGrayStrokeColor(ctx, 1.0, 1.0);
                CGContextSetLineWidth(ctx, light as f64);
                CGContextBeginPath(ctx);
                let (ccx, ccy) = (vx + sx * r, hy + sy * r);
                const STEPS: usize = 16;
                for i in 0..=STEPS {
                    let th = std::f64::consts::FRAC_PI_2 * i as f64 / STEPS as f64;
                    let (x, y) = (ccx - sx * r * th.cos(), ccy - sy * r * th.sin());
                    if i == 0 { CGContextMoveToPoint(ctx, x, h as f64 - y); } else { CGContextAddLineToPoint(ctx, x, h as f64 - y); }
                }
                CGContextStrokePath(ctx);
            }
        }
        // Diagonals, corner to corner (a little past them so the corners are covered).
        0x2571..=0x2573 => unsafe {
            CGContextSetShouldAntialias(ctx, true);
            CGContextSetGrayStrokeColor(ctx, 1.0, 1.0);
            CGContextSetLineWidth(ctx, light as f64);
            let (wf, hf) = (w as f64, h as f64);
            let line = |x0: f64, y0: f64, x1: f64, y1: f64| {
                CGContextBeginPath(ctx);
                CGContextMoveToPoint(ctx, x0, hf - y0);
                CGContextAddLineToPoint(ctx, x1, hf - y1);
                CGContextStrokePath(ctx);
            };
            if u != 0x2572 { line(wf + 0.5, -0.5, -0.5, hf + 0.5); } // ╱
            if u != 0x2571 { line(-0.5, -0.5, wf + 0.5, hf + 0.5); } // ╲
        },
        // Straight lines and junctions from the arm table.
        _ => {
            let Some(arms) = box_arms(c) else { unsafe { CGContextSetShouldAntialias(ctx, true) }; return false };
            let [up, right, down, left] = arms;
            let th = |a: u8| match a { 1 => light, 2 => heavy, 3 => 3 * light, _ => 0 };
            // Thickness of the horizontal band (what up/down arms must reach) and the vertical one.
            let (mut t_h, mut t_v) = (th(left).max(th(right)), th(up).max(th(down)));
            // A lone arm still covers the centre of the cell.
            if t_h == 0 && (up == 0 || down == 0) { t_h = th(up).max(th(down)); }
            if t_v == 0 && (left == 0 || right == 0) { t_v = th(left).max(th(right)); }
            let (by0, bx0) = ((h.saturating_sub(t_h)) / 2, (w.saturating_sub(t_v)) / 2);
            let (by1, bx1) = (by0 + t_h, bx0 + t_v);
            // Strokes across the cell for an arm of kind `a` along the other axis: (start, end) pairs.
            let strokes = |a: u8, len: usize| -> Vec<(usize, usize)> {
                match a {
                    3 if len >= 3 * light => { let o = (len - 3 * light) / 2; vec![(o, o + light), (o + 2 * light, o + 3 * light)] }
                    // Too narrow for two strokes and a gap: one centered stroke.
                    3 => { let t = light.min(len); let o = (len - t) / 2; vec![(o, o + t)] }
                    1 | 2 => { let t = th(a).min(len); let o = (len - t) / 2; vec![(o, o + t)] }
                    _ => vec![],
                }
            };
            // A single line meeting a double pair on both sides attaches to the nearer stroke.
            let (v_double_both, h_double_both) = (up == 3 && down == 3, left == 3 && right == 3);
            for (i, (x0, x1)) in strokes(up, w).into_iter().enumerate() {
                let p = if i == 0 { left } else { right };
                let end = if up == 3 && p == 3 { by0 + light } else if up != 3 && h_double_both { by0 + light } else { by1 };
                fill(x0, 0, x1, end);
            }
            for (i, (x0, x1)) in strokes(down, w).into_iter().enumerate() {
                let p = if i == 0 { left } else { right };
                let start = if down == 3 && p == 3 { by1.saturating_sub(light) } else if down != 3 && h_double_both { by1.saturating_sub(light) } else { by0 };
                fill(x0, start, x1, h);
            }
            for (i, (y0, y1)) in strokes(left, h).into_iter().enumerate() {
                let p = if i == 0 { up } else { down };
                let end = if left == 3 && p == 3 { bx0 + light } else if left != 3 && v_double_both { bx0 + light } else { bx1 };
                fill(0, y0, end, y1);
            }
            for (i, (y0, y1)) in strokes(right, h).into_iter().enumerate() {
                let p = if i == 0 { up } else { down };
                let start = if right == 3 && p == 3 { bx1.saturating_sub(light) } else if right != 3 && v_double_both { bx1.saturating_sub(light) } else { bx0 };
                fill(start, y0, w, y1);
            }
        }
    }
    unsafe { CGContextSetShouldAntialias(ctx, true) };
    true
}

#[allow(non_snake_case)]
unsafe fn CFRelease_retain(f: CF) -> CF {
    unsafe extern "C" { fn CFRetain(cf: CF) -> CF; }
    unsafe { CFRetain(f) }
}

impl Drop for Font {
    fn drop(&mut self) {
        unsafe {
            for f in self.fonts { CFRelease(f); }
            for c in &self.canvases { CFRelease(c.ctx); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn art(f: &mut Font, text: &str, span: usize) -> (usize, String) {
        let (w, h) = (f.cell_w * span, f.cell_h);
        let b = f.rasterize(text, 0, span).to_vec();
        let ink = b.iter().filter(|&&v| v > 100).count();
        let s = (0..h).map(|y| (0..w).map(|x| if b[y * w + x] > 100 { '#' } else { '.' }).collect::<String>())
            .collect::<Vec<_>>().join("\n");
        (ink, s)
    }

    #[test]
    fn renders_latin_thai_cjk() {
        let mut f = Font::new(None, 13.0, 2.0, 0.0);
        println!("cell {}x{}", f.cell_w, f.cell_h);
        let (a, _) = art(&mut f, "A", 1);
        let (t, thai) = art(&mut f, "ที่", 1);
        let (j, cjk) = art(&mut f, "日", 2);
        let (k, _) = art(&mut f, "あ", 2);
        println!("{thai}\n\n{cjk}");
        assert!(a > 20 && t > 20 && j > 40 && k > 40, "ink: {a} {t} {j} {k}");
        // Thai mark must add ink above the base consonant vs the bare consonant.
        let (base, _) = art(&mut f, "ท", 1);
        assert!(t > base, "mark stacked: {t} vs {base}");
    }
}



/// Phase 2 (RED) test for the geometric box-drawing rasterizer (`.workflow/spec.md` §3.5, §4.10, §6.3).
#[cfg(test)]
mod tmux_tests {
    use super::*;

    /// Rasterize one glyph (span 1): (pixels, cell_w, cell_h).
    fn render(f: &mut Font, ch: &str) -> (Vec<u8>, usize, usize) {
        let (w, h) = (f.cell_w, f.cell_h);
        let buf = f.rasterize(ch, 0, 1).to_vec();
        assert_eq!(buf.len(), w * h);
        (buf, w, h)
    }
    fn ascii_art(buf: &[u8], w: usize, h: usize) -> String {
        (0..h).map(|y| (0..w).map(|x| match buf[y * w + x] { 0 => '.', 254..=255 => '#', _ => '+' }).collect::<String>())
            .collect::<Vec<_>>().join("\n")
    }
    /// Columns where every row is fully covered / rows where every column is.
    fn full_cols(buf: &[u8], w: usize, h: usize) -> Vec<usize> { (0..w).filter(|&x| (0..h).all(|y| buf[y * w + x] >= 254)).collect() }
    fn full_rows(buf: &[u8], w: usize, h: usize) -> Vec<usize> { (0..h).filter(|&y| (0..w).all(|x| buf[y * w + x] >= 254)).collect() }
    /// Maximal runs of consecutive indices: (start, len).
    fn runs(v: &[usize]) -> Vec<(usize, usize)> {
        let mut out: Vec<(usize, usize)> = Vec::new();
        for &i in v {
            match out.last_mut() {
                Some((s, n)) if *s + *n == i => *n += 1,
                _ => out.push((i, 1)),
            }
        }
        out
    }
    /// Exactly the union of `rects` (x0, y0, x1, y1; end exclusive) is fully covered, everything else is empty.
    fn assert_exact_rects(buf: &[u8], w: usize, h: usize, rects: &[(usize, usize, usize, usize)], ctx: &str) {
        for y in 0..h {
            for x in 0..w {
                let inside = rects.iter().any(|&(x0, y0, x1, y1)| x >= x0 && x < x1 && y >= y0 && y < y1);
                let v = buf[y * w + x];
                assert!(if inside { v >= 254 } else { v == 0 }, "{ctx}: pixel ({x},{y}) = {v}, expected {}\n{}", if inside { ">= 254" } else { "0" }, ascii_art(buf, w, h));
            }
        }
    }

    #[test]
    fn box_drawing_has_no_seams() {
        for scale in [1.0, 2.0] {
            for gap in [0.0, 4.0] {
                let mut f = Font::new(None, 13.0, scale, gap);
                let (w, h) = (f.cell_w, f.cell_h);
                let light = ((w as f64 / 8.0).round() as usize).max(1);
                let heavy = light * 2;
                let ctx = |g: &str| format!("{g} at scale {scale}, line_gap {gap} ({w}x{h}, light {light})");
                let (cx, cy) = ((w - light) / 2, (h - light) / 2);
                let (hx, hy) = ((w - heavy) / 2, (h - heavy) / 2);

                // --- Straight strokes: full coverage on every row / column, nothing else, centered.
                let (b, _, _) = render(&mut f, "│");
                assert_eq!(full_cols(&b, w, h), (cx..cx + light).collect::<Vec<_>>(), "{}\n{}", ctx("│"), ascii_art(&b, w, h));
                assert_exact_rects(&b, w, h, &[(cx, 0, cx + light, h)], &ctx("│"));
                let (b, _, _) = render(&mut f, "─");
                assert_eq!(full_rows(&b, w, h), (cy..cy + light).collect::<Vec<_>>(), "{}\n{}", ctx("─"), ascii_art(&b, w, h));
                assert_exact_rects(&b, w, h, &[(0, cy, w, cy + light)], &ctx("─"));
                let (b, _, _) = render(&mut f, "┃");
                assert_exact_rects(&b, w, h, &[(hx, 0, hx + heavy, h)], &ctx("┃"));
                let (b, _, _) = render(&mut f, "━");
                assert_exact_rects(&b, w, h, &[(0, hy, w, hy + heavy)], &ctx("━"));
                let (b, _, _) = render(&mut f, "┼");
                assert_exact_rects(&b, w, h, &[(cx, 0, cx + light, h), (0, cy, w, cy + light)], &ctx("┼"));
                assert_eq!(full_cols(&b, w, h), (cx..cx + light).collect::<Vec<_>>(), "{}", ctx("┼ columns"));
                assert_eq!(full_rows(&b, w, h), (cy..cy + light).collect::<Vec<_>>(), "{}", ctx("┼ rows"));

                // --- Corners: arms flush to their edges, corner square filled (no notch).
                let (b, _, _) = render(&mut f, "┌");
                assert_exact_rects(&b, w, h, &[(cx, cy, w, cy + light), (cx, cy, cx + light, h)], &ctx("┌"));
                let (b, _, _) = render(&mut f, "┘");
                assert_exact_rects(&b, w, h, &[(0, cy, cx + light, cy + light), (cx, 0, cx + light, cy + light)], &ctx("┘"));

                // --- Double lines: two parallel full-length strokes with a gap, symmetric about the center.
                let (b, _, _) = render(&mut f, "║");
                let r = runs(&full_cols(&b, w, h));
                assert_eq!(r.len(), 2, "{}\n{}", ctx("║ runs"), ascii_art(&b, w, h));
                assert!(r.iter().all(|&(_, n)| n == light), "{}: {r:?}", ctx("║ stroke width"));
                assert_eq!(r[1].0 - (r[0].0 + r[0].1), light.max(1), "{}: gap between the strokes", ctx("║"));
                let (left_margin, right_margin) = (r[0].0, w - (r[1].0 + r[1].1));
                assert!(left_margin.abs_diff(right_margin) <= 1, "{}: not centered ({left_margin} vs {right_margin})", ctx("║"));
                assert_eq!((0..h).flat_map(|y| (0..w).map(move |x| (x, y))).filter(|&(x, y)| b[y * w + x] != 0 && !r.iter().any(|&(s, n)| x >= s && x < s + n)).count(), 0, "{}: stray pixels", ctx("║"));
                let (b, _, _) = render(&mut f, "═");
                let r = runs(&full_rows(&b, w, h));
                assert_eq!(r.len(), 2, "{}\n{}", ctx("═ runs"), ascii_art(&b, w, h));
                assert!(r.iter().all(|&(_, n)| n == light), "{}: {r:?}", ctx("═ stroke height"));
                assert_eq!(r[1].0 - (r[0].0 + r[0].1), light.max(1), "{}: gap between the strokes", ctx("═"));
                let (top_margin, bottom_margin) = (r[0].0, h - (r[1].0 + r[1].1));
                assert!(top_margin.abs_diff(bottom_margin) <= 1, "{}: not centered ({top_margin} vs {bottom_margin})", ctx("═"));

                // --- Rounded corners reach their cell edges flush and stay off the other two.
                let (b, _, _) = render(&mut f, "╭");
                let at = |x: usize, y: usize| b[y * w + x];
                assert!((cy..cy + light).all(|y| at(w - 1, y) >= 254), "{}: right arm must reach the right edge\n{}", ctx("╭"), ascii_art(&b, w, h));
                assert!((cx..cx + light).all(|x| at(x, h - 1) >= 254), "{}: bottom arm must reach the bottom edge\n{}", ctx("╭"), ascii_art(&b, w, h));
                assert!((0..w).all(|x| at(x, 0) == 0) && (0..h).all(|y| at(0, y) == 0), "{}: nothing on the top / left edges\n{}", ctx("╭"), ascii_art(&b, w, h));
                let (b, _, _) = render(&mut f, "╯");
                let at = |x: usize, y: usize| b[y * w + x];
                assert!((cy..cy + light).all(|y| at(0, y) >= 254), "{}: left arm must reach the left edge\n{}", ctx("╯"), ascii_art(&b, w, h));
                assert!((cx..cx + light).all(|x| at(x, 0) >= 254), "{}: top arm must reach the top edge\n{}", ctx("╯"), ascii_art(&b, w, h));
                assert!((0..w).all(|x| at(x, h - 1) == 0) && (0..h).all(|y| at(w - 1, y) == 0), "{}: nothing on the bottom / right edges\n{}", ctx("╯"), ascii_art(&b, w, h));

                // --- The other rounded corners.
                let (b, _, _) = render(&mut f, "╮");
                let at = |x: usize, y: usize| b[y * w + x];
                assert!((cy..cy + light).all(|y| at(0, y) >= 254), "{}: left arm\n{}", ctx("╮"), ascii_art(&b, w, h));
                assert!((cx..cx + light).all(|x| at(x, h - 1) >= 254), "{}: bottom arm\n{}", ctx("╮"), ascii_art(&b, w, h));
                assert!((0..w).all(|x| at(x, 0) == 0) && (0..h).all(|y| at(w - 1, y) == 0), "{}: top / right edges empty\n{}", ctx("╮"), ascii_art(&b, w, h));
                let (b, _, _) = render(&mut f, "╰");
                let at = |x: usize, y: usize| b[y * w + x];
                assert!((cy..cy + light).all(|y| at(w - 1, y) >= 254), "{}: right arm\n{}", ctx("╰"), ascii_art(&b, w, h));
                assert!((cx..cx + light).all(|x| at(x, 0) >= 254), "{}: top arm\n{}", ctx("╰"), ascii_art(&b, w, h));
                assert!((0..w).all(|x| at(x, h - 1) == 0) && (0..h).all(|y| at(0, y) == 0), "{}: bottom / left edges empty\n{}", ctx("╰"), ascii_art(&b, w, h));

                // --- T-junctions: exact unions of the arms (corner squares filled, no notches).
                let (b, _, _) = render(&mut f, "├");
                assert_exact_rects(&b, w, h, &[(cx, 0, cx + light, h), (cx, cy, w, cy + light)], &ctx("├"));
                let (b, _, _) = render(&mut f, "┤");
                assert_exact_rects(&b, w, h, &[(cx, 0, cx + light, h), (0, cy, cx + light, cy + light)], &ctx("┤"));
                let (b, _, _) = render(&mut f, "┬");
                assert_exact_rects(&b, w, h, &[(0, cy, w, cy + light), (cx, cy, cx + light, h)], &ctx("┬"));
                let (b, _, _) = render(&mut f, "┴");
                assert_exact_rects(&b, w, h, &[(0, cy, w, cy + light), (cx, 0, cx + light, cy + light)], &ctx("┴"));

                // --- Dashed lines: ink on the center line touching both edges, with gaps along the stroke.
                let (b, _, _) = render(&mut f, "┄");
                let row: Vec<u8> = (0..w).map(|x| b[cy * w + x]).collect();
                assert!(row[0] >= 254 && row[w - 1] >= 254, "{}: dashes start flush at both edges\n{}", ctx("┄"), ascii_art(&b, w, h));
                assert!(row.iter().any(|&p| p == 0), "{}: gaps between dashes\n{}", ctx("┄"), ascii_art(&b, w, h));
                assert!((0..h).filter(|&y| y < cy || y >= cy + light).all(|y| (0..w).all(|x| b[y * w + x] == 0)), "{}: nothing off the stroke", ctx("┄"));
                let (b, _, _) = render(&mut f, "┆");
                let col: Vec<u8> = (0..h).map(|y| b[y * w + cx]).collect();
                assert!(col[0] >= 254 && col[h - 1] >= 254, "{}: dashes start flush at both edges\n{}", ctx("┆"), ascii_art(&b, w, h));
                assert!(col.iter().any(|&p| p == 0), "{}: gaps between dashes\n{}", ctx("┆"), ascii_art(&b, w, h));
                assert!((0..w).filter(|&x| x < cx || x >= cx + light).all(|x| (0..h).all(|y| b[y * w + x] == 0)), "{}: nothing off the stroke", ctx("┆"));

                // --- Diagonals: ink near the corners they connect.
                let near = |b: &[u8], x0: usize, y0: usize| (y0..y0 + h / 4).any(|y| (x0..x0 + w / 4).any(|x| b[y * w + x] > 0));
                let (b, _, _) = render(&mut f, "╱");
                assert!(near(&b, w - w / 4, 0) && near(&b, 0, h - h / 4), "{}: top-right to bottom-left\n{}", ctx("╱"), ascii_art(&b, w, h));
                let (b, _, _) = render(&mut f, "╲");
                assert!(near(&b, 0, 0) && near(&b, w - w / 4, h - h / 4), "{}: top-left to bottom-right\n{}", ctx("╲"), ascii_art(&b, w, h));
                let (b, _, _) = render(&mut f, "╳");
                assert!(near(&b, 0, 0) && near(&b, w - w / 4, 0) && near(&b, 0, h - h / 4) && near(&b, w - w / 4, h - h / 4), "{}: all four corners\n{}", ctx("╳"), ascii_art(&b, w, h));

                // --- Tiling: a stack of │ and a row of ─ leaves no seam between cells.
                let (v, _, _) = render(&mut f, "│");
                let col: Vec<u8> = (0..h).map(|y| v[y * w + cx]).collect();
                assert!(col.iter().all(|&p| p >= 254), "{}: gap in the vertical stroke", ctx("│"));
            }
        }
    }
}
