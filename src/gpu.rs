//! Metal renderer: one instanced quad per cell, glyph coverage from an R8 atlas.
//! CPU work per frame is proportional to the number of *dirty rows*.
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::{ns_string, NSString};
use objc2_metal::*;
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};

use crate::glyph::*;
use crate::term::*;

/// Glyph atlas starts small (1 MB) and doubles on overflow, up to ATLAS_MAX.
const ATLAS_START: usize = 1024;
const ATLAS_MAX: usize = 2048;
const FRAMES: usize = 3;

const SHADER: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct Inst { uint pos; uint slot; uint fg; uint bg; uint sg; };
struct U { float2 cell; float2 vp; float2 pad; float gamma; float cthick; float4 cursor; };
struct VOut { float4 p [[position]]; float4 fg [[flat]]; float4 bg [[flat]]; float2 local; float2 slot [[flat]]; float has [[flat]]; float shape [[flat]]; };
float4 unpack(uint c) { return float4((c >> 16) & 255, (c >> 8) & 255, c & 255, 255) / 255.0; }
vertex VOut vs(uint vid [[vertex_id]], uint iid [[instance_id]], constant Inst* I [[buffer(0)]], constant U& u [[buffer(1)]]) {
  Inst i = I[iid];
  VOut o;
  uint span = i.sg & 0xff;
  float2 corner = float2(vid & 1, vid >> 1);
  float2 cellpx = float2(u.cell.x * span, u.cell.y);
  float2 px = float2(i.pos & 0xffff, i.pos >> 16) * u.cell + corner * cellpx + u.pad;
  o.p = span == 0 ? float4(2, 2, 2, 1) : float4(px.x / u.vp.x * 2 - 1, 1 - px.y / u.vp.y * 2, 0, 1);
  o.fg = unpack(i.fg); o.bg = unpack(i.bg);
  o.local = corner * cellpx;
  o.slot = float2(i.slot & 0xffff, i.slot >> 16);
  o.has = (i.sg >> 8) & 1;
  o.shape = (i.sg >> 9) & 3;
  return o;
}
fragment float4 fs(VOut v [[stage_in]], constant U& u [[buffer(1)]], texture2d<float, access::read> atlas [[texture(0)]]) {
  float a = v.has > 0.5 ? atlas.read(uint2(v.slot + floor(v.local))).r : 0.0;
  // Coverage curve: thicken light-on-dark text (u.gamma < 1), like macOS font smoothing.
  if (dot(v.fg.rgb, float3(0.3, 0.59, 0.11)) > dot(v.bg.rgb, float3(0.3, 0.59, 0.11))) a = pow(a, u.gamma);
  float3 rgb = mix(v.bg.rgb, v.fg.rgb, a);
  // Bar (1) and underline (2) cursors are painted over the cell edge.
  if (v.shape == 1.0 && v.local.x < u.cthick) rgb = u.cursor.rgb;
  if (v.shape == 2.0 && v.local.y >= u.cell.y - u.cthick) rgb = u.cursor.rgb;
  return float4(rgb, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Inst { pos: u32, slot: u32, fg: u32, bg: u32, sg: u32 }

#[repr(C)]
struct Uniforms { cell: [f32; 2], vp: [f32; 2], pad: [f32; 2], gamma: f32, cthick: f32, cursor: [f32; 4] }

/// Per-frame view state owned by the UI layer.
pub struct ViewParams<'a> {
    /// Lines scrolled back from the live screen (0 = live). Must be <= scrollback length.
    pub offset: usize,
    /// Normalized selection, inclusive: ((row id, col), (row id, col)).
    pub sel: Option<((u64, usize), (u64, usize))>,
    /// The selection is a rectangle: rows between the ids, columns between the two columns.
    pub sel_rect: bool,
    /// IME composition cells drawn at the cursor.
    pub preedit: &'a [Cell],
    /// Search hits (sorted by row id, then column) and the index of the current one.
    pub hits: &'a [Hit],
    pub cur_hit: Option<usize>,
    /// Search bar cells drawn right-aligned on the top row (empty = no search).
    pub bar: &'a [Cell],
    /// Font size of this window in points (zoom).
    pub font_pt: f64,
    /// Cursor shape for this frame, and whether it is in the visible phase of its blink.
    pub cursor_shape: crate::config::CursorShape,
    pub cursor_on: bool,
}

const MATCH_BG: u32 = 0xe6c84a;
const MATCH_CUR_BG: u32 = 0xff9a3c;
const MATCH_FG: u32 = 0x000000;

/// Cache key for a multi-char cluster (combining marks or a span-2 consonant+SARA AM pair),
/// independent of any `Term`'s local pool. Holds the base char plus up to 9 extra chars.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct ClusterKey {
    chars: [char; 10],
    len: u8,
    style: u8,
    span: u8,
}

impl ClusterKey {
    fn new(base: char, extra: &[char], style: u8, span: usize) -> ClusterKey {
        debug_assert!(extra.len() <= 9);
        let mut chars = ['\0'; 10];
        chars[0] = base;
        let n = extra.len().min(9);
        chars[1..1 + n].copy_from_slice(&extra[..n]);
        ClusterKey { chars, len: (1 + n) as u8, style, span: span as u8 }
    }
}

/// Whether `(base, next)` is a Thai or Lao consonant followed by SARA AM (U+0E33 / U+0EB3),
/// whose nikhahit ring overhangs the preceding consonant and must be rasterized across both cells.
fn is_sara_am_pair(base: char, next: char) -> bool {
    (('\u{0E01}'..='\u{0E2E}').contains(&base) && next == '\u{0E33}')
        || (('\u{0E81}'..='\u{0EAE}').contains(&base) && next == '\u{0EB3}')
}

/// Font + glyph atlas for one backing scale. Shared by every window on that scale, so a second
/// window or tab costs no extra atlas memory.
struct GlyphSet {
    scale: f64,
    /// Font size in tenths of a point.
    pt10: u32,
    font: Font,
    atlas: Retained<ProtocolObject<dyn MTLTexture>>,
    atlas_size: usize,
    /// Plain single-char cells (`ext == 0`): (ch, style, span) -> packed atlas origin.
    cache: HashMap<u64, u32>,
    /// Combining clusters (`ext != 0`), keyed by actual chars so different windows never collide.
    cluster_cache: HashMap<ClusterKey, u32>,
    next_slot: usize,
    /// Bumped whenever cached slots are invalidated; renderers rebuild when it changes.
    generation: u64,
}

