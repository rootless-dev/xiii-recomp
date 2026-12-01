//! GDI32: device contexts, bitmaps (device-dependent and DIB sections),
//! brushes, pens, fonts, blits with every raster operation, lines,
//! pixels, device capabilities and the gamma ramp.
//!
//! Pixels are software-rasterized. A window DC draws into a surface the
//! size of its top-level window's client area; the surface is shown in
//! the host window when the DC is released and after each blit. Text is
//! measured with fixed metrics per font size; glyphs are not drawn (only
//! opaque backgrounds are).

pub mod dib;
pub mod raster;

use std::collections::HashMap;

use super::abi::{Ctx, stdcall};
use super::kernel32::{put_u32, write_u32s};
use super::table::HostTable;
use super::user32::{self, Rect};
use crate::host;
use crate::mem::{Fault, MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE};
use dib::{DibFormat, DibInfo, Pixels};
use raster::SourceImage;

pub fn register(t: &mut HostTable) {
    let g = "gdi32";
    t.add(g, "CreateCompatibleDC", stdcall!(create_compatible_dc));
    t.add(g, "DeleteDC", stdcall!(delete_dc));
    t.add(g, "SelectObject", stdcall!(select_object));
    t.add(g, "DeleteObject", stdcall!(delete_object));
    t.add(g, "GetStockObject", stdcall!(get_stock_object));
    t.add(g, "GetObjectA", stdcall!(get_object_a));
    t.add(g, "GetObjectType", stdcall!(get_object_type));
    t.add(g, "GetCurrentObject", stdcall!(get_current_object));
    t.add(g, "CreateSolidBrush", stdcall!(create_solid_brush));
    t.add(g, "CreatePatternBrush", stdcall!(create_pattern_brush));
    t.add(g, "CreatePen", stdcall!(create_pen));
    t.add(g, "CreateBitmap", stdcall!(create_bitmap));
    t.add(g, "CreateCompatibleBitmap", stdcall!(create_compatible_bitmap));
    t.add(g, "CreateDIBitmap", stdcall!(create_di_bitmap));
    t.add(g, "CreateDIBSection", stdcall!(create_dib_section));
    t.add(g, "GetDIBits", stdcall!(get_di_bits));
    t.add(g, "SetDIBitsToDevice", stdcall!(set_di_bits_to_device));
    t.add(g, "StretchDIBits", stdcall!(stretch_di_bits));
    t.add(g, "BitBlt", stdcall!(bit_blt));
    t.add(g, "StretchBlt", stdcall!(stretch_blt));
    t.add(g, "PatBlt", stdcall!(pat_blt));
    t.add(g, "SetPixel", stdcall!(set_pixel));
    t.add(g, "GetPixel", stdcall!(get_pixel));
    t.add(g, "MoveToEx", stdcall!(move_to_ex));
    t.add(g, "LineTo", stdcall!(line_to));
    t.add(g, "Rectangle", stdcall!(rectangle));
    t.add(g, "SetBkColor", stdcall!(set_bk_color));
    t.add(g, "GetBkColor", stdcall!(get_bk_color));
    t.add(g, "SetBkMode", stdcall!(set_bk_mode));
    t.add(g, "SetTextColor", stdcall!(set_text_color));
    t.add(g, "GetTextColor", stdcall!(get_text_color));
    t.add(g, "SetTextAlign", stdcall!(set_text_align));
    t.add(g, "SetStretchBltMode", stdcall!(set_stretch_blt_mode));
    t.add(g, "SetROP2", stdcall!(set_rop2));
    t.add(g, "GetDeviceCaps", stdcall!(get_device_caps));
    t.add(g, "GetDeviceGammaRamp", stdcall!(get_device_gamma_ramp));
    t.add(g, "SetDeviceGammaRamp", stdcall!(set_device_gamma_ramp));
    t.add(g, "CreateFontA", stdcall!(create_font_a));
    t.add(g, "CreateFontIndirectA", stdcall!(create_font_indirect_a));
    t.add(g, "GetTextExtentPoint32A", stdcall!(get_text_extent_point32_a));
    t.add(g, "GetTextExtentPointA", stdcall!(get_text_extent_point32_a));
    t.add(g, "GetTextMetricsA", stdcall!(get_text_metrics_a));
    t.add(g, "TextOutA", stdcall!(text_out_a));
    t.add(g, "ExtTextOutA", stdcall!(ext_text_out_a));
    t.add(g, "GdiFlush", stdcall!(gdi_flush));
    t.add(g, "SelectPalette", stdcall!(select_palette));
    t.add(g, "RealizePalette", stdcall!(realize_palette));
}

/// What a DC draws on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DcKind {
    Memory,
    /// Client area of `hwnd`, drawn on the surface of top-level `top`.
    Window { hwnd: u32, top: u32 },
    /// The whole screen: drawing is discarded.
    Screen,
}

/// A resolved drawing target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Bitmap(u32),
    Surface(u32),
    None,
}

#[derive(Clone, Debug)]
pub struct Dc {
    pub kind: DcKind,
    /// Device offset of logical (0, 0).
    pub origin: (i32, i32),
    /// Device clip rectangle.
    pub clip: Option<Rect>,
    pub bitmap: u32,
    pub brush: u32,
    pub pen: u32,
    pub font: u32,
    pub palette: u32,
    pub text_color: u32,
    pub bk_color: u32,
    pub bk_mode: u32,
    pub stretch_mode: u32,
    pub text_align: u32,
    pub rop2: u32,
    pub pos: (i32, i32),
}

#[derive(Clone, Debug)]
pub struct Bitmap {
    pub width: i32,
    pub height: i32,
    pub bpp: u16,
    pub pixels: Pixels,
    /// DC the bitmap is selected into.
    pub selected: u32,
    /// The bitmap info header of a DIB section.
    pub header: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub enum Brush {
    /// `0x00RRGGBB`.
    Solid(u32),
    Null,
    Pattern { width: i32, height: i32, pixels: Vec<u32> },
}

#[derive(Clone, Copy, Debug)]
pub struct Pen {
    pub style: u32,
    pub width: u32,
    /// `COLORREF`.
    pub color: u32,
}

#[derive(Clone, Debug)]
pub struct Font {
    /// `LOGFONTA`, 60 bytes.
    pub logfont: Vec<u8>,
}

impl Font {
    fn height(&self) -> i32 {
        let h = i32::from_le_bytes(self.logfont[0..4].try_into().unwrap());
        if h == 0 { 16 } else { h.abs() }
    }

