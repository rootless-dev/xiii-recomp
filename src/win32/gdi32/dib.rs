//! Bitmap pixel storage and DIB decoding/encoding. Pixels are handled as
//! `0x00RRGGBB` words.

use crate::mem::{Fault, GuestMemory};

/// Where a bitmap's pixels live.
#[derive(Clone, Debug)]
pub enum Pixels {
    /// Device-dependent bitmap: host memory, top row first.
    Host(Vec<u32>),
    /// DIB section: guest memory in the DIB's own format.
    Dib(DibFormat),
}

/// Layout of DIB pixels in guest memory.
#[derive(Clone, Debug, PartialEq)]
pub struct DibFormat {
    pub bits: u32,
    pub width: i32,
    pub height: i32,
    pub bpp: u16,
    pub stride: u32,
    pub top_down: bool,
    /// Colour table for 1/4/8 bits per pixel.
    pub palette: Vec<u32>,
    /// Red, green and blue masks for 16 and 32 bits per pixel.
    pub masks: [u32; 3],
}

impl DibFormat {
    /// Guest address of row `y` (0 is the top row).
    fn row(&self, y: i32) -> u32 {
        let line = if self.top_down { y } else { self.height - 1 - y };
        self.bits + line as u32 * self.stride
    }

    pub fn size(&self) -> u32 {
        self.stride * self.height as u32
    }
}

pub fn stride(width: i32, bpp: u16) -> u32 {
    ((width as u32 * u32::from(bpp)).div_ceil(32)) * 4
}

/// Extracts a mask's field scaled to 8 bits.
fn field(value: u32, mask: u32) -> u32 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let bits = (mask >> shift).count_ones();
    let v = (value & mask) >> shift;
    if bits >= 8 { v >> (bits - 8) } else { (v << (8 - bits)) | (v >> (2 * bits).saturating_sub(8).min(bits)) }
}

fn pack(rgb: u32, mask: u32) -> u32 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let bits = (mask >> shift).count_ones();
    let v = if bits >= 8 { rgb << (bits - 8) } else { rgb >> (8 - bits) };
    (v << shift) & mask
}

fn nearest(palette: &[u32], c: u32) -> u8 {
    let (r, g, b) = ((c >> 16) as i32 & 255, (c >> 8) as i32 & 255, c as i32 & 255);
    palette
        .iter()
        .enumerate()
        .min_by_key(|(_, p)| {
            let (pr, pg, pb) = ((**p >> 16) as i32 & 255, (**p >> 8) as i32 & 255, **p as i32 & 255);
            (pr - r).pow(2) + (pg - g).pow(2) + (pb - b).pow(2)
        })
        .map_or(0, |(i, _)| i as u8)
}

/// Decodes `count` pixels of a row starting at pixel `x`.
pub fn decode_row(bytes: &[u8], f: &DibFormat, x: i32, count: usize, out: &mut Vec<u32>) {
    let px = |i: usize| -> u32 {
        let i = i + x as usize;
        match f.bpp {
            1 => f.palette.get(usize::from((bytes[i / 8] >> (7 - i % 8)) & 1)).copied().unwrap_or(0),
            4 => {
                let b = bytes[i / 2];
                let idx = if i % 2 == 0 { b >> 4 } else { b & 15 };
                f.palette.get(usize::from(idx)).copied().unwrap_or(0)
            }
            8 => f.palette.get(usize::from(bytes[i])).copied().unwrap_or(0),
            16 => {
                let v = u32::from(u16::from_le_bytes([bytes[2 * i], bytes[2 * i + 1]]));
                (field(v, f.masks[0]) << 16) | (field(v, f.masks[1]) << 8) | field(v, f.masks[2])
            }
            24 => u32::from(bytes[3 * i]) | (u32::from(bytes[3 * i + 1]) << 8) | (u32::from(bytes[3 * i + 2]) << 16),
            _ => {
                let v = u32::from_le_bytes(bytes[4 * i..4 * i + 4].try_into().unwrap());
                if f.masks == [0xFF_0000, 0xFF00, 0xFF] {
                    v & 0xFF_FFFF
                } else {
                    (field(v, f.masks[0]) << 16) | (field(v, f.masks[1]) << 8) | field(v, f.masks[2])
                }
            }
        }
    };
    out.extend((0..count).map(px));
}

