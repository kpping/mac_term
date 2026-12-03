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