/// Process-wide Metal state: one device, queue, pipeline, and glyph sets.
pub struct Gpu {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    sets: Vec<GlyphSet>,
}

/// Per-window render state: the layer and instance buffers.
pub struct Renderer {
    pub layer: Retained<CAMetalLayer>,
    shadow: Vec<Inst>,
    bufs: Vec<Option<Retained<ProtocolObject<dyn MTLBuffer>>>>,
    frame: usize,
    last_cursor: (usize, usize),
    cols: usize,
    /// (glyph set index, generation) the shadow was built against.
    built_for: Option<(usize, u64)>,
    /// `Term::colors_gen` the shadow was built against.
    colors_gen: u32,
}

/// The 256-color palette for `ansi`: the 16 given colors, the 6x6x6 cube and the grayscale ramp.
pub fn build_palette_from(ansi: &[u32; 16]) -> [u32; 256] {
    let mut p = [0u32; 256];
    p[..16].copy_from_slice(ansi);
    let lvl = [0, 95, 135, 175, 215, 255u32];
    for i in 0..216 {
        let (r, g, b) = (lvl[i / 36], lvl[(i / 6) % 6], lvl[i % 6]);
        p[16 + i] = r << 16 | g << 8 | b;
    }
    for i in 0..24 { let v = 8 + 10 * i as u32; p[232 + i] = v << 16 | v << 8 | v; }
    p
}

/// The palette for the global config's ANSI colors (windows build theirs from `Theme::ansi`; tests compare against this).
#[cfg(test)]
pub fn build_palette() -> [u32; 256] { build_palette_from(&crate::config::get().ansi) }

/// Everything a frame reads about color, resolved once per frame from the `Term` (`.workflow/spec.md` §4).
pub(crate) struct FrameColors {
    pub palette: [u32; 256],
    pub fg: u32,
    pub bg: u32,
    pub bold: u32,
    pub cursor: Option<u32>,
    pub cursor_text: Option<u32>,
    pub sel_bg: u32,
    pub sel_fg: u32,
}

impl FrameColors {
    /// The window's theme with the colors the program set (OSC 4/10/11/12) layered on top.
    pub(crate) fn from_term(term: &Term) -> FrameColors {
        FrameColors {
            palette: term.pal_override.as_deref().copied().unwrap_or(*term.base_palette),
            fg: term.dyn_fg.unwrap_or(term.theme.foreground),
            bg: term.dyn_bg.unwrap_or(term.theme.background),
            bold: term.theme.bold_color,
            cursor: term.dyn_cursor.or(term.theme.cursor_color),
            cursor_text: term.theme.cursor_text,
            sel_bg: term.theme.selection_bg,
            sel_fg: term.theme.selection_fg,
        }
    }

    fn resolve(&self, c: Color, default: u32) -> u32 {
        match c.0 >> 24 {
            1 => self.palette[(c.0 & 255) as usize],
            2 => c.0 & 0xffffff,
            _ => default,
        }
    }
}

fn make_atlas(device: &Retained<ProtocolObject<dyn MTLDevice>>, size: usize) -> Option<Retained<ProtocolObject<dyn MTLTexture>>> {
    let td = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::R8Unorm, size, size, false)
    };
    td.setUsage(MTLTextureUsage::ShaderRead);
    device.newTextureWithDescriptor(&td)
}

/// Padding in pixels at a backing scale.
pub fn pad_px(scale: f64) -> (f64, f64) { { let c = crate::config::get(); ((c.padding_x * scale).round(), (c.padding_y * scale).round()) } }

impl Renderer {
    pub fn new(layer: Retained<CAMetalLayer>, gpu: &Gpu) -> Renderer {
        layer.setDevice(Some(&gpu.device));
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        layer.setFramebufferOnly(true);
        layer.setMaximumDrawableCount(2);
        Renderer {
            layer, shadow: Vec::new(), bufs: (0..FRAMES).map(|_| None).collect(), frame: 0,
            last_cursor: (0, 0), cols: 0, built_for: None, colors_gen: 0,
        }
    }
}

/// Does the Metal drawable's actual pixel size match the viewport we are about to render?
/// A mismatch (e.g. a leftover 1x1 or pre-resize drawable) would be stretched by CoreAnimation,
/// blurring glyphs and shifting them relative to mouse coordinates.
pub(crate) fn drawable_matches_vp(tex_px: (usize, usize), vp_px: (f64, f64)) -> bool {
    tex_px.0 > 0 && tex_px.1 > 0
        && tex_px.0 == vp_px.0.max(1.0).round() as usize
        && tex_px.1 == vp_px.1.max(1.0).round() as usize
}

impl Gpu {
    pub fn new() -> Option<Gpu> {
        let device = MTLCreateSystemDefaultDevice()?;
        let queue = device.newCommandQueue()?;
        let lib = device
            .newLibraryWithSource_options_error(&NSString::from_str(SHADER), None)
            .map_err(|e| eprintln!("shader compile: {e}")).ok()?;
        let vs = lib.newFunctionWithName(ns_string!("vs"))?;
        let fs = lib.newFunctionWithName(ns_string!("fs"))?;
        let pd = MTLRenderPipelineDescriptor::new();
        pd.setVertexFunction(Some(&vs));
        pd.setFragmentFunction(Some(&fs));
        unsafe { pd.colorAttachments().objectAtIndexedSubscript(0) }.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        let pipeline = device.newRenderPipelineStateWithDescriptor_error(&pd).ok()?;
        Some(Gpu {
            device, queue, pipeline, sets: Vec::new(),
        })
    }

    /// Index of the glyph set for `scale`, created on first use.
    fn set_index(&mut self, scale: f64, pt: f64) -> usize {
        let pt10 = (pt * 10.0).round() as u32;
        if let Some(i) = self.sets.iter().position(|s| s.scale == scale && s.pt10 == pt10) { return i; }
        let cfg = crate::config::get();
        let atlas = make_atlas(&self.device, ATLAS_START).expect("atlas texture");
        self.sets.push(GlyphSet {
            scale, pt10, font: Font::new(cfg.font.as_deref(), pt10 as f64 / 10.0, scale, cfg.line_gap), atlas, atlas_size: ATLAS_START,
            cache: HashMap::new(), cluster_cache: HashMap::new(), next_slot: 0, generation: 0,
        });
        self.sets.len() - 1
    }

    /// Cell size in pixels at `scale`.
    pub fn cell_px(&mut self, scale: f64, pt: f64) -> (usize, usize) {
        let i = self.set_index(scale, pt);
        (self.sets[i].font.cell_w, self.sets[i].font.cell_h)
    }