/// Encodes pixels into a row buffer starting at pixel `x`.
pub fn encode_row(bytes: &mut [u8], f: &DibFormat, x: i32, pixels: &[u32]) {
    for (k, &c) in pixels.iter().enumerate() {
        let i = k + x as usize;
        match f.bpp {
            1 => {
                let bit = nearest(&f.palette, c) & 1;
                let mask = 0x80 >> (i % 8);
                bytes[i / 8] = (bytes[i / 8] & !mask) | if bit != 0 { mask } else { 0 };
            }
            4 => {
                let idx = nearest(&f.palette, c) & 15;
                let b = &mut bytes[i / 2];
                *b = if i % 2 == 0 { (*b & 0x0F) | (idx << 4) } else { (*b & 0xF0) | idx };
            }
            8 => bytes[i] = nearest(&f.palette, c),
            16 => {
                let (r, g, b) = ((c >> 16) & 255, (c >> 8) & 255, c & 255);
                let v = pack(r, f.masks[0]) | pack(g, f.masks[1]) | pack(b, f.masks[2]);
                bytes[2 * i..2 * i + 2].copy_from_slice(&(v as u16).to_le_bytes());
            }
            24 => {
                bytes[3 * i] = c as u8;
                bytes[3 * i + 1] = (c >> 8) as u8;
                bytes[3 * i + 2] = (c >> 16) as u8;
            }
            _ => {
                let (r, g, b) = ((c >> 16) & 255, (c >> 8) & 255, c & 255);
                let v = if f.masks == [0xFF_0000, 0xFF00, 0xFF] {
                    c & 0xFF_FFFF
                } else {
                    pack(r, f.masks[0]) | pack(g, f.masks[1]) | pack(b, f.masks[2])
                };
                bytes[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
            }
        }
    }
}

/// Reads a rectangle of a DIB section (coordinates already clipped).
pub fn read_dib(mem: &GuestMemory, f: &DibFormat, x: i32, y: i32, w: i32, h: i32) -> Result<Vec<u32>, Fault> {
    let mut out = Vec::with_capacity((w * h).max(0) as usize);
    for row in y..y + h {
        let bytes = mem.read_bytes(f.row(row), f.stride)?;
        decode_row(&bytes, f, x, w as usize, &mut out);
    }
    Ok(out)
}

pub fn write_dib(mem: &GuestMemory, f: &DibFormat, x: i32, y: i32, w: i32, h: i32, pixels: &[u32]) -> Result<(), Fault> {
    for (k, row) in (y..y + h).enumerate() {
        let addr = f.row(row);
        let mut bytes = mem.read_bytes(addr, f.stride)?;
        encode_row(&mut bytes, f, x, &pixels[k * w as usize..(k + 1) * w as usize]);
        mem.write_bytes(addr, &bytes)?;
    }
    Ok(())
}

/// A parsed `BITMAPINFO`.
#[derive(Clone, Debug)]
pub struct DibInfo {
    pub width: i32,
    pub height: i32,
    pub bpp: u16,
    pub top_down: bool,
    pub palette: Vec<u32>,
    pub masks: [u32; 3],
    pub compression: u32,
    /// Size of the header and colour table, where the bits of a packed
    /// DIB start.
    pub header_size: u32,
}

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const DIB_PAL_COLORS: u32 = 1;

/// Parses a `BITMAPINFO` (or `BITMAPCOREINFO`) from bytes.
pub fn parse_info(b: &[u8], usage: u32) -> Option<DibInfo> {
    let u32_at = |o: usize| b.get(o..o + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap()));
    let u16_at = |o: usize| b.get(o..o + 2).map(|s| u16::from_le_bytes(s.try_into().unwrap()));
    let size = u32_at(0)?;
    let (width, height, bpp, compression, clr_used, entry) = if size == 12 {
        (i32::from(u16_at(4)?), i32::from(u16_at(6)?), u16_at(10)?, BI_RGB, 0, 3)
    } else {
        (u32_at(4)? as i32, u32_at(8)? as i32, u16_at(14)?, u32_at(16)?, u32_at(32)?, 4)
    };
    if width <= 0 || height == 0 || !matches!(bpp, 1 | 4 | 8 | 16 | 24 | 32) {
        return None;
    }
    if compression != BI_RGB && compression != BI_BITFIELDS {
        return None;
    }
    let mut at = size as usize;
    let mut masks = match bpp {
        16 => [0x7C00, 0x03E0, 0x001F],
        _ => [0xFF_0000, 0xFF00, 0xFF],
    };
    if compression == BI_BITFIELDS {
        masks = [u32_at(at)?, u32_at(at + 4)?, u32_at(at + 8)?];
        if size == 40 {
            at += 12;
        }
    }
    let mut palette = Vec::new();
    if bpp <= 8 {
        let n = if clr_used != 0 { clr_used.min(256) } else { 1 << bpp };
        for i in 0..n as usize {
            if usage == DIB_PAL_COLORS {
                let idx = u32::from(u16_at(at + 2 * i).unwrap_or(0));
                palette.push((idx * 255 / ((1 << bpp) - 1).max(1)) * 0x01_0101);
            } else {
                let o = at + entry * i;
                let (bl, g, r) = (*b.get(o)?, *b.get(o + 1)?, *b.get(o + 2)?);
                palette.push((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(bl));
            }
        }
        at += if usage == DIB_PAL_COLORS { 2 * n as usize } else { entry * n as usize };
    }
    Some(DibInfo {
        width,
        height: height.abs(),
        bpp,
        top_down: height < 0,
        palette,
        masks,
        compression,
        header_size: at as u32,
    })
}

impl DibInfo {
    pub fn format(&self, bits: u32) -> DibFormat {
        DibFormat {
            bits,
            width: self.width,
            height: self.height,
            bpp: self.bpp,
            stride: stride(self.width, self.bpp),
            top_down: self.top_down,
            palette: self.palette.clone(),
            masks: self.masks,
        }
    }
}

/// Decodes a whole DIB whose bits are in `bits` (host bytes), top row
/// first.
pub fn decode_bytes(info: &DibInfo, bits: &[u8]) -> Vec<u32> {
    let f = info.format(0);
    let mut out = Vec::with_capacity((info.width * info.height) as usize);
    for y in 0..info.height {
        let line = if f.top_down { y } else { info.height - 1 - y };
        let start = line as usize * f.stride as usize;
        match bits.get(start..start + f.stride as usize) {
            Some(row) => decode_row(row, &f, 0, info.width as usize, &mut out),
            None => out.extend(std::iter::repeat_n(0, info.width as usize)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_round_trip_in_every_format() {
        let palette: Vec<u32> = (0..256).map(|i| i * 0x01_0101).collect();
        let pixels = [0x00_0000, 0xFF_FFFF, 0x80_8080, 0x10_1010];
        for (bpp, masks) in [
            (8u16, [0, 0, 0]),
            (16, [0x7C00, 0x03E0, 0x001F]),
            (16, [0xF800, 0x07E0, 0x001F]),
            (24, [0, 0, 0]),
            (32, [0xFF_0000, 0xFF00, 0xFF]),
        ] {
            let f = DibFormat { bits: 0, width: 4, height: 1, bpp, stride: stride(4, bpp), top_down: true, palette: palette.clone(), masks };
            let mut row = vec![0u8; f.stride as usize];
            encode_row(&mut row, &f, 0, &pixels);
            let mut back = Vec::new();
            decode_row(&row, &f, 0, 4, &mut back);
            assert_eq!(back[0], 0, "bpp {bpp}");
            assert_eq!(back[1], 0xFF_FFFF, "bpp {bpp}");
            for (a, b) in back.iter().zip(pixels) {
                for shift in [0, 8, 16] {
                    let (x, y) = ((a >> shift) & 255, (b >> shift) & 255);
                    assert!(x.abs_diff(y) <= 8, "bpp {bpp}: {a:06x} vs {b:06x}");
                }
            }
        }
    }

    #[test]
    fn bitmap_info_parsing() {
        let mut b = vec![0u8; 40 + 8];
        b[0] = 40;
        b[4..8].copy_from_slice(&3i32.to_le_bytes());
        b[8..12].copy_from_slice(&(-2i32).to_le_bytes());
        b[12] = 1;
        b[14] = 1;
        b[32] = 2;
        b[40..44].copy_from_slice(&[0, 0, 255, 0]);
        b[44..48].copy_from_slice(&[255, 0, 0, 0]);
        let info = parse_info(&b, 0).unwrap();
        assert_eq!((info.width, info.height, info.bpp, info.top_down), (3, 2, 1, true));
        assert_eq!(info.palette, vec![0xFF_0000, 0x00_00FF]);
        assert_eq!(info.header_size, 48);
        // Two rows of 3 one-bit pixels: 101 and 010.
        let bits = [0b1010_0000, 0, 0, 0, 0b0100_0000, 0, 0, 0];
        assert_eq!(decode_bytes(&info, &bits), vec![0xFF, 0xFF_0000, 0xFF, 0xFF_0000, 0xFF, 0xFF_0000]);
    }
}