    /// Average and maximum character width.
    fn widths(&self) -> (i32, i32) {
        let w = i32::from_le_bytes(self.logfont[4..8].try_into().unwrap());
        let fixed = self.logfont[27] & 3 == 1;
        let avg = if w != 0 { w.abs() } else { ((self.height() * 9 + 10) / 20).max(3) };
        (avg, if fixed { avg } else { avg * 2 })
    }
}

#[derive(Clone, Debug)]
pub enum GdiObject {
    Dc(Dc),
    Bitmap(Bitmap),
    Brush(Brush, u32),
    Pen(Pen),
    Font(Font),
    Palette,
}

impl GdiObject {
    /// `OBJ_*` type.
    fn kind(&self) -> u32 {
        match self {
            GdiObject::Pen(_) => 1,
            GdiObject::Brush(..) => 2,
            GdiObject::Dc(d) => {
                if d.kind == DcKind::Memory {
                    10
                } else {
                    3
                }
            }
            GdiObject::Palette => 5,
            GdiObject::Font(_) => 6,
            GdiObject::Bitmap(_) => 7,
        }
    }
}

/// A window's client area pixels.
pub struct Surface {
    pub width: i32,
    pub height: i32,
    pub pixels: Vec<u32>,
    pub dirty: bool,
}

const STOCK_BASE: u32 = 0x0080_0000;
const STOCK_COUNT: u32 = 20;
const SYS_BRUSH_BASE: u32 = 0x0080_1000;
const DEFAULT_BITMAP: u32 = 0x0080_2000;

pub struct GdiState {
    next: u32,
    pub objects: HashMap<u32, GdiObject>,
    pub surfaces: HashMap<u32, Surface>,
}

fn colorref_to_rgb(c: u32) -> u32 {
    ((c & 0xFF) << 16) | (c & 0xFF00) | ((c >> 16) & 0xFF)
}

fn rgb_to_colorref(c: u32) -> u32 {
    colorref_to_rgb(c)
}

fn logfont(height: i32, width: i32, weight: u32, pitch: u8, face: &str) -> Vec<u8> {
    let mut f = vec![0u8; 60];
    f[0..4].copy_from_slice(&height.to_le_bytes());
    f[4..8].copy_from_slice(&width.to_le_bytes());
    f[16..20].copy_from_slice(&weight.to_le_bytes());
    f[27] = pitch;
    f[28..28 + face.len()].copy_from_slice(face.as_bytes());
    f
}

impl Default for GdiState {
    fn default() -> Self {
        let mut objects = HashMap::new();
        let stock = |i: u32| STOCK_BASE + 4 * i;
        let gray = |v: u32| v * 0x01_0101;
        for (i, brush) in [
            (0, Brush::Solid(0xFF_FFFF)),
            (1, Brush::Solid(gray(0xC0))),
            (2, Brush::Solid(gray(0x80))),
            (3, Brush::Solid(gray(0x40))),
            (4, Brush::Solid(0)),
            (5, Brush::Null),
            (18, Brush::Solid(0xFF_FFFF)),
        ] {
            objects.insert(stock(i), GdiObject::Brush(brush, 0));
        }
        objects.insert(stock(6), GdiObject::Pen(Pen { style: 0, width: 1, color: 0xFF_FFFF }));
        objects.insert(stock(7), GdiObject::Pen(Pen { style: 0, width: 1, color: 0 }));
        objects.insert(stock(8), GdiObject::Pen(Pen { style: 5, width: 1, color: 0 }));
        objects.insert(stock(19), GdiObject::Pen(Pen { style: 0, width: 1, color: 0 }));
        for (i, font) in [
            (10, logfont(12, 8, 400, 1, "Terminal")),
            (11, logfont(12, 9, 400, 1, "Courier")),
            (12, logfont(12, 9, 400, 2, "MS Sans Serif")),
            (13, logfont(16, 7, 700, 2, "System")),
            (14, logfont(16, 7, 700, 2, "System")),
            (16, logfont(16, 8, 400, 1, "Fixedsys")),
            (17, logfont(-11, 0, 400, 2, "MS Shell Dlg")),
        ] {
            objects.insert(stock(i), GdiObject::Font(Font { logfont: font }));
        }
        objects.insert(stock(15), GdiObject::Palette);
        for i in 0..31 {
            let color = colorref_to_rgb(user32::misc::sys_color(i));
            objects.insert(SYS_BRUSH_BASE + 4 * i, GdiObject::Brush(Brush::Solid(color), 0));
        }
        objects.insert(
            DEFAULT_BITMAP,
            GdiObject::Bitmap(Bitmap { width: 1, height: 1, bpp: 1, pixels: Pixels::Host(vec![0]), selected: 0, header: None }),
        );
        GdiState { next: 0x0040_0010, objects, surfaces: HashMap::new() }
    }
}

fn is_stock(h: u32) -> bool {
    (STOCK_BASE..STOCK_BASE + 0x3000).contains(&h)
}

impl GdiState {
    pub fn insert(&mut self, object: GdiObject) -> u32 {
        let h = self.next;
        self.next += 4;
        self.objects.insert(h, object);
        h
    }

    pub fn dc(&self, h: u32) -> Option<&Dc> {
        match self.objects.get(&h) {
            Some(GdiObject::Dc(d)) => Some(d),
            _ => None,
        }
    }

    pub fn dc_mut(&mut self, h: u32) -> Option<&mut Dc> {
        match self.objects.get_mut(&h) {
            Some(GdiObject::Dc(d)) => Some(d),
            _ => None,
        }
    }

    fn new_dc(&mut self, kind: DcKind, origin: (i32, i32), clip: Option<Rect>) -> u32 {
        let stock = |i: u32| STOCK_BASE + 4 * i;
        let dc = Dc {
            kind,
            origin,
            clip,
            bitmap: if kind == DcKind::Memory { DEFAULT_BITMAP } else { 0 },
            brush: stock(0),
            pen: stock(7),
            font: stock(13),
            palette: stock(15),
            text_color: 0,
            bk_color: 0xFF_FFFF,
            bk_mode: 2,
            stretch_mode: 1,
            text_align: 0,
            rop2: 13,
            pos: (0, 0),
        };
        self.insert(GdiObject::Dc(dc))
    }

    /// The drawing target of a DC.
    pub fn target(&self, hdc: u32) -> Target {
        match self.dc(hdc).map(|d| (d.kind, d.bitmap)) {
            Some((DcKind::Memory, bitmap)) if bitmap != DEFAULT_BITMAP => Target::Bitmap(bitmap),
            Some((DcKind::Window { top, .. }, _)) => Target::Surface(top),
            _ => Target::None,
        }
    }

    fn brush(&self, h: u32) -> Brush {
        match self.objects.get(&h) {
            Some(GdiObject::Brush(b, _)) => b.clone(),
            _ => Brush::Null,
        }
    }

    fn font(&self, h: u32) -> Font {
        match self.objects.get(&h) {
            Some(GdiObject::Font(f)) => f.clone(),
            _ => Font { logfont: logfont(16, 7, 700, 2, "System") },
        }
    }

