//! Direct3D 8 surface formats: memory layout of their locked
//! representation and conversion to and from the formats the Metal
//! textures actually use.
//!
//! Every uncompressed colour format is stored on the GPU as BGRA8 (the
//! byte order of `A8R8G8B8`), converted when a lock is released and back
//! when a render target is read. DXT1/3/5 map directly to BC1/2/3. Signed
//! bump-map formats are stored as RGBA8 snorm with U in red and V in
//! green. Every depth format becomes a 32-bit float depth with 8-bit
//! stencil.

use super::types::fmt;

/// How the GPU stores a D3D format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Storage {
    /// BGRA8 unorm, converted from `bits` per pixel.
    Bgra8,
    /// RGBA8 snorm (U, V, L/W, Q).
    Signed,
    /// BC1/BC2/BC3; `block_bytes` per 4x4 block.
    Block,
    Depth,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatInfo {
    pub format: u32,
    pub storage: Storage,
    /// Bits per pixel of the locked layout (0 for block formats).
    pub bits: u32,
    /// Bytes per 4x4 block for block formats.
    pub block_bytes: u32,
}

impl FormatInfo {
    pub fn of(format: u32) -> Option<FormatInfo> {
        let (storage, bits, block_bytes) = match format {
            fmt::A8R8G8B8 | fmt::X8R8G8B8 => (Storage::Bgra8, 32, 0),
            fmt::R8G8B8 => (Storage::Bgra8, 24, 0),
            fmt::R5G6B5 | fmt::X1R5G5B5 | fmt::A1R5G5B5 | fmt::A4R4G4B4 | fmt::X4R4G4B4 | fmt::A8R3G3B2 => {
                (Storage::Bgra8, 16, 0)
            }
            fmt::R3G3B2 | fmt::A8 | fmt::L8 | fmt::A4L4 => (Storage::Bgra8, 8, 0),
            fmt::A8L8 => (Storage::Bgra8, 16, 0),
            fmt::A2B10G10R10 | fmt::G16R16 => (Storage::Bgra8, 32, 0),
            fmt::V8U8 | fmt::L6V5U5 => (Storage::Signed, 16, 0),
            fmt::X8L8V8U8 | fmt::Q8W8V8U8 | fmt::V16U16 => (Storage::Signed, 32, 0),
            fmt::DXT1 => (Storage::Block, 0, 8),
            fmt::DXT2 | fmt::DXT3 | fmt::DXT4 | fmt::DXT5 => (Storage::Block, 0, 16),
            fmt::D16 | fmt::D16_LOCKABLE | fmt::D15S1 => (Storage::Depth, 16, 0),
            fmt::D24S8 | fmt::D24X8 | fmt::D24X4S4 | fmt::D32 => (Storage::Depth, 32, 0),
            _ => return None,
        };
        Some(FormatInfo { format, storage, bits, block_bytes })
    }

    pub fn is_block(&self) -> bool {
        self.storage == Storage::Block
    }

    pub fn is_depth(&self) -> bool {
        self.storage == Storage::Depth
    }

    /// Bytes per row of the locked layout for a level `width` pixels wide.
    pub fn pitch(&self, width: u32) -> u32 {
        if self.is_block() { width.div_ceil(4).max(1) * self.block_bytes } else { (width * self.bits).div_ceil(8) }
    }

    /// Rows of the locked layout (block rows for block formats).
    pub fn rows(&self, height: u32) -> u32 {
        if self.is_block() { height.div_ceil(4).max(1) } else { height }
    }

    pub fn level_size(&self, width: u32, height: u32) -> u32 {
        self.pitch(width) * self.rows(height)
    }

    /// Byte offset of pixel (`x`, `y`) in a level with the given pitch.
    pub fn offset(&self, pitch: u32, x: u32, y: u32) -> u32 {
        if self.is_block() { (y / 4) * pitch + (x / 4) * self.block_bytes } else { y * pitch + x * self.bits / 8 }
    }

}

fn expand(v: u32, bits: u32) -> u32 {
    match bits {
        0 => 0,
        1 => v * 255,
        _ => (v << (8 - bits)) | (v >> (2 * bits - 8).min(bits)),
    }
}

fn expand_exact(v: u32, bits: u32) -> u32 {
    (v * 255 + ((1 << bits) - 1) / 2) / ((1 << bits) - 1)
}