    /// Packed atlas origin for the glyph (`base` + `extra`), rasterizing on a cache miss.
    /// The bool means the atlas was reset/grown (earlier slots are invalid).
    fn glyph(&mut self, si: usize, base: char, extra: &[char], style: u8, span: usize) -> Option<(u32, bool)> {
        let device = self.device.clone();
        let set = &mut self.sets[si];
        let plain_key = (base as u64) << 16 | (style as u64) << 4 | span as u64;
        let cluster_key = (!extra.is_empty()).then(|| ClusterKey::new(base, extra, style, span));
        if let Some(ck) = cluster_key {
            if let Some(&v) = set.cluster_cache.get(&ck) { return Some((v, false)); }
        } else if let Some(&v) = set.cache.get(&plain_key) {
            return Some((v, false));
        }
        let (cw, ch) = (set.font.cell_w, set.font.cell_h);
        let per_row = set.atlas_size / cw;
        if per_row < 2 || set.atlas_size / ch == 0 { return None; }
        let mut slot = set.next_slot;
        if span == 2 && slot % per_row == per_row - 1 { slot += 1; } // keep wide glyph on one row
        if slot / per_row >= set.atlas_size / ch {
            if set.atlas_size < ATLAS_MAX {
                if let Some(t) = make_atlas(&device, set.atlas_size * 2) {
                    set.atlas = t;
                    set.atlas_size *= 2;
                }
            }
            set.cache.clear();
            set.cluster_cache.clear();
            set.next_slot = 0;
            set.generation += 1;
            return Some((0, true));
        }
        set.next_slot = slot + span;
        let (x, y) = ((slot % per_row) * cw, (slot / per_row) * ch);
        let mut text = String::with_capacity(8);
        text.push(base);
        text.extend(extra.iter().copied());
        let bytes = set.font.rasterize(&text, style, span);
        let region = MTLRegion {
            origin: MTLOrigin { x, y, z: 0 },
            size: MTLSize { width: cw * span, height: ch, depth: 1 },
        };
        unsafe {
            set.atlas.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                region, 0, NonNull::new_unchecked(bytes.as_ptr() as *mut c_void), cw * span);
        }
        let packed = x as u32 | (y as u32) << 16;
        if let Some(ck) = cluster_key { set.cluster_cache.insert(ck, packed); }
        else { set.cache.insert(plain_key, packed); }
        Some((packed, false))
    }

    fn build_row(&mut self, r: &mut Renderer, si: usize, term: &Term, colors: &FrameColors, row: usize, cursor: Option<usize>, vp: &ViewParams) -> bool {
        let mut reset = false;
        let sb = term.scrollback.len();
        let l = sb + row - vp.offset;
        let src: &[Cell] = if l < sb { &term.scrollback[l] } else { &term.grid[l - sb].cells };
        let id = term.scrolled_total + row as u64 - vp.offset as u64;
        let overlay = vp.offset == 0 && row == term.cur_row && !vp.preedit.is_empty();
        let lo = vp.hits.partition_point(|h| h.0 < id);
        let row_hits = &vp.hits[lo..lo + vp.hits[lo..].iter().take_while(|h| h.0 == id).count()];
        let bar_start = term.cols.saturating_sub(vp.bar.len());
        let selected = |c: usize| vp.sel.is_some_and(|(s, e)| if vp.sel_rect { id >= s.0 && id <= e.0 && c >= s.1 && c <= e.1 } else { (id, c) >= s && (id, c) <= e });
        let cursor_resting = (vp.offset == 0 && term.cursor_visible && vp.preedit.is_empty() && vp.bar.is_empty() && row == term.cur_row).then_some(term.cur_col);
        let cell_at = |col: usize| -> (Cell, u8) {
            let in_bar = row == 0 && !vp.bar.is_empty() && col >= bar_start;
            if in_bar { return (vp.bar[col - bar_start], 2); }
            if overlay && col >= term.cur_col && col - term.cur_col < vp.preedit.len() {
                return (vp.preedit[col - term.cur_col], 1);
            }
            (src.get(col).copied().unwrap_or(Cell::BLANK), 0)
        };
        let hit_kind = |col: usize, src_tag: u8| -> Option<bool> {
            row_hits.iter().position(|h| src_tag != 2 && col >= h.1 && col <= h.2)
                .map(|k| vp.cur_hit == Some(lo + k))
        };
        let mut skip = false;
        let mut merged_buf = ['\0'; 9];
        for c in 0..term.cols {
            if skip {
                // Covered by the wide quad of the glyph to its left (Nerd Font icon or SARA AM pair).
                skip = false;
                r.shadow[row * term.cols + c] = Inst { pos: c as u32 | (row as u32) << 16, ..Inst::default() };
                continue;
            }
            let (mut cell, cell_src) = cell_at(c);
            // iTerm "bright bold": bold ANSI 0-7 -> 8-15, bold default text -> white.
            let bold = cell.attrs & BOLD != 0;
            let mut fg = match cell.fg.0 >> 24 {
                1 if bold && (cell.fg.0 & 255) < 8 => colors.palette[(cell.fg.0 & 255) as usize + 8],
                0 if bold => colors.bold,
                _ => colors.resolve(cell.fg, colors.fg),
            };
            let mut bg = colors.resolve(cell.bg, colors.bg);
            if cell.attrs & INVERSE != 0 { std::mem::swap(&mut fg, &mut bg); }
            let is_cursor = cursor == Some(c);
            if is_cursor && vp.cursor_shape == crate::config::CursorShape::Block {
                match colors.cursor {
                    None => std::mem::swap(&mut fg, &mut bg),
                    Some(cc) => { fg = colors.cursor_text.unwrap_or(bg); bg = cc; }
                }
            }
            let my_hit = hit_kind(c, cell_src);
            if let Some(is_cur) = my_hit {
                bg = if is_cur { MATCH_CUR_BG } else { MATCH_BG };
                fg = MATCH_FG;
            }
            if selected(c) { bg = colors.sel_bg; fg = colors.sel_fg; }
            if cell.attrs & DIM != 0 {
                fg = (((fg >> 16 & 255) * 6 / 10) << 16) | (((fg >> 8 & 255) * 6 / 10) << 8) | ((fg & 255) * 6 / 10);
            }
            let mut span = if cell.attrs & WIDE_CONT != 0 { 0 } else if cell.attrs & WIDE != 0 { 2 } else { 1 };
            let mut merged_len = 0usize;
            // Thai/Lao SARA AM (ำ / ຳ) overhangs the preceding consonant: rasterize consonant +
            // marks + ำ as one span-2 glyph so the ring is never clipped while keeping the grid
            // text intact for erase, copy and search.
            if span == 1 && c + 1 < term.cols && cell.attrs & CONCEAL == 0 && !is_cursor && cursor != Some(c + 1)
                && cursor_resting != Some(c) && cursor_resting != Some(c + 1)
            {
                let (next, next_src) = cell_at(c + 1);
                if is_sara_am_pair(cell.ch, next.ch)
                    && next_src == cell_src
                    && next.attrs == cell.attrs && next.fg == cell.fg && next.bg == cell.bg
                    && selected(c) == selected(c + 1)
                    && hit_kind(c + 1, next_src) == my_hit
                {
                    let c_ext = term.cluster(cell.ext);
                    let n_ext = term.cluster(next.ext);
                    if c_ext.len() + 1 + n_ext.len() <= merged_buf.len() {
                        merged_buf[..c_ext.len()].copy_from_slice(c_ext);
                        merged_buf[c_ext.len()] = next.ch;
                        merged_buf[c_ext.len() + 1..c_ext.len() + 1 + n_ext.len()].copy_from_slice(n_ext);
                        merged_len = c_ext.len() + 1 + n_ext.len();
                        span = 2;
                        skip = true;
                    }
                }
            }
            // Nerd Font style icons (private use, except powerline) are wider than a cell: when the
            // next cell is an untouched blank, let the icon use both, like iTerm2 and kitty.
            let u = cell.ch as u32;
            if span == 1 && ((0xE000..=0xF8FF).contains(&u) && !(0xE0A0..=0xE0D7).contains(&u) || u >= 0xF0000)
                && cell.ext == 0 && cell_src != 2 && !overlay && !is_cursor && !selected(c) && c + 1 < term.cols
                && !row_hits.iter().any(|h| c + 1 >= h.1 && c <= h.2) && cursor != Some(c + 1)
                && cursor_resting != Some(c) && cursor_resting != Some(c + 1)
            {
                let n = src.get(c + 1).copied().unwrap_or(Cell::BLANK);
                if n.ch == ' ' && n.ext == 0 && n.bg == cell.bg && n.attrs & (WIDE | WIDE_CONT | INVERSE | UNDERLINE | STRIKE) == 0
                    && cell.attrs & (INVERSE | UNDERLINE | STRIKE) == 0 && !selected(c + 1)
                {
                    span = 2;
                    skip = true;
                }
            }
            if cell.attrs & CONCEAL != 0 { cell.ch = ' '; cell.ext = 0; }
            let mut style = 0u8;
            if cell.attrs & BOLD != 0 { style |= STYLE_BOLD; }
            if cell.attrs & ITALIC != 0 { style |= STYLE_ITALIC; }
            if cell.attrs & UNDERLINE != 0 { style |= STYLE_UNDERLINE | (((cell.attrs & UL_MASK) >> UL_SHIFT) as u8) << STYLE_UL_SHIFT; }
            if cell.attrs & STRIKE != 0 { style |= STYLE_STRIKE; }
            let extra = if merged_len > 0 { &merged_buf[..merged_len] } else { term.cluster(cell.ext) };
            let blank = cell.ch == ' ' && extra.is_empty() && style & (STYLE_UNDERLINE | STYLE_STRIKE) == 0;
            let (mut slot, mut has) = (0u32, 0u32);
            if span != 0 && !blank {
                if let Some((s, rst)) = self.glyph(si, cell.ch, extra, style, span) {
                    reset |= rst;
                    slot = s; has = 1;
                }
            }
            let shape = if !is_cursor { 0 } else {
                match vp.cursor_shape { crate::config::CursorShape::Block => 0, crate::config::CursorShape::Bar => 1, crate::config::CursorShape::Underline => 2 }
            };
            r.shadow[row * term.cols + c] = Inst {
                pos: c as u32 | (row as u32) << 16, slot, fg, bg, sg: span as u32 | has << 8 | shape << 9,
            };
        }
        reset
    }

    /// Render a frame. Returns `true` only when a drawable matching `vp_px` was actually committed.
    pub fn render(&mut self, r: &mut Renderer, term: &mut Term, vp_px: (f64, f64), scale: f64, vp: &ViewParams) -> bool {
        // This window's theme with its program-set colors on top; nothing is shared between windows.
        let colors = FrameColors::from_term(term);
        if r.colors_gen != term.colors_gen {
            r.colors_gen = term.colors_gen;
            term.mark_all_dirty();
        }
        self.render_inner(r, term, &colors, vp_px, scale, vp)
    }

    fn render_inner(&mut self, r: &mut Renderer, term: &mut Term, colors: &FrameColors, vp_px: (f64, f64), scale: f64, vp: &ViewParams) -> bool {
        let si = self.set_index(scale, vp.font_pt);
        let n = term.cols * term.rows;
        let generation = self.sets[si].generation;
        let stale = r.built_for != Some((si, generation));
        if r.shadow.len() != n || r.cols != term.cols {
            r.shadow = vec![Inst::default(); n];
            r.cols = term.cols;
            for b in &mut r.bufs { *b = None; }
            term.mark_all_dirty();
        } else if stale {
            // Glyph slots changed (atlas reset by another window, or a scale change).
            term.mark_all_dirty();
        }
        let cur = (term.cur_row, term.cur_col);
        let show_cursor = term.cursor_visible && vp.cursor_on && vp.offset == 0 && vp.preedit.is_empty() && vp.bar.is_empty();
        if r.last_cursor != cur && r.last_cursor.0 < term.rows { term.grid[r.last_cursor.0].dirty = true; }
        if cur.0 < term.rows { term.grid[cur.0].dirty = true; }
        r.last_cursor = cur;

        let mut reset = false;
        for row in 0..term.rows {
            if !term.grid[row].dirty { continue; }
            let cursor = (show_cursor && row == cur.0).then_some(cur.1);
            reset |= self.build_row(r, si, term, colors, row, cursor, vp);
            term.grid[row].dirty = false;
        }
        if reset {
            // Atlas overflowed mid-frame: earlier slots were invalidated. Rebuild everything.
            for row in 0..term.rows {
                let cursor = (show_cursor && row == cur.0).then_some(cur.1);
                self.build_row(r, si, term, colors, row, cursor, vp);
            }
        }
        r.built_for = Some((si, self.sets[si].generation));

        // Copy shadow into the next of FRAMES buffers so an in-flight frame is never overwritten.
        r.frame = (r.frame + 1) % FRAMES;
        let bytes = n * std::mem::size_of::<Inst>();
        if r.bufs[r.frame].is_none() {
            r.bufs[r.frame] = self.device.newBufferWithLength_options(bytes, MTLResourceOptions::StorageModeShared);
        }
        let Some(buf) = r.bufs[r.frame].clone() else { return false };
        unsafe { std::ptr::copy_nonoverlapping(r.shadow.as_ptr() as *const u8, buf.contents().as_ptr().cast(), bytes) };

        let Some(drawable) = r.layer.nextDrawable() else { return false };
        let tex = drawable.texture();
        // Never present a stale-sized drawable (e.g. a leftover 1x1 or pre-resize texture): drop it
        // so the caller retries once CAMetalLayer hands back a drawable at the exact viewport size.
        if !drawable_matches_vp((tex.width(), tex.height()), vp_px) { return false; }
        let pass = MTLRenderPassDescriptor::new();
        let att = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        att.setTexture(Some(&tex));
        att.setLoadAction(MTLLoadAction::Clear);
        att.setStoreAction(MTLStoreAction::Store);
        let (cr, cg, cb) = (colors.bg >> 16 & 255, colors.bg >> 8 & 255, colors.bg & 255);
        att.setClearColor(MTLClearColor { red: cr as f64 / 255.0, green: cg as f64 / 255.0, blue: cb as f64 / 255.0, alpha: 1.0 });
        let Some(cmd) = self.queue.commandBuffer() else { return false };
        let Some(enc) = cmd.renderCommandEncoderWithDescriptor(&pass) else { return false };
        enc.setRenderPipelineState(&self.pipeline);
        let set = &self.sets[si];
        let pad = pad_px(scale);
        let u = Uniforms {
            cell: [set.font.cell_w as f32, set.font.cell_h as f32],
            vp: [vp_px.0 as f32, vp_px.1 as f32],
            pad: [pad.0 as f32, pad.1 as f32],
            gamma: if scale < 1.5 { 0.45 } else { 0.85 },
            cthick: ((set.font.cell_h as f64 / 14.0).round()).max(1.0) as f32,
            cursor: { let c = colors.cursor.unwrap_or(colors.fg);
                [(c >> 16 & 255) as f32 / 255.0, (c >> 8 & 255) as f32 / 255.0, (c & 255) as f32 / 255.0, 1.0] },
        };
        unsafe {
            enc.setVertexBuffer_offset_atIndex(Some(&buf), 0, 0);
            enc.setVertexBytes_length_atIndex(NonNull::from(&u).cast(), std::mem::size_of::<Uniforms>(), 1);
            enc.setFragmentBytes_length_atIndex(NonNull::from(&u).cast(), std::mem::size_of::<Uniforms>(), 1);
            enc.setFragmentTexture_atIndex(Some(&set.atlas), 0);
            enc.drawPrimitives_vertexStart_vertexCount_instanceCount(MTLPrimitiveType::TriangleStrip, 0, 4, n);
        }
        enc.endEncoding();
        cmd.presentDrawable(ProtocolObject::from_ref(&*drawable));
        cmd.commit();
        true
    }
}