    /// Forgets the surface of a destroyed window and its DCs.
    pub fn window_destroyed(&mut self, hwnd: u32) {
        self.surfaces.remove(&hwnd);
        self.objects.retain(|_, o| !matches!(o, GdiObject::Dc(Dc { kind: DcKind::Window { hwnd: h, .. }, .. }) if *h == hwnd));
    }

    /// Ensures the surface of a top-level window has the given size,
    /// keeping its content.
    fn ensure_surface(&mut self, top: u32, width: i32, height: i32) {
        let (width, height) = (width.max(1), height.max(1));
        let s = self.surfaces.entry(top).or_insert_with(|| Surface {
            width,
            height,
            pixels: vec![0; (width * height) as usize],
            dirty: false,
        });
        if s.width != width || s.height != height {
            let mut pixels = vec![0; (width * height) as usize];
            for y in 0..height.min(s.height) {
                let n = width.min(s.width) as usize;
                let (src, dst) = ((y * s.width) as usize, (y * width) as usize);
                pixels[dst..dst + n].copy_from_slice(&s.pixels[src..src + n]);
            }
            *s = Surface { width, height, pixels, dirty: true };
        }
    }

    /// Hands a window surface to the host when it changed.
    pub fn present(&mut self, top: u32) {
        if let Some(s) = self.surfaces.get_mut(&top)
            && s.dirty
        {
            s.dirty = false;
            host::present(top, s.width as u32, s.height as u32, s.pixels.clone());
        }
    }
}

fn gdi<'a>(ctx: &Ctx<'a>) -> std::sync::MutexGuard<'a, GdiState> {
    ctx.process.ui.gdi.lock().unwrap()
}

/// The handle of stock object `index`.
pub fn stock_object(_ctx: &Ctx, index: u32) -> u32 {
    if index < STOCK_COUNT { STOCK_BASE + 4 * index } else { 0 }
}

/// The brush of system colour `index`.
pub fn sys_color_brush(_ctx: &Ctx, index: u32) -> u32 {
    if index < 31 { SYS_BRUSH_BASE + 4 * index } else { 0 }
}

/// A DC for the client area of `hwnd` (the screen for 0), clipped to
/// `clip` (client coordinates).
pub fn window_dc(ctx: &Ctx, hwnd: u32, clip: Option<Rect>) -> u32 {
    if hwnd == 0 {
        return gdi(ctx).new_dc(DcKind::Screen, (0, 0), None);
    }
    let info = {
        let u = user32::user(ctx);
        u.window(hwnd).map(|_| {
            let top = u.top_level(hwnd);
            let top_client = u.screen_client(top);
            let client = u.screen_client(hwnd);
            (top, top_client, client)
        })
    };
    let Some((top, top_client, client)) = info else { return 0 };
    let origin = (client.left - top_client.left, client.top - top_client.top);
    let full = Rect::new(0, 0, client.width(), client.height());
    let c = clip.map_or(full, |c| c.intersect(&full)).offset(origin.0, origin.1);
    let mut g = gdi(ctx);
    g.ensure_surface(top, top_client.width(), top_client.height());
    g.new_dc(DcKind::Window { hwnd, top }, origin, Some(c))
}

/// Releases a DC from `GetDC`/`BeginPaint`, showing what was drawn.
pub fn release_window_dc(ctx: &Ctx, hdc: u32) -> bool {
    let mut g = gdi(ctx);
    let Some(kind) = g.dc(hdc).map(|d| d.kind) else { return false };
    match kind {
        DcKind::Window { top, .. } => {
            g.objects.remove(&hdc);
            g.present(top);
            true
        }
        DcKind::Screen => {
            g.objects.remove(&hdc);
            true
        }
        DcKind::Memory => false,
    }
}

/// Sets the text and background colours (`COLORREF`s) of a DC.
pub fn set_dc_colors(ctx: &Ctx, hdc: u32, text: u32, background: u32) {
    if let Some(d) = gdi(ctx).dc_mut(hdc) {
        d.text_color = text;
        d.bk_color = background;
    }
}

/// Device rectangle of a logical rectangle of a DC.
fn device_rect(d: &Dc, r: Rect) -> Rect {
    r.offset(d.origin.0, d.origin.1)
}

/// Fills a logical rectangle with a brush.
pub fn fill_rect(ctx: &Ctx, hdc: u32, rect: Rect, brush: u32) -> bool {
    let mut g = gdi(ctx);
    let Some(d) = g.dc(hdc).cloned() else { return false };
    let target = g.target(hdc);
    let b = g.brush(brush);
    g.blit(ctx.mem(), &target, d.clip, device_rect(&d, rect), None, &b, 0x00F0_0021);
    true
}

/// Inverts a one-pixel frame (`DrawFocusRect`).
pub fn invert_frame(ctx: &Ctx, hdc: u32, r: Rect) {
    let mut g = gdi(ctx);
    let Some(d) = g.dc(hdc).cloned() else { return };
    let target = g.target(hdc);
    for edge in [
        Rect::new(r.left, r.top, r.right, r.top + 1),
        Rect::new(r.left, r.bottom - 1, r.right, r.bottom),
        Rect::new(r.left, r.top + 1, r.left + 1, r.bottom - 1),
        Rect::new(r.right - 1, r.top + 1, r.right, r.bottom - 1),
    ] {
        g.blit(ctx.mem(), &target, d.clip, device_rect(&d, edge), None, &Brush::Solid(0), 0x0055_0009);
    }
}

/// Text size with the DC's font.
pub fn text_extent(ctx: &Ctx, hdc: u32, text: &str) -> (i32, i32) {
    let g = gdi(ctx);
    let font = g.dc(hdc).map(|d| g.font(d.font)).unwrap_or_else(|| g.font(STOCK_BASE + 4 * 13));
    let (avg, _) = font.widths();
    (avg * text.chars().count() as i32, font.height())
}

/// Draws text: the opaque background box (glyphs are not rasterized).
pub fn text_out(ctx: &Ctx, hdc: u32, x: i32, y: i32, text: &str) {
    let (w, h) = text_extent(ctx, hdc, text);
    let mut g = gdi(ctx);
    let Some(d) = g.dc(hdc).cloned() else { return };
    if d.bk_mode == 2 && w > 0 {
        let target = g.target(hdc);
        let r = device_rect(&d, Rect::new(x, y, x + w, y + h));
        g.blit(ctx.mem(), &target, d.clip, r, None, &Brush::Solid(colorref_to_rgb(d.bk_color)), 0x00F0_0021);
    }
}

/// Width and height of a bitmap.
pub fn bitmap_size(ctx: &Ctx, hbm: u32) -> Option<(i32, i32)> {
    match gdi(ctx).objects.get(&hbm) {
        Some(GdiObject::Bitmap(b)) => Some((b.width, b.height)),
        _ => None,
    }
}