/// Reads one pixel of `format` and returns it as 0xAARRGGBB (unsigned
/// formats) or as four signed bytes U, V, W, Q packed little-endian
/// (signed formats).
pub fn decode_pixel(format: u32, p: &[u8]) -> u32 {
    let u16le = || u32::from(u16::from_le_bytes([p[0], p[1]]));
    let u32le = || u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
    let argb = |a: u32, r: u32, g: u32, b: u32| (a << 24) | (r << 16) | (g << 8) | b;
    match format {
        fmt::A8R8G8B8 => u32le(),
        fmt::X8R8G8B8 => u32le() | 0xff00_0000,
        fmt::R8G8B8 => argb(255, u32::from(p[2]), u32::from(p[1]), u32::from(p[0])),
        fmt::R5G6B5 => {
            let v = u16le();
            argb(255, expand_exact((v >> 11) & 31, 5), expand_exact((v >> 5) & 63, 6), expand_exact(v & 31, 5))
        }
        fmt::X1R5G5B5 | fmt::A1R5G5B5 => {
            let v = u16le();
            let a = if format == fmt::X1R5G5B5 || v & 0x8000 != 0 { 255 } else { 0 };
            argb(a, expand_exact((v >> 10) & 31, 5), expand_exact((v >> 5) & 31, 5), expand_exact(v & 31, 5))
        }
        fmt::A4R4G4B4 | fmt::X4R4G4B4 => {
            let v = u16le();
            let a = if format == fmt::X4R4G4B4 { 255 } else { ((v >> 12) & 15) * 17 };
            argb(a, ((v >> 8) & 15) * 17, ((v >> 4) & 15) * 17, (v & 15) * 17)
        }
        fmt::R3G3B2 | fmt::A8R3G3B2 => {
            let v = if format == fmt::R3G3B2 { u32::from(p[0]) } else { u16le() };
            let a = if format == fmt::R3G3B2 { 255 } else { v >> 8 };
            argb(a, expand_exact((v >> 5) & 7, 3), expand_exact((v >> 2) & 7, 3), expand_exact(v & 3, 2))
        }
        fmt::A8 => u32::from(p[0]) << 24,
        fmt::L8 => {
            let l = u32::from(p[0]);
            argb(255, l, l, l)
        }
        fmt::A8L8 => {
            let l = u32::from(p[0]);
            argb(u32::from(p[1]), l, l, l)
        }
        fmt::A4L4 => {
            let l = u32::from(p[0] & 15) * 17;
            argb(u32::from(p[0] >> 4) * 17, l, l, l)
        }
        fmt::A2B10G10R10 => {
            let v = u32le();
            argb(expand(v >> 30, 2), (v & 1023) >> 2, ((v >> 10) & 1023) >> 2, ((v >> 20) & 1023) >> 2)
        }
        fmt::G16R16 => {
            let v = u32le();
            argb(255, (v & 0xffff) >> 8, v >> 24, 255)
        }
        // Signed formats: bytes U, V, W/L, Q.
        fmt::V8U8 => u32::from(p[0]) | u32::from(p[1]) << 8 | 0x7f7f_0000,
        fmt::L6V5U5 => {
            let v = u16le();
            let sext5 = |x: u32| ((((x & 31) << 27) as i32) >> 24) as u8 as u32;
            let l = expand_exact(v >> 10, 6) >> 1;
            sext5(v) | sext5(v >> 5) << 8 | l << 16 | 0x7f << 24
        }
        fmt::X8L8V8U8 => u32::from(p[0]) | u32::from(p[1]) << 8 | u32::from(p[2] >> 1) << 16 | 0x7f << 24,
        fmt::Q8W8V8U8 => u32le(),
        fmt::V16U16 => u32::from(p[1]) | u32::from(p[3]) << 8 | 0x7f7f_0000,
        _ => 0xffff_00ff,
    }
}

/// Packs 0xAARRGGBB into one pixel of `format` (for render-target reads).
pub fn encode_pixel(format: u32, argb: u32, out: &mut [u8]) {
    let a = argb >> 24;
    let r = (argb >> 16) & 0xff;
    let g = (argb >> 8) & 0xff;
    let b = argb & 0xff;
    let q = |v: u32, bits: u32| (v * ((1 << bits) - 1) + 127) / 255;
    match format {
        fmt::A8R8G8B8 | fmt::X8R8G8B8 => out[..4].copy_from_slice(&argb.to_le_bytes()),
        fmt::R8G8B8 => out[..3].copy_from_slice(&[b as u8, g as u8, r as u8]),
        fmt::R5G6B5 => out[..2].copy_from_slice(&((q(r, 5) << 11 | q(g, 6) << 5 | q(b, 5)) as u16).to_le_bytes()),
        fmt::X1R5G5B5 | fmt::A1R5G5B5 => {
            let v = u32::from(a >= 128) << 15 | q(r, 5) << 10 | q(g, 5) << 5 | q(b, 5);
            out[..2].copy_from_slice(&(v as u16).to_le_bytes())
        }
        fmt::A4R4G4B4 | fmt::X4R4G4B4 => {
            let v = q(a, 4) << 12 | q(r, 4) << 8 | q(g, 4) << 4 | q(b, 4);
            out[..2].copy_from_slice(&(v as u16).to_le_bytes())
        }
        fmt::A8 => out[0] = a as u8,
        fmt::L8 => out[0] = r as u8,
        fmt::A8L8 => out[..2].copy_from_slice(&[r as u8, a as u8]),
        _ => {
            let bytes = FormatInfo::of(format).map_or(4, |f| (f.bits / 8).max(1)) as usize;
            for v in out.iter_mut().take(bytes) {
                *v = 0;
            }
        }
    }
}