#[cfg(test)]
mod geometry_tests {
    use super::*;

    #[test]
    fn drawable_size_must_match_viewport_pixels() {
        assert!(drawable_matches_vp((1600, 1200), (1600.0, 1200.0)));
        assert!(!drawable_matches_vp((1, 1), (1600.0, 1200.0)), "shrunk 1x1 drawable must be rejected");
        assert!(!drawable_matches_vp((1600, 1144), (1600.0, 1200.0)), "28pt tab-bar mismatch must be rejected");
        assert!(!drawable_matches_vp((800, 600), (1600.0, 1200.0)), "1x vs 2x scale mismatch must be rejected");
        assert!(!drawable_matches_vp((0, 0), (1.0, 1.0)));
    }

    #[test]
    fn shared_atlas_does_not_collide_clusters_across_terms() {
        let Some(mut gpu) = Gpu::new() else {
            eprintln!("skipping shared_atlas_does_not_collide_clusters_across_terms: no Metal device");
            return;
        };
        let si = gpu.set_index(2.0, 13.0);
        let feed = |t: &mut Term, s: &str| {
            let mut p = vte::Parser::new();
            p.advance(t, s.as_bytes());
        };
        let glyph_of = |gpu: &mut Gpu, t: &Term, cell: &Cell, style: u8, span: usize| {
            gpu.glyph(si, cell.ch, t.cluster(cell.ext), style, span).unwrap().0
        };
        // Two independent windows/tabs that both assign ext=1 and ext=2 to different Thai marks:
        let mut tab_a = Term::new(20, 4, 100);
        let mut tab_b = Term::new(20, 4, 100);
        feed(&mut tab_a, "ร์ช้");
        feed(&mut tab_b, "สรุปช\u{0E4D}");

        let cell_a_ro = tab_a.grid[0].cells[0]; // ร + ์ (ext == 1)
        let cell_b_ro = tab_b.grid[0].cells[1]; // ร + ุ (ext == 1)
        assert_eq!((cell_a_ro.ch, cell_b_ro.ch), ('ร', 'ร'));
        assert_eq!(cell_a_ro.ext, cell_b_ro.ext, "both tabs reuse the same local pool index");

        let slot_a_ro = glyph_of(&mut gpu, &tab_a, &cell_a_ro, 0, 1);
        let slot_b_ro = glyph_of(&mut gpu, &tab_b, &cell_b_ro, 0, 1);
        assert_ne!(slot_a_ro, slot_b_ro, "รุ must not reuse ร์'s atlas slot across tabs");

        let cell_a_cho = tab_a.grid[0].cells[1]; // ช + ้ (ext == 2)
        let cell_b_cho = tab_b.grid[0].cells[3]; // ช + ํ (ext == 2)
        assert_eq!((cell_a_cho.ch, cell_b_cho.ch), ('ช', 'ช'));
        assert_eq!(cell_a_cho.ext, cell_b_cho.ext);

        let slot_a_cho = glyph_of(&mut gpu, &tab_a, &cell_a_cho, 0, 1);
        let slot_b_cho = glyph_of(&mut gpu, &tab_b, &cell_b_cho, 0, 1);
        assert_ne!(slot_a_cho, slot_b_cho, "ชํ must not reuse ช้'s atlas slot across tabs");

        // Same-Term RIS (ESC c) resets the pool and reuses ext=1; must not collide with pre-RIS slot.
        let mut tab_ris = Term::new(20, 4, 100);
        feed(&mut tab_ris, "ร์");
        let before_ris = glyph_of(&mut gpu, &tab_ris, &tab_ris.grid[0].cells[0], 0, 1);
        feed(&mut tab_ris, "\x1bcรุ");
        let after_ris = glyph_of(&mut gpu, &tab_ris, &tab_ris.grid[0].cells[0], 0, 1);
        assert_ne!(before_ris, after_ris, "รุ after RIS must not reuse pre-RIS ร์ slot");

        // Style and span variations must get distinct slots.
        let slot_b_ro_bold = glyph_of(&mut gpu, &tab_b, &cell_b_ro, STYLE_BOLD, 1);
        let slot_b_ro_wide = glyph_of(&mut gpu, &tab_b, &cell_b_ro, 0, 2);
        assert_ne!(slot_b_ro, slot_b_ro_bold, "bold cluster must not alias regular cluster");
        assert_ne!(slot_b_ro, slot_b_ro_wide, "span-2 cluster must not alias span-1 cluster");

        // Identical cluster in a third tab with a different local ext index still hits the cache.
        let mut tab_c = Term::new(20, 4, 100);
        feed(&mut tab_c, "กิรุ");
        let cell_c_ro = tab_c.grid[0].cells[1]; // ร + ุ (ext == 2, whereas tab_b had ext == 1)
        assert_ne!(cell_c_ro.ext, cell_b_ro.ext);
        let slot_c_ro = glyph_of(&mut gpu, &tab_c, &cell_c_ro, 0, 1);
        assert_eq!(slot_c_ro, slot_b_ro, "same cluster across tabs should share one atlas slot");
    }