/// Copies a whole bitmap to a DC at a logical position.
pub fn draw_bitmap(ctx: &Ctx, hdc: u32, x: i32, y: i32, hbm: u32) {
    let mut g = gdi(ctx);
    let Some(d) = g.dc(hdc).cloned() else { return };
    let Some((w, h)) = (match g.objects.get(&hbm) {
        Some(GdiObject::Bitmap(b)) => Some((b.width, b.height)),
        _ => None,
    }) else {
        return;
    };
    let src = g.read_source(ctx.mem(), &Target::Bitmap(hbm), Rect::new(0, 0, w, h));
    let target = g.target(hdc);
    g.blit(ctx.mem(), &target, d.clip, device_rect(&d, Rect::new(x, y, x + w, y + h)), Some(&src), &Brush::Null, 0x00CC_0020);
}

fn new_host_bitmap(g: &mut GdiState, width: i32, height: i32, bpp: u16, pixels: Vec<u32>) -> u32 {
    g.insert(GdiObject::Bitmap(Bitmap { width, height, bpp, pixels: Pixels::Host(pixels), selected: 0, header: None }))
}

/// A device-dependent bitmap from a DIB given as host bytes (header,
/// colour table and bits).
pub fn bitmap_from_bytes(ctx: &Ctx, data: &[u8]) -> Option<u32> {
    let info = dib::parse_info(data, 0)?;
    let pixels = dib::decode_bytes(&info, data.get(info.header_size as usize..)?);
    Some(new_host_bitmap(&mut gdi(ctx), info.width, info.height, 32, pixels))
}

/// A device-dependent bitmap from a packed DIB in guest memory.
pub fn bitmap_from_packed_dib(ctx: &Ctx, addr: u32) -> Option<u32> {
    let header = ctx.mem().read_bytes(addr, 40 + 1024 + 12).ok().or_else(|| ctx.mem().read_bytes(addr, 40).ok())?;
    let info = dib::parse_info(&header, 0)?;
    let size = dib::stride(info.width, info.bpp) * info.height as u32;
    let bits = ctx.mem().read_bytes(addr + info.header_size, size).ok()?;
    let pixels = dib::decode_bytes(&info, &bits);
    Some(new_host_bitmap(&mut gdi(ctx), info.width, info.height, 32, pixels))
}

/// Reads a `BITMAPINFO` header and colour table from guest memory.
fn read_info(ctx: &Ctx, bmi: u32, usage: u32) -> Option<DibInfo> {
    let mem = ctx.mem();
    let size = mem.read_u32(bmi).ok()?;
    let want = size + 1024 + 12;
    let bytes = (1..=4).rev().find_map(|k| mem.read_bytes(bmi, want * k / 4).ok())?;
    dib::parse_info(&bytes, usage)
}

/// Present a window surface after a blit to it.
fn flush_target(g: &mut GdiState, target: &Target) {
    if let Target::Surface(top) = target {
        g.present(*top);
    }
}

fn create_compatible_dc(ctx: &mut Ctx, _hdc: u32) -> u32 {
    gdi(ctx).new_dc(DcKind::Memory, (0, 0), None)
}

fn delete_dc(ctx: &mut Ctx, hdc: u32) -> bool {
    let mut g = gdi(ctx);
    let Some(d) = g.dc(hdc).cloned() else { return false };
    if let Some(GdiObject::Bitmap(b)) = g.objects.get_mut(&d.bitmap) {
        b.selected = 0;
    }
    if let DcKind::Window { top, .. } = d.kind {
        g.present(top);
    }
    g.objects.remove(&hdc);
    true
}

fn select_object(ctx: &mut Ctx, hdc: u32, object: u32) -> u32 {
    let mut g = gdi(ctx);
    let Some(kind) = g.objects.get(&object).map(GdiObject::kind) else { return 0 };
    let Some(d) = g.dc(hdc).cloned() else { return 0 };
    match kind {
        7 => {
            if d.kind != DcKind::Memory {
                return 0;
            }
            let busy = matches!(g.objects.get(&object), Some(GdiObject::Bitmap(b)) if b.selected != 0 && b.selected != hdc);
            if busy {
                return 0;
            }
            if let Some(GdiObject::Bitmap(b)) = g.objects.get_mut(&d.bitmap) {
                b.selected = 0;
            }
            if object != DEFAULT_BITMAP
                && let Some(GdiObject::Bitmap(b)) = g.objects.get_mut(&object)
            {
                b.selected = hdc;
            }
            let dc = g.dc_mut(hdc).unwrap();
            std::mem::replace(&mut dc.bitmap, object)
        }
        2 => std::mem::replace(&mut g.dc_mut(hdc).unwrap().brush, object),
        1 => std::mem::replace(&mut g.dc_mut(hdc).unwrap().pen, object),
        6 => std::mem::replace(&mut g.dc_mut(hdc).unwrap().font, object),
        _ => 0,
    }
}

fn delete_object(ctx: &mut Ctx, object: u32) -> bool {
    if is_stock(object) {
        return true;
    }
    let mut g = gdi(ctx);
    let selected = match g.objects.get(&object) {
        None => return false,
        Some(GdiObject::Dc(_)) => return false,
        Some(GdiObject::Bitmap(b)) => b.selected != 0,
        Some(_) => g.objects.values().any(|o| matches!(o, GdiObject::Dc(d) if d.brush == object || d.pen == object || d.font == object)),
    };
    if selected {
        return false;
    }
    if let Some(GdiObject::Bitmap(Bitmap { pixels: Pixels::Dib(f), .. })) = g.objects.remove(&object) {
        let _ = ctx.mem().free(f.bits, 0, crate::mem::MEM_RELEASE);
    }
    true
}

fn get_stock_object(ctx: &mut Ctx, index: u32) -> u32 {
    stock_object(ctx, index)
}

fn get_object_type(ctx: &mut Ctx, object: u32) -> u32 {
    gdi(ctx).objects.get(&object).map_or(0, GdiObject::kind)
}

fn get_current_object(ctx: &mut Ctx, hdc: u32, kind: u32) -> u32 {
    let g = gdi(ctx);
    let Some(d) = g.dc(hdc) else { return 0 };
    match kind {
        1 => d.pen,
        2 => d.brush,
        5 => d.palette,
        6 => d.font,
        7 => d.bitmap,
        _ => 0,
    }
}

