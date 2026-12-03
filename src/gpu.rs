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

/// Font + glyph atlas for one backing scale. Shared by every window on that scale, so a second
/// window or tab costs no extra atlas memory.
struct GlyphSet {
    scale: f64,
    /// Font size in tenths of a point.
    pt10: u32,
    font: Font,
    atlas: Retained<ProtocolObject<dyn MTLTexture>>,
    atlas_size: usize,
    cache: HashMap<u64, u32>, // (ch, ext, style, span) -> packed atlas origin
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
    palette: [u32; 256],
    pub default_fg: u32,
    pub default_bg: u32,
    /// Cursor color set by the program (OSC 12) for the window being drawn.
    cursor_dyn: Option<u32>,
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

pub fn build_palette() -> [u32; 256] {
    let mut p = [0u32; 256];
    p[..16].copy_from_slice(&crate::config::get().ansi);
    let lvl = [0, 95, 135, 175, 215, 255u32];
    for i in 0..216 {
        let (r, g, b) = (lvl[i / 36], lvl[(i / 6) % 6], lvl[i % 6]);
        p[16 + i] = r << 16 | g << 8 | b;
    }
    for i in 0..24 { let v = 8 + 10 * i as u32; p[232 + i] = v << 16 | v << 8 | v; }
    p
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
            palette: build_palette(), default_fg: crate::config::get().foreground, default_bg: crate::config::get().background,
            cursor_dyn: None,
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
            cache: HashMap::new(), next_slot: 0, generation: 0,
        });
        self.sets.len() - 1
    }

    /// Cell size in pixels at `scale`.
    pub fn cell_px(&mut self, scale: f64, pt: f64) -> (usize, usize) {
        let i = self.set_index(scale, pt);
        (self.sets[i].font.cell_w, self.sets[i].font.cell_h)
    }

    fn resolve(&self, c: Color, default: u32) -> u32 {
        match c.0 >> 24 {
            1 => self.palette[(c.0 & 255) as usize],
            2 => c.0 & 0xffffff,
            _ => default,
        }
    }

    /// Packed atlas origin for the cluster, rasterizing on a cache miss. The bool means the
    /// atlas was reset/grown (earlier slots are invalid).
    fn glyph(&mut self, si: usize, term: &Term, cell: &Cell, style: u8, span: usize) -> Option<(u32, bool)> {
        let device = self.device.clone();
        let set = &mut self.sets[si];
        let key = (cell.ch as u64) << 32 | (cell.ext as u64) << 16 | (style as u64) << 4 | span as u64;
        if let Some(&v) = set.cache.get(&key) { return Some((v, false)); }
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
            set.next_slot = 0;
            set.generation += 1;
            return Some((0, true));
        }
        set.next_slot = slot + span;
        let (x, y) = ((slot % per_row) * cw, (slot / per_row) * ch);
        let mut text = String::with_capacity(8);
        text.push(cell.ch);
        text.extend(term.cluster(cell.ext));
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
        set.cache.insert(key, packed);
        Some((packed, false))
    }

    fn build_row(&mut self, r: &mut Renderer, si: usize, term: &Term, row: usize, cursor: Option<usize>, vp: &ViewParams) -> bool {
        let cfg = crate::config::get();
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
        let mut skip = false;
        for c in 0..term.cols {
            if skip {
                // Covered by the wide quad of the icon to its left.
                skip = false;
                r.shadow[row * term.cols + c] = Inst { pos: c as u32 | (row as u32) << 16, ..Inst::default() };
                continue;
            }
            let mut cell = src.get(c).copied().unwrap_or(Cell::BLANK);
            if overlay && c >= term.cur_col && c - term.cur_col < vp.preedit.len() {
                cell = vp.preedit[c - term.cur_col];
            }
            let in_bar = row == 0 && !vp.bar.is_empty() && c >= bar_start;
            if in_bar { cell = vp.bar[c - bar_start]; }
            // iTerm "bright bold": bold ANSI 0-7 -> 8-15, bold default text -> white.
            let bold = cell.attrs & BOLD != 0;
            let mut fg = match cell.fg.0 >> 24 {
                1 if bold && (cell.fg.0 & 255) < 8 => self.palette[(cell.fg.0 & 255) as usize + 8],
                0 if bold => cfg.bold_color,
                _ => self.resolve(cell.fg, self.default_fg),
            };
            let mut bg = self.resolve(cell.bg, self.default_bg);
            if cell.attrs & INVERSE != 0 { std::mem::swap(&mut fg, &mut bg); }
            let is_cursor = cursor == Some(c);
            if is_cursor && vp.cursor_shape == crate::config::CursorShape::Block {
                match self.cursor_dyn.or(cfg.cursor_color) {
                    None => std::mem::swap(&mut fg, &mut bg),
                    Some(cc) => { fg = cfg.cursor_text.unwrap_or(bg); bg = cc; }
                }
            }
            if let Some(k) = row_hits.iter().position(|h| !in_bar && c >= h.1 && c <= h.2) {
                bg = if vp.cur_hit == Some(lo + k) { MATCH_CUR_BG } else { MATCH_BG };
                fg = MATCH_FG;
            }
            if selected(c) { bg = cfg.selection_bg; fg = cfg.selection_fg; }
            if cell.attrs & DIM != 0 {
                fg = (((fg >> 16 & 255) * 6 / 10) << 16) | (((fg >> 8 & 255) * 6 / 10) << 8) | ((fg & 255) * 6 / 10);
            }
            let mut span = if cell.attrs & WIDE_CONT != 0 { 0 } else if cell.attrs & WIDE != 0 { 2 } else { 1 };
            // Nerd Font style icons (private use, except powerline) are wider than a cell: when the
            // next cell is an untouched blank, let the icon use both, like iTerm2 and kitty.
            let u = cell.ch as u32;
            if span == 1 && ((0xE000..=0xF8FF).contains(&u) && !(0xE0A0..=0xE0D7).contains(&u) || u >= 0xF0000)
                && cell.ext == 0 && !in_bar && !overlay && !is_cursor && !selected(c) && c + 1 < term.cols
                && !row_hits.iter().any(|h| c + 1 >= h.1 && c <= h.2) && cursor != Some(c + 1)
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
            let blank = cell.ch == ' ' && cell.ext == 0 && style & (STYLE_UNDERLINE | STYLE_STRIKE) == 0;
            let (mut slot, mut has) = (0u32, 0u32);
            if span != 0 && !blank {
                if let Some((s, rst)) = self.glyph(si, term, &cell, style, span) {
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

    pub fn render(&mut self, r: &mut Renderer, term: &mut Term, vp_px: (f64, f64), scale: f64, vp: &ViewParams) {
        // Colors the program set with OSC 4/10/11/12 apply to this window only, so swap them in
        // for the frame and put the shared ones back afterwards.
        let saved = (self.palette, self.default_fg, self.default_bg);
        if let Some(p) = &term.pal_override { self.palette = **p; }
        if let Some(c) = term.dyn_fg { self.default_fg = c; }
        if let Some(c) = term.dyn_bg { self.default_bg = c; }
        self.cursor_dyn = term.dyn_cursor;
        if r.colors_gen != term.colors_gen {
            r.colors_gen = term.colors_gen;
            term.mark_all_dirty();
        }
        self.render_inner(r, term, vp_px, scale, vp);
        (self.palette, self.default_fg, self.default_bg) = saved;
        self.cursor_dyn = None;
    }

    fn render_inner(&mut self, r: &mut Renderer, term: &mut Term, vp_px: (f64, f64), scale: f64, vp: &ViewParams) {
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
            reset |= self.build_row(r, si, term, row, cursor, vp);
            term.grid[row].dirty = false;
        }
        if reset {
            // Atlas overflowed mid-frame: earlier slots were invalidated. Rebuild everything.
            for row in 0..term.rows {
                let cursor = (show_cursor && row == cur.0).then_some(cur.1);
                self.build_row(r, si, term, row, cursor, vp);
            }
        }
        r.built_for = Some((si, self.sets[si].generation));

        // Copy shadow into the next of FRAMES buffers so an in-flight frame is never overwritten.
        r.frame = (r.frame + 1) % FRAMES;
        let bytes = n * std::mem::size_of::<Inst>();
        if r.bufs[r.frame].is_none() {
            r.bufs[r.frame] = self.device.newBufferWithLength_options(bytes, MTLResourceOptions::StorageModeShared);
        }
        let Some(buf) = r.bufs[r.frame].clone() else { return };
        unsafe { std::ptr::copy_nonoverlapping(r.shadow.as_ptr() as *const u8, buf.contents().as_ptr().cast(), bytes) };

        let Some(drawable) = r.layer.nextDrawable() else { return };
        let pass = MTLRenderPassDescriptor::new();
        let att = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        att.setTexture(Some(&drawable.texture()));
        att.setLoadAction(MTLLoadAction::Clear);
        att.setStoreAction(MTLStoreAction::Store);
        let (cr, cg, cb) = (self.default_bg >> 16 & 255, self.default_bg >> 8 & 255, self.default_bg & 255);
        att.setClearColor(MTLClearColor { red: cr as f64 / 255.0, green: cg as f64 / 255.0, blue: cb as f64 / 255.0, alpha: 1.0 });
        let Some(cmd) = self.queue.commandBuffer() else { return };
        let Some(enc) = cmd.renderCommandEncoderWithDescriptor(&pass) else { return };
        enc.setRenderPipelineState(&self.pipeline);
        let set = &self.sets[si];
        let pad = pad_px(scale);
        let u = Uniforms {
            cell: [set.font.cell_w as f32, set.font.cell_h as f32],
            vp: [vp_px.0 as f32, vp_px.1 as f32],
            pad: [pad.0 as f32, pad.1 as f32],
            gamma: if scale < 1.5 { 0.45 } else { 0.85 },
            cthick: ((set.font.cell_h as f64 / 14.0).round()).max(1.0) as f32,
            cursor: { let c = self.cursor_dyn.or(crate::config::get().cursor_color).unwrap_or(self.default_fg);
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
    }
}