    #[test]
    fn sara_am_renders_as_span2_when_eligible() {
        let Some(mut gpu) = Gpu::new() else {
            eprintln!("skipping sara_am_renders_as_span2_when_eligible: no Metal device");
            return;
        };
        let si = gpu.set_index(2.0, 13.0);
        let mut term = Term::new(20, 2, 0);
        let mut p = vte::Parser::new();
        // น้ำ (cols 0-1), ชำ (cols 2-3), ກຳ (cols 4-5), aำ (cols 6-7, not a consonant)
        p.advance(&mut term, "น้ำชำກຳaำ".as_bytes());
        let mut r = Renderer::new(CAMetalLayer::new(), &gpu);
        r.shadow = vec![Inst::default(); term.cols * term.rows];
        r.cols = term.cols;
        let colors = FrameColors::from_term(&term);
        let base_vp = ViewParams {
            offset: 0, sel: None, sel_rect: false, preedit: &[], hits: &[], cur_hit: None,
            bar: &[], font_pt: 13.0, cursor_shape: crate::config::CursorShape::Block, cursor_on: false,
        };
        gpu.build_row(&mut r, si, &term, &colors, 0, None, &base_vp);
        let span_at = |r: &Renderer, c: usize| r.shadow[c].sg & 0xff;
        assert_eq!((span_at(&r, 0), span_at(&r, 1)), (2, 0), "น้ำ merges into span 2");
        assert_eq!((span_at(&r, 2), span_at(&r, 3)), (2, 0), "ชำ merges into span 2");
        assert_eq!((span_at(&r, 4), span_at(&r, 5)), (2, 0), "Lao ກຳ merges into span 2");
        assert_eq!((span_at(&r, 6), span_at(&r, 7)), (1, 1), "non-consonant + ำ stays span 1");

        // Cursor on either cell disables merging for that pair so the cursor stays single-cell.
        gpu.build_row(&mut r, si, &term, &colors, 0, Some(3), &base_vp);
        assert_eq!((span_at(&r, 2), span_at(&r, 3)), (1, 1), "cursor on ำ splits pair back to span 1");
        assert_eq!((span_at(&r, 0), span_at(&r, 1)), (2, 0), "other pairs still merge");

        // Partial selection across the pair disables merging for that pair.
        let sel_vp = ViewParams { sel: Some(((0, 0), (0, 0))), ..base_vp };
        gpu.build_row(&mut r, si, &term, &colors, 0, None, &sel_vp);
        assert_eq!((span_at(&r, 0), span_at(&r, 1)), (1, 1), "partial selection splits pair back to span 1");
    }