fn get_object_a(ctx: &mut Ctx, object: u32, size: u32, out: u32) -> Result<u32, Fault> {
    let obj = gdi(ctx).objects.get(&object).cloned();
    let mem = ctx.mem();
    let Some(obj) = obj else { return Ok(0) };
    let bytes: Vec<u8> = match obj {
        GdiObject::Bitmap(b) => {
            let (stride, bits) = match &b.pixels {
                Pixels::Dib(f) => (f.stride, f.bits),
                Pixels::Host(_) => ((b.width as u32 * u32::from(b.bpp)).div_ceil(16) * 2, 0),
            };
            let mut v = Vec::with_capacity(84);
            for x in [0u32, b.width as u32, b.height as u32, stride] {
                v.extend_from_slice(&x.to_le_bytes());
            }
            v.extend_from_slice(&1u16.to_le_bytes());
            v.extend_from_slice(&b.bpp.to_le_bytes());
            v.extend_from_slice(&bits.to_le_bytes());
            if let (Some(header), Pixels::Dib(f)) = (&b.header, &b.pixels)
                && size >= 84
            {
                let mut h = header.clone();
                h.resize(40, 0);
                v.extend_from_slice(&h);
                for m in f.masks {
                    v.extend_from_slice(&m.to_le_bytes());
                }
                v.extend_from_slice(&[0; 8]);
            }
            v
        }
        GdiObject::Brush(brush, hatch) => {
            let (style, color) = match brush {
                Brush::Solid(c) => (0u32, rgb_to_colorref(c)),
                Brush::Null => (1, 0),
                Brush::Pattern { .. } => (3, 0),
            };
            [style, color, hatch].iter().flat_map(|v| v.to_le_bytes()).collect()
        }
        GdiObject::Pen(p) => [p.style, p.width, 0, p.color].iter().flat_map(|v| v.to_le_bytes()).collect(),
        GdiObject::Font(f) => f.logfont.clone(),
        GdiObject::Palette => 256u16.to_le_bytes().to_vec(),
        GdiObject::Dc(_) => return Ok(0),
    };
    if out == 0 {
        return Ok(bytes.len() as u32);
    }
    let n = (size as usize).min(bytes.len());
    mem.write_bytes(out, &bytes[..n])?;
    Ok(n as u32)
}

fn create_solid_brush(ctx: &mut Ctx, color: u32) -> u32 {
    gdi(ctx).insert(GdiObject::Brush(Brush::Solid(colorref_to_rgb(color)), 0))
}

fn create_pattern_brush(ctx: &mut Ctx, bitmap: u32) -> u32 {
    let mut g = gdi(ctx);
    let Some((w, h)) = (match g.objects.get(&bitmap) {
        Some(GdiObject::Bitmap(b)) => Some((b.width, b.height)),
        _ => None,
    }) else {
        return 0;
    };
    let pixels = g.read_rect(ctx.mem(), &Target::Bitmap(bitmap), Rect::new(0, 0, w, h));
    g.insert(GdiObject::Brush(Brush::Pattern { width: w, height: h, pixels }, 0))
}

fn create_pen(ctx: &mut Ctx, style: u32, width: u32, color: u32) -> u32 {
    gdi(ctx).insert(GdiObject::Pen(Pen { style, width, color }))
}

/// Decodes device-dependent bitmap bits (rows aligned to 16 bits).
fn decode_ddb(bytes: &[u8], width: i32, height: i32, bpp: u16) -> Vec<u32> {
    let row = (width as u32 * u32::from(bpp)).div_ceil(16) * 2;
    let f = DibFormat {
        bits: 0,
        width,
        height,
        bpp,
        stride: row,
        top_down: true,
        palette: vec![0, 0xFF_FFFF],
        masks: if bpp == 16 { [0xF800, 0x07E0, 0x001F] } else { [0xFF_0000, 0xFF00, 0xFF] },
    };
    let mut out = Vec::new();
    for y in 0..height as usize {
        match bytes.get(y * row as usize..(y + 1) * row as usize) {
            Some(r) => dib::decode_row(r, &f, 0, width as usize, &mut out),
            None => out.extend(std::iter::repeat_n(0, width as usize)),
        }
    }
    out
}

fn create_bitmap(ctx: &mut Ctx, width: i32, height: i32, planes: u32, bpp: u32, bits: u32) -> Result<u32, Fault> {
    let bpp = (planes.max(1) * bpp) as u16;
    if width <= 0 || height <= 0 {
        return Ok(DEFAULT_BITMAP);
    }
    let pixels = if bits != 0 && matches!(bpp, 1 | 4 | 8 | 16 | 24 | 32) {
        let row = (width as u32 * u32::from(bpp)).div_ceil(16) * 2;
        let data = ctx.mem().read_bytes(bits, row * height as u32)?;
        decode_ddb(&data, width, height, bpp)
    } else {
        vec![0; (width * height) as usize]
    };
    Ok(new_host_bitmap(&mut gdi(ctx), width, height, bpp, pixels))
}

fn create_compatible_bitmap(ctx: &mut Ctx, hdc: u32, width: i32, height: i32) -> u32 {
    let mut g = gdi(ctx);
    let mono = g.dc(hdc).is_some_and(|d| d.kind == DcKind::Memory && d.bitmap == DEFAULT_BITMAP);
    if width <= 0 || height <= 0 {
        return DEFAULT_BITMAP;
    }
    drop(g);
    let bpp = if mono { 1 } else { user32::user(ctx).mode.bits as u16 };
    g = gdi(ctx);
    new_host_bitmap(&mut g, width, height, bpp, vec![0; (width * height) as usize])
}

const CBM_INIT: u32 = 4;

fn create_di_bitmap(ctx: &mut Ctx, _hdc: u32, header: u32, init: u32, bits: u32, bmi: u32, usage: u32) -> Result<u32, Fault> {
    let size = ctx.mem().read_u32(header)?;
    let (width, height) = if size == 12 {
        (i32::from(ctx.mem().read_u16(header + 4)?), i32::from(ctx.mem().read_u16(header + 6)?))
    } else {
        (ctx.mem().read_u32(header + 4)? as i32, (ctx.mem().read_u32(header + 8)? as i32).abs())
    };
    if width <= 0 || height <= 0 {
        return Ok(0);
    }
    let mut pixels = vec![0; (width * height) as usize];
    if init & CBM_INIT != 0
        && bits != 0
        && let Some(info) = read_info(ctx, bmi, usage)
    {
        let data = ctx.mem().read_bytes(bits, dib::stride(info.width, info.bpp) * info.height as u32)?;
        let decoded = dib::decode_bytes(&info, &data);
        for y in 0..height.min(info.height) {
            let n = width.min(info.width) as usize;
            let (s, d) = ((y * info.width) as usize, (y * width) as usize);
            pixels[d..d + n].copy_from_slice(&decoded[s..s + n]);
        }
    }
    Ok(new_host_bitmap(&mut gdi(ctx), width, height, 32, pixels))
}