/// Converts `rows` rows of `width` pixels from the locked layout into the
/// GPU layout (4 bytes per pixel, rows `width * 4` bytes apart).
pub fn to_gpu_rows(info: &FormatInfo, src: &[u8], src_pitch: usize, width: usize, rows: usize, dst: &mut Vec<u8>) {
    dst.clear();
    let bpp = (info.bits / 8) as usize;
    if info.format == fmt::A8R8G8B8 || info.format == fmt::Q8W8V8U8 {
        for y in 0..rows {
            dst.extend_from_slice(&src[y * src_pitch..y * src_pitch + width * 4]);
        }
        return;
    }
    dst.reserve(width * rows * 4);
    for y in 0..rows {
        let row = &src[y * src_pitch..];
        for x in 0..width {
            dst.extend_from_slice(&decode_pixel(info.format, &row[x * bpp..x * bpp + bpp]).to_le_bytes());
        }
    }
}

/// Converts GPU rows (BGRA8) into the locked layout.
pub fn from_gpu_rows(info: &FormatInfo, src: &[u8], width: usize, rows: usize, dst: &mut [u8], dst_pitch: usize) {
    let bpp = (info.bits / 8) as usize;
    for y in 0..rows {
        for x in 0..width {
            let o = (y * width + x) * 4;
            let argb = u32::from_le_bytes([src[o], src[o + 1], src[o + 2], src[o + 3]]);
            encode_pixel(info.format, argb, &mut dst[y * dst_pitch + x * bpp..y * dst_pitch + x * bpp + bpp]);
        }
    }
}

/// Formats the device accepts for textures.
pub const TEXTURE_FORMATS: &[u32] = &[
    fmt::A8R8G8B8,
    fmt::X8R8G8B8,
    fmt::R5G6B5,
    fmt::X1R5G5B5,
    fmt::A1R5G5B5,
    fmt::A4R4G4B4,
    fmt::A8,
    fmt::L8,
    fmt::A8L8,
    fmt::V8U8,
    fmt::L6V5U5,
    fmt::X8L8V8U8,
    fmt::Q8W8V8U8,
    fmt::DXT1,
    fmt::DXT2,
    fmt::DXT3,
    fmt::DXT4,
    fmt::DXT5,
];

/// Formats usable as render targets.
pub const RENDER_TARGET_FORMATS: &[u32] = &[fmt::A8R8G8B8, fmt::X8R8G8B8, fmt::R5G6B5, fmt::X1R5G5B5, fmt::A1R5G5B5, fmt::A4R4G4B4];

pub const DEPTH_FORMATS: &[u32] = &[fmt::D16, fmt::D24S8, fmt::D24X8, fmt::D32, fmt::D16_LOCKABLE, fmt::D24X4S4];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sixteen_bit_formats_round_trip_their_extremes() {
        for &format in &[fmt::R5G6B5, fmt::A1R5G5B5, fmt::A4R4G4B4] {
            let mut out = [0u8; 2];
            encode_pixel(format, 0xffff_ffff, &mut out);
            assert_eq!(decode_pixel(format, &out), 0xffff_ffff, "{format}");
            encode_pixel(format, 0xff00_0000, &mut out);
            assert_eq!(decode_pixel(format, &out), 0xff00_0000, "{format}");
        }
        assert_eq!(decode_pixel(fmt::R5G6B5, &0xf800u16.to_le_bytes()), 0xffff_0000);
        assert_eq!(decode_pixel(fmt::R5G6B5, &0x07e0u16.to_le_bytes()), 0xff00_ff00);
        assert_eq!(decode_pixel(fmt::A1R5G5B5, &0x001fu16.to_le_bytes()), 0x0000_00ff);
        assert_eq!(decode_pixel(fmt::A4R4G4B4, &0x8f00u16.to_le_bytes()), 0x88ff_0000);
        assert_eq!(decode_pixel(fmt::X8R8G8B8, &[1, 2, 3, 0]), 0xff03_0201);
        assert_eq!(decode_pixel(fmt::A8L8, &[0x40, 0x80]), 0x8040_4040);
        assert_eq!(decode_pixel(fmt::A8, &[0x80]), 0x8000_0000);
    }

    #[test]
    fn layout_of_block_formats() {
        let dxt1 = FormatInfo::of(fmt::DXT1).unwrap();
        assert_eq!(dxt1.pitch(256), 512);
        assert_eq!(dxt1.rows(256), 64);
        assert_eq!(dxt1.level_size(1, 1), 8);
        assert_eq!(dxt1.offset(512, 8, 8), 512 * 2 + 16);
        let dxt5 = FormatInfo::of(fmt::DXT5).unwrap();
        assert_eq!(dxt5.level_size(2, 2), 16);
    }
}