    #[test]
    fn sara_am_blink_stable_cursor_guard() {
        let Some(mut gpu) = Gpu::new() else {
            eprintln!("skipping sara_am_blink_stable_cursor_guard: no Metal device");
            return;
        };
        let si = gpu.set_index(2.0, 13.0);
        let mut term = Term::new(20, 2, 10);
        let mut p = vte::Parser::new();
        p.advance(&mut term, "น้ำชำ".as_bytes());
        let mut r = Renderer::new(CAMetalLayer::new(), &gpu);
        r.shadow = vec![Inst::default(); term.cols * term.rows];
        r.cols = term.cols;
        let colors = FrameColors::from_term(&term);
        let base_vp = ViewParams {
            offset: 0, sel: None, sel_rect: false, preedit: &[], hits: &[], cur_hit: None,
            bar: &[], font_pt: 13.0, cursor_shape: crate::config::CursorShape::Block, cursor_on: false,
        };
        let span_at = |r: &Renderer, c: usize| r.shadow[c].sg & 0xff;

        // Blink-off frame (cursor = None) with the logical cursor resting on either cell of ชำ.
        term.cursor_visible = true;
        term.cur_row = 0;
        for col in [2usize, 3] {
            term.cur_col = col;
            gpu.build_row(&mut r, si, &term, &colors, 0, None, &base_vp);
            assert_eq!((span_at(&r, 2), span_at(&r, 3)), (1, 1), "cursor resting on col {col}: pair stays split when blink is off");
            assert_eq!((span_at(&r, 0), span_at(&r, 1)), (2, 0), "unrelated pair still merges");
        }

        // With Find bar or IME preedit up, show_cursor is false so cursor_resting must not split pairs.
        term.cur_col = 3;
        let bar = [Cell { ch: 'x', ext: 0, ..term.grid[0].cells[0] }];
        let bar_vp = ViewParams { bar: &bar, ..base_vp };
        gpu.build_row(&mut r, si, &term, &colors, 0, None, &bar_vp);
        assert_eq!((span_at(&r, 2), span_at(&r, 3)), (2, 0), "Find bar open: pair merges even at cur_col");

        term.cur_col = 6;
        let base_cell = term.grid[0].cells[0];
        let pre = [Cell { ch: 'ก', ext: 0, ..base_cell }, Cell { ch: 'ำ', ext: 0, ..base_cell }];
        let pre_vp = ViewParams { preedit: &pre, ..base_vp };
        gpu.build_row(&mut r, si, &term, &colors, 0, None, &pre_vp);
        assert_eq!((span_at(&r, 6), span_at(&r, 7)), (2, 0), "IME preedit pair over blank cells starting at cur_col merges");
        assert_eq!(r.shadow[6].sg >> 8 & 1, 1, "merged IME preedit glyph is drawn at col 6");

        // Nerd Font / PUA icon widening uses the same cursor_resting guard (no blink flicker).
        let mut pua_term = Term::new(20, 2, 0);
        let mut pua_p = vte::Parser::new();
        pua_p.advance(&mut pua_term, "\u{E000} ".as_bytes());
        let pua_colors = FrameColors::from_term(&pua_term);
        pua_term.cursor_visible = true;
        pua_term.cur_row = 0;
        for col in [0usize, 1] {
            pua_term.cur_col = col;
            gpu.build_row(&mut r, si, &pua_term, &pua_colors, 0, None, &base_vp);
            assert_eq!((span_at(&r, 0), span_at(&r, 1)), (1, 1), "PUA icon stays span 1 when cursor rests on col {col}");
        }
        pua_term.cursor_visible = false;
        pua_term.cur_col = 0;
        gpu.build_row(&mut r, si, &pua_term, &pua_colors, 0, None, &base_vp);
        assert_eq!((span_at(&r, 0), span_at(&r, 1)), (2, 0), "PUA icon widens to span 2 when cursor is hidden");

        // Positive control: with the cursor hidden the same pair merges.
        term.cursor_visible = false;
        term.cur_col = 3;
        gpu.build_row(&mut r, si, &term, &colors, 0, None, &base_vp);
        assert_eq!((span_at(&r, 2), span_at(&r, 3)), (2, 0), "hidden cursor: pair merges");

        // Positive control: scrolled back (vp.offset > 0) with cursor visible still merges.
        p.advance(&mut term, "\r\n\r\n".as_bytes());
        assert_eq!(term.scrollback.len(), 1);
        term.cursor_visible = true;
        term.cur_row = 0;
        term.cur_col = 3;
        let scrolled_vp = ViewParams { offset: 1, ..base_vp };
        gpu.build_row(&mut r, si, &term, &colors, 0, None, &scrolled_vp);
        assert_eq!((span_at(&r, 2), span_at(&r, 3)), (2, 0), "scrolled back: pair merges");
    }