fn create_dib_section(ctx: &mut Ctx, _hdc: u32, bmi: u32, usage: u32, out_bits: u32, _section: u32, _offset: u32) -> Result<u32, Fault> {
    let Some(info) = read_info(ctx, bmi, usage) else {
        put_u32(ctx.mem(), out_bits, 0)?;
        return Ok(0);
    };
    let f = info.format(0);
    let size = f.size().max(1);
    let Ok(bits) = ctx.mem().alloc(0, size, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) else {
        put_u32(ctx.mem(), out_bits, 0)?;
        return Ok(ctx.fail(super::kernel32::ERROR_NOT_ENOUGH_MEMORY, 0));
    };
    let header = ctx.mem().read_bytes(bmi, 40)?;
    put_u32(ctx.mem(), out_bits, bits)?;
    let format = info.format(bits);
    Ok(gdi(ctx).insert(GdiObject::Bitmap(Bitmap {
        width: info.width,
        height: info.height,
        bpp: info.bpp,
        pixels: Pixels::Dib(format),
        selected: 0,
        header: Some(header),
    })))
}

#[allow(clippy::too_many_arguments)]
fn get_di_bits(ctx: &mut Ctx, _hdc: u32, hbm: u32, start: u32, lines: u32, bits: u32, bmi: u32, _usage: u32) -> Result<i32, Fault> {
    let (width, height, bpp) = match gdi(ctx).objects.get(&hbm) {
        Some(GdiObject::Bitmap(b)) => (b.width, b.height, b.bpp),
        _ => return Ok(0),
    };
    let mem = ctx.mem();
    if bits == 0 {
        let requested = mem.read_u16(bmi + 14)?;
        let out_bpp = if requested == 0 { bpp.max(8) } else { requested };
        write_u32s(mem, bmi + 4, &[width as u32, height as u32])?;
        mem.write_u16(bmi + 12, 1)?;
        mem.write_u16(bmi + 14, out_bpp)?;
        write_u32s(mem, bmi + 16, &[0, dib::stride(width, out_bpp) * height as u32])?;
        return Ok(height);
    }
    let Some(info) = read_info(ctx, bmi, 0) else { return Ok(0) };
    if !matches!(info.bpp, 16 | 24 | 32) {
        return Ok(0);
    }
    let pixels = gdi(ctx).read_rect(mem, &Target::Bitmap(hbm), Rect::new(0, 0, width, height));
    let f = DibFormat { bits, ..info.format(bits) };
    let mut copied = 0;
    for k in 0..lines.min(height as u32).saturating_sub(start.min(height as u32)) {
        let scan = start + k;
        // Scan lines count from the bottom of a bottom-up DIB.
        let y = if info.top_down { scan as i32 } else { height - 1 - scan as i32 };
        if y < 0 || y >= height {
            break;
        }
        let addr = bits + k * f.stride;
        let mut row = vec![0u8; f.stride as usize];
        let n = width.min(info.width) as usize;
        dib::encode_row(&mut row, &f, 0, &pixels[(y * width) as usize..(y * width) as usize + n]);
        mem.write_bytes(addr, &row)?;
        copied += 1;
    }
    Ok(copied)
}

