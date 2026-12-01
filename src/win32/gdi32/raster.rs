//! Raster operations on bitmaps and window surfaces: block transfers with
//! any ternary raster operation, stretching, lines and pixels.

use super::dib::{read_dib, write_dib};
use super::{Brush, GdiObject, GdiState, Target};
use crate::mem::GuestMemory;
use crate::win32::user32::Rect;

/// Applies the ternary raster operation `code` (the index byte of a
/// ROP3) bitwise to pattern, source and destination.
pub fn rop3(code: u8, p: u32, s: u32, d: u32) -> u32 {
    match code {
        0xCC => s,
        0xF0 => p,
        0xAA => d,
        0x00 => 0,
        0xFF => 0xFF_FFFF,
        _ => {
            let mut r = 0;
            for i in 0..8 {
                if code & (1 << i) != 0 {
                    let pp = if i & 4 != 0 { p } else { !p };
                    let ss = if i & 2 != 0 { s } else { !s };
                    let dd = if i & 1 != 0 { d } else { !d };
                    r |= pp & ss & dd;
                }
            }
            r & 0xFF_FFFF
        }
    }
}

fn uses_dest(code: u8) -> bool {
    (code >> 1) & 0x55 != code & 0x55
}

fn uses_source(code: u8) -> bool {
    (code >> 2) & 0x33 != code & 0x33
}

fn uses_pattern(code: u8) -> bool {
    (code >> 4) & 0x0F != code & 0x0F
}