    #[test]
    fn sara_am_does_not_merge_grid_consonant_with_preedit() {
        let Some(mut gpu) = Gpu::new() else {
            eprintln!("skipping sara_am_does_not_merge_grid_consonant_with_preedit: no Metal device");
            return;
        };
        let si = gpu.set_index(2.0, 13.0);
        let base_vp = ViewParams {
            offset: 0, sel: None, sel_rect: false, preedit: &[], hits: &[], cur_hit: None,
            bar: &[], font_pt: 13.0, cursor_shape: crate::config::CursorShape::Block, cursor_on: false,
        };
        let span_at = |r: &Renderer, c: usize| r.shadow[c].sg & 0xff;
        let mut term = Term::new(20, 2, 0);
        let mut p = vte::Parser::new();
        p.advance(&mut term, "ช".as_bytes());
        term.cursor_visible = false;
        term.cur_row = 0;
        term.cur_col = 1;
        let base = term.grid[0].cells[0];
        let pre = [Cell { ch: 'ำ', ext: 0, ..base }];
        let vp = ViewParams { preedit: &pre, ..base_vp };
        let mut r = Renderer::new(CAMetalLayer::new(), &gpu);
        r.shadow = vec![Inst::default(); term.cols * term.rows];
        r.cols = term.cols;
        let colors = FrameColors::from_term(&term);
        gpu.build_row(&mut r, si, &term, &colors, 0, None, &vp);
        assert_eq!((span_at(&r, 0), span_at(&r, 1)), (1, 1), "grid consonant does not merge with preedit ำ");
        assert_eq!(r.shadow[1].sg >> 8 & 1, 1, "the preedit ำ is still drawn in col 1");
    }

    #[test]
    fn sara_am_does_not_merge_grid_consonant_with_search_bar() {
        let Some(mut gpu) = Gpu::new() else {
            eprintln!("skipping sara_am_does_not_merge_grid_consonant_with_search_bar: no Metal device");
            return;
        };
        let si = gpu.set_index(2.0, 13.0);
        let mut term = Term::new(20, 2, 0);
        let mut p = vte::Parser::new();
        p.advance(&mut term, format!("{}ช", " ".repeat(18)).as_bytes());
        term.cursor_visible = false;
        term.cur_row = 1;
        term.cur_col = 0;
        let base = term.grid[0].cells[18];
        let bar = [Cell { ch: 'ำ', ext: 0, ..base }];
        let vp = ViewParams {
            offset: 0, sel: None, sel_rect: false, preedit: &[], hits: &[], cur_hit: None,
            bar: &bar, font_pt: 13.0, cursor_shape: crate::config::CursorShape::Block, cursor_on: false,
        };
        let mut r = Renderer::new(CAMetalLayer::new(), &gpu);
        r.shadow = vec![Inst::default(); term.cols * term.rows];
        r.cols = term.cols;
        let colors = FrameColors::from_term(&term);
        gpu.build_row(&mut r, si, &term, &colors, 0, None, &vp);
        let span_at = |r: &Renderer, c: usize| r.shadow[c].sg & 0xff;
        assert_eq!((span_at(&r, 18), span_at(&r, 19)), (1, 1), "grid consonant does not merge with search-bar ำ");
        assert_eq!(r.shadow[19].sg >> 8 & 1, 1, "the search-bar ำ is still drawn in col 19");
    }
}

/// Phase 2 (RED) tests for terminal profiles (`.workflow/spec.md` §4, §8.3).
#[cfg(test)]
mod profile_tests {
    use super::*;
    use crate::config::{Config, Profile};

    fn feed(t: &mut Term, s: &str) {
        let mut p = vte::Parser::new();
        p.advance(t, s.as_bytes());
    }