/// Blits a DIB from guest memory to a DC.
#[allow(clippy::too_many_arguments)]
fn blit_dib(ctx: &Ctx, hdc: u32, dst: Rect, src: Rect, bits: u32, info: &DibInfo, rop: u32) -> Result<bool, Fault> {
    let data = ctx.mem().read_bytes(bits, dib::stride(info.width, info.bpp) * info.height as u32)?;
    let pixels = dib::decode_bytes(info, &data);
    let full = SourceImage { width: info.width, height: info.height, pixels, x: 0, y: 0, w: info.width, h: info.height };
    let mut g = gdi(ctx);
    let Some(d) = g.dc(hdc).cloned() else { return Ok(false) };
    // Crop the source rectangle out of the decoded image.
    let (sx, sy) = (src.left.min(src.right), src.top.min(src.bottom));
    let (sw, sh) = ((src.right - src.left).abs(), (src.bottom - src.top).abs());
    let mut crop = vec![0u32; (sw * sh).max(0) as usize];
    for y in 0..sh {
        for x in 0..sw {
            let (px, py) = (sx + x, sy + y);
            if px >= 0 && py >= 0 && px < full.width && py < full.height {
                crop[(y * sw + x) as usize] = full.pixels[(py * full.width + px) as usize];
            }
        }
    }
    let image = SourceImage { width: sw, height: sh, pixels: crop, x: sx, y: sy, w: src.right - src.left, h: src.bottom - src.top };
    let target = g.target(hdc);
    let brush = g.brush(d.brush);
    g.blit(ctx.mem(), &target, d.clip, device_rect(&d, dst), Some(&image), &brush, rop);
    flush_target(&mut g, &target);
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn set_di_bits_to_device(
    ctx: &mut Ctx,
    hdc: u32,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    src_x: i32,
    src_y: i32,
    _start: u32,
    lines: u32,
    bits: u32,
    bmi: u32,
    usage: u32,
) -> Result<i32, Fault> {
    let Some(info) = read_info(ctx, bmi, usage) else { return Ok(0) };
    // Source y counts from the bottom of a bottom-up DIB.
    let top = if info.top_down { src_y } else { info.height - src_y - height as i32 };
    let dst = Rect::new(x, y, x + width as i32, y + height as i32);
    let src = Rect::new(src_x, top, src_x + width as i32, top + height as i32);
    blit_dib(ctx, hdc, dst, src, bits, &info, 0x00CC_0020)?;
    Ok(lines as i32)
}

#[allow(clippy::too_many_arguments)]
fn stretch_di_bits(
    ctx: &mut Ctx,
    hdc: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    src_x: i32,
    src_y: i32,
    src_w: i32,
    src_h: i32,
    bits: u32,
    bmi: u32,
    usage: u32,
    rop: u32,
) -> Result<i32, Fault> {
    let Some(info) = read_info(ctx, bmi, usage) else { return Ok(0) };
    let top = if info.top_down { src_y } else { info.height - src_y - src_h };
    let dst = Rect::new(x, y, x + w, y + h);
    let src = Rect::new(src_x, top, src_x + src_w, top + src_h);
    blit_dib(ctx, hdc, dst, src, bits, &info, rop)?;
    Ok(h.abs())
}

/// `BitBlt`/`StretchBlt` core.
#[allow(clippy::too_many_arguments)]
fn stretch(ctx: &Ctx, hdc: u32, dst: Rect, src_dc: u32, src: Rect, rop: u32) -> bool {
    let mut g = gdi(ctx);
    let Some(d) = g.dc(hdc).cloned() else { return false };
    let code = (rop >> 16) as u8;
    let needs_source = (code >> 2) & 0x33 != code & 0x33;
    let image = if needs_source {
        let Some(s) = g.dc(src_dc).cloned() else { return false };
        let src_target = g.target(src_dc);
        Some(g.read_source(ctx.mem(), &src_target, device_rect(&s, src)))
    } else {
        None
    };
    let target = g.target(hdc);
    let brush = g.brush(d.brush);
    g.blit(ctx.mem(), &target, d.clip, device_rect(&d, dst), image.as_ref(), &brush, rop);
    flush_target(&mut g, &target);
    true
}

#[allow(clippy::too_many_arguments)]
fn bit_blt(ctx: &mut Ctx, hdc: u32, x: i32, y: i32, w: i32, h: i32, src: u32, sx: i32, sy: i32, rop: u32) -> bool {
    stretch(ctx, hdc, Rect::new(x, y, x + w, y + h), src, Rect::new(sx, sy, sx + w, sy + h), rop)
}

#[allow(clippy::too_many_arguments)]
fn stretch_blt(
    ctx: &mut Ctx,
    hdc: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    src: u32,
    sx: i32,
    sy: i32,
    sw: i32,
    sh: i32,
    rop: u32,
) -> bool {
    stretch(ctx, hdc, Rect::new(x, y, x + w, y + h), src, Rect::new(sx, sy, sx + sw, sy + sh), rop)
}

fn pat_blt(ctx: &mut Ctx, hdc: u32, x: i32, y: i32, w: i32, h: i32, rop: u32) -> bool {
    stretch(ctx, hdc, Rect::new(x, y, x + w, y + h), 0, Rect::default(), rop)
}

fn set_pixel(ctx: &mut Ctx, hdc: u32, x: i32, y: i32, color: u32) -> u32 {
    let mut g = gdi(ctx);
    let Some(d) = g.dc(hdc).cloned() else { return u32::MAX };
    let target = g.target(hdc);
    g.set_pixel(ctx.mem(), &target, d.clip, x + d.origin.0, y + d.origin.1, colorref_to_rgb(color));
    color & 0xFF_FFFF
}

fn get_pixel(ctx: &mut Ctx, hdc: u32, x: i32, y: i32) -> u32 {
    let g = gdi(ctx);
    let Some(d) = g.dc(hdc).cloned() else { return u32::MAX };
    let target = g.target(hdc);
    let (w, h) = g.target_size(&target);
    let (dx, dy) = (x + d.origin.0, y + d.origin.1);
    if !Rect::new(0, 0, w, h).contains(dx, dy) {
        return u32::MAX;
    }
    rgb_to_colorref(g.read_rect(ctx.mem(), &target, Rect::new(dx, dy, dx + 1, dy + 1))[0])
}

fn move_to_ex(ctx: &mut Ctx, hdc: u32, x: i32, y: i32, old: u32) -> Result<bool, Fault> {
    let prev = {
        let mut g = gdi(ctx);
        let Some(d) = g.dc_mut(hdc) else { return Ok(false) };
        std::mem::replace(&mut d.pos, (x, y))
    };
    if old != 0 {
        write_u32s(ctx.mem(), old, &[prev.0 as u32, prev.1 as u32])?;
    }
    Ok(true)
}

fn pen_color(g: &GdiState, d: &Dc) -> Option<u32> {
    match g.objects.get(&d.pen) {
        Some(GdiObject::Pen(p)) if p.style != 5 => Some(colorref_to_rgb(p.color)),
        _ => None,
    }
}

fn line_to(ctx: &mut Ctx, hdc: u32, x: i32, y: i32) -> bool {
    let mut g = gdi(ctx);
    let Some(d) = g.dc(hdc).cloned() else { return false };
    if let Some(color) = pen_color(&g, &d) {
        let target = g.target(hdc);
        let (ox, oy) = d.origin;
        g.line(ctx.mem(), &target, d.clip, (d.pos.0 + ox, d.pos.1 + oy), (x + ox, y + oy), color);
    }
    g.dc_mut(hdc).unwrap().pos = (x, y);
    true
}

fn rectangle(ctx: &mut Ctx, hdc: u32, left: i32, top: i32, right: i32, bottom: i32) -> bool {
    let mut g = gdi(ctx);
    let Some(d) = g.dc(hdc).cloned() else { return false };
    let target = g.target(hdc);
    let brush = g.brush(d.brush);
    let pen = pen_color(&g, &d);
    let inner = if pen.is_some() { Rect::new(left + 1, top + 1, right - 1, bottom - 1) } else { Rect::new(left, top, right, bottom) };
    g.blit(ctx.mem(), &target, d.clip, device_rect(&d, inner), None, &brush, 0x00F0_0021);
    if let Some(color) = pen {
        let pen_brush = Brush::Solid(color);
        for edge in [
            Rect::new(left, top, right, top + 1),
            Rect::new(left, bottom - 1, right, bottom),
            Rect::new(left, top, left + 1, bottom),
            Rect::new(right - 1, top, right, bottom),
        ] {
            g.blit(ctx.mem(), &target, d.clip, device_rect(&d, edge), None, &pen_brush, 0x00F0_0021);
        }
    }
    true
}

fn dc_field(ctx: &Ctx, hdc: u32, value: u32, field: fn(&mut Dc) -> &mut u32, invalid: u32) -> u32 {
    let mut g = gdi(ctx);
    match g.dc_mut(hdc) {
        Some(d) => std::mem::replace(field(d), value),
        None => invalid,
    }
}

fn set_bk_color(ctx: &mut Ctx, hdc: u32, color: u32) -> u32 {
    dc_field(ctx, hdc, color, |d| &mut d.bk_color, u32::MAX)
}

fn get_bk_color(ctx: &mut Ctx, hdc: u32) -> u32 {
    gdi(ctx).dc(hdc).map_or(u32::MAX, |d| d.bk_color)
}

fn set_bk_mode(ctx: &mut Ctx, hdc: u32, mode: u32) -> u32 {
    dc_field(ctx, hdc, mode, |d| &mut d.bk_mode, 0)
}

fn set_text_color(ctx: &mut Ctx, hdc: u32, color: u32) -> u32 {
    dc_field(ctx, hdc, color, |d| &mut d.text_color, u32::MAX)
}

fn get_text_color(ctx: &mut Ctx, hdc: u32) -> u32 {
    gdi(ctx).dc(hdc).map_or(u32::MAX, |d| d.text_color)
}

fn set_text_align(ctx: &mut Ctx, hdc: u32, align: u32) -> u32 {
    dc_field(ctx, hdc, align, |d| &mut d.text_align, u32::MAX)
}

fn set_stretch_blt_mode(ctx: &mut Ctx, hdc: u32, mode: u32) -> u32 {
    dc_field(ctx, hdc, mode, |d| &mut d.stretch_mode, 0)
}

fn set_rop2(ctx: &mut Ctx, hdc: u32, rop: u32) -> u32 {
    dc_field(ctx, hdc, rop, |d| &mut d.rop2, 0)
}

fn get_device_caps(ctx: &mut Ctx, _hdc: u32, index: u32) -> i32 {
    let mode = user32::user(ctx).mode;
    let (w, h) = (mode.width as i32, mode.height as i32);
    match index {
        0 => 0x4000,
        2 => 1,
        4 => w * 254 / 960,
        6 => h * 254 / 960,
        8 | 118 => w,
        10 | 117 => h,
        12 => mode.bits as i32,
        14 => 1,
        16 | 18 | 24 => -1,
        20 => 1,
        22 => 0,
        26 => 0,
        28 => 0,
        30 => 0xFE,
        32 => 0xFF,
        34 => 0x7807,
        36 => 1,
        38 => 0x0001 | 0x0008 | 0x0080 | 0x0200 | 0x0800 | 0x2000 | 0x8000,
        40 | 42 => 36,
        44 => 51,
        88 | 90 => 96,
        104 => 0,
        106 => 20,
        108 => 24,
        116 => mode.refresh as i32,
        119 => 0,
        _ => 0,
    }
}

/// The display's gamma ramp as `SetDeviceGammaRamp` left it (red, green
/// and blue, 256 entries each), or `None` while it is the identity.
pub fn display_gamma_ramp() -> Option<Vec<u16>> {
    let r = host::surface::gamma_ramp();
    if r.is_identity() {
        return None;
    }
    Some(r.red.iter().chain(&r.green).chain(&r.blue).copied().collect())
}

fn get_device_gamma_ramp(ctx: &mut Ctx, _hdc: u32, ramp: u32) -> Result<bool, Fault> {
    let r = host::surface::gamma_ramp();
    let bytes: Vec<u8> = r.red.iter().chain(&r.green).chain(&r.blue).flat_map(|v| v.to_le_bytes()).collect();
    ctx.mem().write_bytes(ramp, &bytes)?;
    Ok(true)
}

fn set_device_gamma_ramp(ctx: &mut Ctx, _hdc: u32, ramp: u32) -> Result<bool, Fault> {
    let bytes = ctx.mem().read_bytes(ramp, 3 * 512)?;
    let channel = |k: usize| -> [u16; 256] { std::array::from_fn(|i| u16::from_le_bytes([bytes[k * 512 + 2 * i], bytes[k * 512 + 2 * i + 1]])) };
    host::surface::set_gamma_ramp(host::surface::GammaRamp { red: channel(0), green: channel(1), blue: channel(2) });
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn create_font_a(
    ctx: &mut Ctx,
    height: i32,
    width: i32,
    escapement: i32,
    orientation: i32,
    weight: u32,
    italic: u32,
    underline: u32,
    strike: u32,
    charset: u32,
    out_precision: u32,
    clip_precision: u32,
    quality: u32,
    pitch: u32,
    face: u32,
) -> Result<u32, Fault> {
    let mut f = vec![0u8; 60];
    for (i, v) in [height as u32, width as u32, escapement as u32, orientation as u32, weight].iter().enumerate() {
        f[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
    }
    for (i, v) in [italic, underline, strike, charset, out_precision, clip_precision, quality, pitch].iter().enumerate() {
        f[20 + i] = *v as u8;
    }
    if face != 0 {
        let name = ctx.mem().read_cstr_max(face, 31)?;
        f[28..28 + name.len()].copy_from_slice(&name);
    }
    Ok(gdi(ctx).insert(GdiObject::Font(Font { logfont: f })))
}

fn create_font_indirect_a(ctx: &mut Ctx, lf: u32) -> Result<u32, Fault> {
    let bytes = ctx.mem().read_bytes(lf, 60)?;
    Ok(gdi(ctx).insert(GdiObject::Font(Font { logfont: bytes })))
}

fn get_text_extent_point32_a(ctx: &mut Ctx, hdc: u32, text: u32, count: i32, size: u32) -> Result<bool, Fault> {
    let s = super::text::ansi_to_string(&ctx.mem().read_bytes(text, count.max(0) as u32)?);
    let (w, h) = text_extent(ctx, hdc, &s);
    write_u32s(ctx.mem(), size, &[w as u32, h as u32])?;
    Ok(true)
}

fn get_text_metrics_a(ctx: &mut Ctx, hdc: u32, out: u32) -> Result<bool, Fault> {
    let font = {
        let g = gdi(ctx);
        let Some(d) = g.dc(hdc) else { return Ok(false) };
        g.font(d.font)
    };
    let h = font.height();
    let (avg, max) = font.widths();
    let ascent = h * 4 / 5;
    let weight = u32::from_le_bytes(font.logfont[16..20].try_into().unwrap());
    let mem = ctx.mem();
    mem.fill(out, 56, 0)?;
    write_u32s(mem, out, &[h as u32, ascent as u32, (h - ascent) as u32, 0, 0, avg as u32, max as u32, weight.max(400), 0, 96, 96])?;
    mem.write_bytes(out + 44, &[0x20, 0xFF, 0x1F, 0x20, font.logfont[20], font.logfont[21], font.logfont[22], font.logfont[27] | 0x06, font.logfont[23]])?;
    Ok(true)
}

fn text_out_a(ctx: &mut Ctx, hdc: u32, x: i32, y: i32, text: u32, count: i32) -> Result<bool, Fault> {
    let s = super::text::ansi_to_string(&ctx.mem().read_bytes(text, count.max(0) as u32)?);
    text_out(ctx, hdc, x, y, &s);
    Ok(true)
}

const ETO_OPAQUE: u32 = 0x0002;

#[allow(clippy::too_many_arguments)]
fn ext_text_out_a(ctx: &mut Ctx, hdc: u32, x: i32, y: i32, options: u32, rect: u32, text: u32, count: u32, _dx: u32) -> Result<bool, Fault> {
    if options & ETO_OPAQUE != 0 && rect != 0 {
        let r = Rect::read(ctx.mem(), rect)?;
        let bk = gdi(ctx).dc(hdc).map_or(0xFF_FFFF, |d| d.bk_color);
        let brush = gdi(ctx).insert(GdiObject::Brush(Brush::Solid(colorref_to_rgb(bk)), 0));
        fill_rect(ctx, hdc, r, brush);
        gdi(ctx).objects.remove(&brush);
    }
    if text != 0 && count > 0 {
        let s = super::text::ansi_to_string(&ctx.mem().read_bytes(text, count)?);
        text_out(ctx, hdc, x, y, &s);
    }
    Ok(true)
}

fn gdi_flush(ctx: &mut Ctx) -> bool {
    let mut g = gdi(ctx);
    let tops: Vec<u32> = g.surfaces.keys().copied().collect();
    for top in tops {
        g.present(top);
    }
    true
}

fn select_palette(ctx: &mut Ctx, hdc: u32, palette: u32, _background: bool) -> u32 {
    dc_field(ctx, hdc, palette, |d| &mut d.palette, 0)
}

fn realize_palette(_ctx: &mut Ctx, _hdc: u32) -> u32 {
    0
}

#[cfg(test)]
mod tests;