/// A source image already read into host memory.
pub struct SourceImage {
    pub width: i32,
    pub height: i32,
    pub pixels: Vec<u32>,
    /// Source rectangle (may be mirrored by a negative size).
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl GdiState {
    pub fn target_size(&self, target: &Target) -> (i32, i32) {
        match target {
            Target::Bitmap(h) => match self.objects.get(h) {
                Some(GdiObject::Bitmap(b)) => (b.width, b.height),
                _ => (0, 0),
            },
            Target::Surface(top) => self.surfaces.get(top).map_or((0, 0), |s| (s.width, s.height)),
            Target::None => (0, 0),
        }
    }

    /// Reads a rectangle already clipped to the target.
    pub fn read_rect(&self, mem: &GuestMemory, target: &Target, r: Rect) -> Vec<u32> {
        let (w, h) = (r.width().max(0), r.height().max(0));
        let empty = || vec![0; (w * h) as usize];
        match target {
            Target::Bitmap(handle) => match self.objects.get(handle) {
                Some(GdiObject::Bitmap(b)) => match &b.pixels {
                    super::dib::Pixels::Host(px) => {
                        let mut out = Vec::with_capacity((w * h) as usize);
                        for y in r.top..r.bottom {
                            let start = (y * b.width + r.left) as usize;
                            out.extend_from_slice(&px[start..start + w as usize]);
                        }
                        out
                    }
                    super::dib::Pixels::Dib(f) => read_dib(mem, f, r.left, r.top, w, h).unwrap_or_else(|_| empty()),
                },
                _ => empty(),
            },
            Target::Surface(top) => match self.surfaces.get(top) {
                Some(s) => {
                    let mut out = Vec::with_capacity((w * h) as usize);
                    for y in r.top..r.bottom {
                        let start = (y * s.width + r.left) as usize;
                        out.extend_from_slice(&s.pixels[start..start + w as usize]);
                    }
                    out
                }
                None => empty(),
            },
            Target::None => empty(),
        }
    }

    /// Writes a rectangle already clipped to the target.
    pub fn write_rect(&mut self, mem: &GuestMemory, target: &Target, r: Rect, pixels: &[u32]) {
        let w = r.width().max(0);
        match target {
            Target::Bitmap(handle) => {
                if let Some(GdiObject::Bitmap(b)) = self.objects.get_mut(handle) {
                    match &mut b.pixels {
                        super::dib::Pixels::Host(px) => {
                            for (k, y) in (r.top..r.bottom).enumerate() {
                                let start = (y * b.width + r.left) as usize;
                                px[start..start + w as usize].copy_from_slice(&pixels[k * w as usize..(k + 1) * w as usize]);
                            }
                        }
                        super::dib::Pixels::Dib(f) => {
                            let _ = write_dib(mem, f, r.left, r.top, w, r.height(), pixels);
                        }
                    }
                }
            }
            Target::Surface(top) => {
                if let Some(s) = self.surfaces.get_mut(top) {
                    for (k, y) in (r.top..r.bottom).enumerate() {
                        let start = (y * s.width + r.left) as usize;
                        s.pixels[start..start + w as usize].copy_from_slice(&pixels[k * w as usize..(k + 1) * w as usize]);
                    }
                    s.dirty = true;
                }
            }
            Target::None => {}
        }
    }

    /// Reads `r` (device coordinates, unclipped) of a target, padding
    /// what lies outside with black.
    pub fn read_source(&self, mem: &GuestMemory, target: &Target, r: Rect) -> SourceImage {
        let (tw, th) = self.target_size(target);
        let x0 = r.left.min(r.right);
        let y0 = r.top.min(r.bottom);
        let (w, h) = ((r.right - r.left).abs(), (r.bottom - r.top).abs());
        let bounds = Rect::new(x0, y0, x0 + w, y0 + h);
        let inside = bounds.intersect(&Rect::new(0, 0, tw, th));
        let mut pixels = vec![0u32; (w * h).max(0) as usize];
        if !inside.is_empty() {
            let part = self.read_rect(mem, target, inside);
            let iw = inside.width();
            for (k, y) in (inside.top..inside.bottom).enumerate() {
                let dst = ((y - y0) * w + (inside.left - x0)) as usize;
                pixels[dst..dst + iw as usize].copy_from_slice(&part[k * iw as usize..(k + 1) * iw as usize]);
            }
        }
        SourceImage { width: w, height: h, pixels, x: x0, y: y0, w: r.right - r.left, h: r.bottom - r.top }
    }

    /// Pattern colour at a device position for a brush.
    fn pattern_at(brush: &Brush, x: i32, y: i32) -> Option<u32> {
        match brush {
            Brush::Solid(c) => Some(*c),
            Brush::Null => None,
            Brush::Pattern { width, height, pixels } => {
                let (w, h) = (*width.max(&1), *height.max(&1));
                Some(pixels[((y.rem_euclid(h)) * w + x.rem_euclid(w)) as usize])
            }
        }
    }

    /// Block transfer to `dst` (device coordinates of `target`, clipped
    /// by `clip`) from an optional source image, with brush `brush`.
    pub fn blit(
        &mut self,
        mem: &GuestMemory,
        target: &Target,
        clip: Option<Rect>,
        dst: Rect,
        src: Option<&SourceImage>,
        brush: &Brush,
        rop: u32,
    ) {
        let code = (rop >> 16) as u8;
        let (tw, th) = self.target_size(target);
        let mut area = Rect::new(dst.left.min(dst.right), dst.top.min(dst.bottom), dst.left.max(dst.right), dst.top.max(dst.bottom))
            .intersect(&Rect::new(0, 0, tw, th));
        if let Some(c) = clip {
            area = area.intersect(&c);
        }
        if area.is_empty() {
            return;
        }
        if uses_pattern(code) && matches!(brush, Brush::Null) && code != 0xAA {
            return;
        }
        let (dw, dh) = (dst.right - dst.left, dst.bottom - dst.top);
        let dest = if uses_dest(code) { self.read_rect(mem, target, area) } else { Vec::new() };
        let mut out = Vec::with_capacity((area.width() * area.height()) as usize);
        let need_src = uses_source(code);
        for y in area.top..area.bottom {
            for x in area.left..area.right {
                let s = match (need_src, src) {
                    (true, Some(img)) => {
                        // Map the destination pixel centre into the source.
                        let fx = (f64::from(x - dst.left.min(dst.right)) + 0.5) / f64::from(dw.abs().max(1));
                        let fy = (f64::from(y - dst.top.min(dst.bottom)) + 0.5) / f64::from(dh.abs().max(1));
                        let fx = if (dw < 0) != (img.w < 0) { 1.0 - fx } else { fx };
                        let fy = if (dh < 0) != (img.h < 0) { 1.0 - fy } else { fy };
                        let sx = ((fx * f64::from(img.width)) as i32).clamp(0, img.width - 1);
                        let sy = ((fy * f64::from(img.height)) as i32).clamp(0, img.height - 1);
                        if img.width > 0 && img.height > 0 { img.pixels[(sy * img.width + sx) as usize] } else { 0 }
                    }
                    _ => 0,
                };
                let p = Self::pattern_at(brush, x, y).unwrap_or(0);
                let d = if dest.is_empty() { 0 } else { dest[((y - area.top) * area.width() + (x - area.left)) as usize] };
                out.push(rop3(code, p, s, d));
            }
        }
        self.write_rect(mem, target, area, &out);
    }

    /// Sets one device pixel if it lies inside the clip.
    pub fn set_pixel(&mut self, mem: &GuestMemory, target: &Target, clip: Option<Rect>, x: i32, y: i32, color: u32) {
        let (tw, th) = self.target_size(target);
        let inside = Rect::new(0, 0, tw, th).contains(x, y) && clip.is_none_or(|c| c.contains(x, y));
        if inside {
            self.write_rect(mem, target, Rect::new(x, y, x + 1, y + 1), &[color]);
        }
    }

    /// Draws a one-pixel line from `a` to `b`, excluding `b`.
    pub fn line(&mut self, mem: &GuestMemory, target: &Target, clip: Option<Rect>, a: (i32, i32), b: (i32, i32), color: u32) {
        let (mut x, mut y) = a;
        let dx = (b.0 - a.0).abs();
        let dy = -(b.1 - a.1).abs();
        let sx = if a.0 < b.0 { 1 } else { -1 };
        let sy = if a.1 < b.1 { 1 } else { -1 };
        let mut err = dx + dy;
        while (x, y) != b {
            self.set_pixel(mem, target, clip, x, y, color);
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rop3_matches_the_named_operations() {
        let (p, s, d) = (0xF0F0F0, 0xCCCCCC, 0xAAAAAA);
        assert_eq!(rop3(0xCC, p, s, d), s);
        assert_eq!(rop3(0xEE, p, s, d), s | d); // SRCPAINT
        assert_eq!(rop3(0x88, p, s, d), s & d); // SRCAND
        assert_eq!(rop3(0x66, p, s, d), s ^ d); // SRCINVERT
        assert_eq!(rop3(0x33, p, s, d), !s & 0xFF_FFFF); // NOTSRCCOPY
        assert_eq!(rop3(0x5A, p, s, d), p ^ d); // PATINVERT
        assert_eq!(rop3(0x55, p, s, d), !d & 0xFF_FFFF); // DSTINVERT
        assert_eq!(rop3(0xB8, p, s, d), (p & !s) | (d & s));
        assert!(uses_source(0xCC) && !uses_source(0xF0));
        assert!(uses_dest(0x66) && !uses_dest(0xCC));
        assert!(uses_pattern(0xF0) && !uses_pattern(0x66));
    }
}