    #[test]
    fn build_palette_from_uses_profile_ansi() {
        let ansi: [u32; 16] = std::array::from_fn(|i| 0x0a0b0c + 0x010203 * i as u32);
        let p = build_palette_from(&ansi);
        assert_eq!(p[..16], ansi, "0..16 come from the given slice");
        // 16..232: the 6x6x6 cube.
        let lvl = [0u32, 95, 135, 175, 215, 255];
        for i in 0..216 {
            let want = lvl[i / 36] << 16 | lvl[(i / 6) % 6] << 8 | lvl[i % 6];
            assert_eq!(p[16 + i], want, "cube entry {}", 16 + i);
        }
        // 232..256: 24 grays from 8 in steps of 10.
        for i in 0..24 { let v = 8 + 10 * i as u32; assert_eq!(p[232 + i], v << 16 | v << 8 | v, "gray {}", 232 + i); }
        // Spot checks against the xterm table.
        assert_eq!((p[16], p[21], p[46], p[196], p[231]), (0x000000, 0x0000ff, 0x00ff00, 0xff0000, 0xffffff));
        assert_eq!((p[232], p[255]), (0x080808, 0xeeeeee));
        // The cube and ramp do not depend on the ANSI colors; the legacy builder agrees with them.
        let other = build_palette_from(&[0xffffff; 16]);
        assert_eq!(p[16..], other[16..]);
        assert_eq!(other[..16], [0xffffff; 16]);
        assert_eq!(p[16..], build_palette()[16..]);
        assert_eq!(build_palette_from(&crate::config::get().ansi), build_palette(), "build_palette() is build_palette_from(config ansi)");
        // Deterministic.
        assert_eq!(build_palette_from(&ansi), p);
    }

    #[test]
    fn frame_colors_respects_profile_and_default_cursor_override() {
        let cfg = Config { cursor_color: Some(0xff8800), cursor_text: Some(0x112233), ..Config::default() };
        let p = Profile {
            name: "p".into(),
            foreground: Some(0xeeeeee), background: Some(0x111111), bold_color: Some(0xffffff),
            selection_bg: Some(0x223344), selection_fg: Some(0x556677),
            cursor_color: Some(None), cursor_text: Some(None),
            ansi: { let mut a = [None; 16]; a[5] = Some(0x5555aa); a },
            ..Default::default()
        };
        let mut t = Term::new(20, 4, 100);
        t.apply_theme(cfg.resolve_theme(Some(&p)));
        let fc = FrameColors::from_term(&t);
        assert_eq!(fc.cursor, None, "`cursor_color = default` clears the global cursor color");
        assert_eq!(fc.cursor_text, None, "`cursor_text = default` clears the global cursor text color");
        assert_eq!((fc.fg, fc.bg, fc.bold), (0xeeeeee, 0x111111, 0xffffff));
        assert_eq!((fc.sel_bg, fc.sel_fg), (0x223344, 0x556677));
        assert_eq!(fc.palette, *t.base_palette);
        assert_eq!(fc.palette[5], 0x5555aa);
        assert_eq!(fc.palette[1], cfg.ansi[1], "unset ansi entries come from the global config");
        assert_eq!(fc.palette[16..], build_palette()[16..]);

        // --- Program overrides are layered on top of the theme, per window.
        feed(&mut t, "\x1b]10;#010203\x07\x1b]11;#040506\x07\x1b]12;#070809\x07\x1b]4;5;#aabbcc\x07\x1b]4;200;#0a0b0c\x07");
        let fc = FrameColors::from_term(&t);
        assert_eq!((fc.fg, fc.bg, fc.cursor), (0x010203, 0x040506, Some(0x070809)));
        assert_eq!((fc.palette[5], fc.palette[200]), (0xaabbcc, 0x0a0b0c));
        assert_eq!(fc.palette[1], cfg.ansi[1], "palette entries the program did not set follow the theme");
        assert_eq!((fc.bold, fc.cursor_text, fc.sel_bg, fc.sel_fg), (0xffffff, None, 0x223344, 0x556677), "OSC 10/11/12 do not touch these");
        // A new theme under the overrides: overrides stay, the rest follows.
        let mut t2 = cfg.resolve_theme(Some(&p));
        t2.ansi[1] = 0x123456;
        t2.ansi[5] = 0x777777;
        t2.foreground = 0x999999;
        t.apply_theme(t2);
        let fc = FrameColors::from_term(&t);
        assert_eq!((fc.fg, fc.palette[1], fc.palette[5]), (0x010203, 0x123456, 0xaabbcc));

        // --- Resets fall back to the profile, and never to the global cursor color.
        feed(&mut t, "\x1b]110\x07\x1b]111\x07\x1b]112\x07");
        let fc = FrameColors::from_term(&t);
        assert_eq!((fc.fg, fc.bg, fc.cursor), (0x999999, 0x111111, None));
        feed(&mut t, "\x1b]104\x07");
        let fc = FrameColors::from_term(&t);
        assert_eq!(fc.palette, *t.base_palette);
        assert_eq!((fc.palette[1], fc.palette[5], fc.palette[200]), (0x123456, 0x777777, build_palette()[200]));

        // --- A profile that says nothing about the cursor inherits the global cursor colors.
        let q = Profile { name: "q".into(), background: Some(0x222222), ..Default::default() };
        let mut t = Term::new(20, 4, 100);
        t.apply_theme(cfg.resolve_theme(Some(&q)));
        let fc = FrameColors::from_term(&t);
        assert_eq!((fc.cursor, fc.cursor_text, fc.bg, fc.fg), (Some(0xff8800), Some(0x112233), 0x222222, cfg.foreground));
        feed(&mut t, "\x1b]12;#010101\x07");
        assert_eq!(FrameColors::from_term(&t).cursor, Some(0x010101), "OSC 12 beats the inherited global color");
        feed(&mut t, "\x1b]112\x07");
        assert_eq!(FrameColors::from_term(&t).cursor, Some(0xff8800));

        // --- No profile at all: exactly the global look.
        let mut t = Term::new(20, 4, 100);
        t.apply_theme(cfg.resolve_theme(None));
        let fc = FrameColors::from_term(&t);
        assert_eq!((fc.fg, fc.bg, fc.bold, fc.sel_bg, fc.sel_fg), (cfg.foreground, cfg.background, cfg.bold_color, cfg.selection_bg, cfg.selection_fg));
        assert_eq!((fc.cursor, fc.cursor_text), (Some(0xff8800), Some(0x112233)));
        assert_eq!(fc.palette, build_palette_from(&cfg.ansi));
        // Two windows with different themes give different frames (no shared mutable color state).
        let mut a = Term::new(20, 4, 100);
        let mut b = Term::new(20, 4, 100);
        a.apply_theme(cfg.resolve_theme(Some(&p)));
        b.apply_theme(cfg.resolve_theme(None));
        feed(&mut a, "\x1b]11;#0000ff\x07");
        assert_eq!((FrameColors::from_term(&a).bg, FrameColors::from_term(&b).bg), (0x0000ff, cfg.background));
    }
}
