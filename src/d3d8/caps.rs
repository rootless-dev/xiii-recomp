//! `IDirect3D8` as a host object: the single adapter, its display modes,
//! format support and device capabilities.
//!
//! The adapter presents itself as an NVIDIA GeForce4 Ti 4600 (vendor
//! 0x10DE, device 0x0250): D3DDrv selects code paths from the vendor and
//! device ids (GeForce2 and Radeon workarounds) and from the caps below,
//! which describe what this implementation actually supports.

use super::format::{DEPTH_FORMATS, FormatInfo, RENDER_TARGET_FORMATS, TEXTURE_FORMATS};
use super::types::*;

/// Size of `D3DADAPTER_IDENTIFIER8`.
pub const IDENTIFIER_SIZE: usize = 1068;
/// Size of `D3DCAPS8`.
pub const CAPS_SIZE: usize = 212;

pub const VENDOR_ID: u32 = 0x10de;
pub const DEVICE_ID: u32 = 0x0250;

pub const ADAPTER_FORMATS: &[u32] = &[fmt::X8R8G8B8, fmt::R5G6B5];

/// A display mode as `D3DDISPLAYMODE` holds it: width, height, refresh
/// rate and format. The adapter's modes are the display modes Windows
/// lists (`EnumDisplaySettings`), 16-bit ones as R5G6B5 and 32-bit ones
/// as X8R8G8B8.
pub fn display_mode(width: u32, height: u32, refresh: u32, bits: u32) -> (u32, u32, u32, u32) {
    let format = if bits == 16 { fmt::R5G6B5 } else { fmt::X8R8G8B8 };
    (width, height, refresh, format)
}

/// Every adapter mode (`EnumAdapterModes` in D3D8 lists all formats).
pub fn modes() -> Vec<(u32, u32, u32, u32)> {
    crate::win32::user32::misc::display_modes()
        .into_iter()
        .filter(|m| m.bits == 16 || m.bits == 32)
        .map(|m| display_mode(m.width, m.height, m.refresh, m.bits))
        .collect()
}

/// The current display mode (`GetAdapterDisplayMode`).
pub fn desktop_mode(ctx: &crate::win32::abi::Ctx) -> (u32, u32, u32, u32) {
    let m = crate::win32::user32::misc::current_display_mode(ctx);
    display_mode(m.width, m.height, m.refresh, m.bits)
}

/// `D3DADAPTER_IDENTIFIER8`.
pub fn adapter_identifier() -> Vec<u8> {
    let mut b = vec![0u8; IDENTIFIER_SIZE];
    let put_str = |b: &mut Vec<u8>, at: usize, s: &str| b[at..at + s.len()].copy_from_slice(s.as_bytes());
    put_str(&mut b, 0, "nv4_disp.dll");
    put_str(&mut b, 512, "NVIDIA GeForce4 Ti 4600");
    let put = |b: &mut Vec<u8>, at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    // Driver version 6.14.10.4523.
    put(&mut b, 1024, (10 << 16) | 4523);
    put(&mut b, 1028, (6 << 16) | 14);
    put(&mut b, 1032, VENDOR_ID);
    put(&mut b, 1036, DEVICE_ID);
    put(&mut b, 1040, 0);
    put(&mut b, 1044, 0xa3);
    b[1048..1064].copy_from_slice(&[0xd7, 0xb7, 0x1e, 0x3e, 0x41, 0x56, 0xcf, 0x11, 0x0a, 0x9c, 0x21, 0x03, 0x6c, 0x4f, 0xc2, 0x35]);
    put(&mut b, 1064, 1);
    b
}

/// `D3DCAPS8`, as dwords.
pub fn device_caps() -> [u32; CAPS_SIZE / 4] {
    let mut c = [0u32; CAPS_SIZE / 4];
    let f = |v: f32| v.to_bits();
    let entries: &[(usize, u32)] = &[
        (0x00, DEVTYPE_HAL),
        (0x04, 0),
        (0x08, 0x0002_0000),                 // Caps: READ_SCANLINE
        (0x0c, 0x3002_0000 | 0x0008_0000),  // Caps2: FULLSCREENGAMMA, CANRENDERWINDOWED, CANMANAGERESOURCE, DYNAMICTEXTURES
        (0x10, 0x20),                        // Caps3: ALPHA_FULLSCREEN_FLIP_OR_DISCARD
        (0x14, 0x8000_0001),                 // PresentationIntervals: IMMEDIATE, ONE
        (0x18, 1),                           // CursorCaps: COLOR
        (0x1c, 0x001b_bff0),                 // DevCaps (HW T&L, pure device, ...)
        (0x20, 0x0000_0ef2),                 // PrimitiveMiscCaps: MASKZ, CULL*, COLORWRITEENABLE, CLIPTLVERTS, TSSARGTEMP, BLENDOP
        (0x24, 0x0033_6191),                 // RasterCaps: DITHER, ZTEST, FOGVERTEX, FOGTABLE, MIPMAPLODBIAS, ZBIAS, FOGRANGE, ANISOTROPY, WFOG, ZFOG
        (0x28, 0xff),                        // ZCmpCaps
        (0x2c, 0x1fff),                      // SrcBlendCaps
        (0x30, 0x1fff),                      // DestBlendCaps
        (0x34, 0xff),                        // AlphaCmpCaps
        (0x38, 0x0008_4208),                 // ShadeCaps
        (0x3c, 0x0001_4c05),                 // TextureCaps: PERSPECTIVE, ALPHA, PROJECTED, CUBEMAP, MIPMAP, MIPCUBEMAP
        (0x40, 0x0703_0700),                 // TextureFilterCaps
        (0x44, 0x0703_0700),                 // CubeTextureFilterCaps
        (0x48, 0),                           // VolumeTextureFilterCaps
        (0x4c, 0x3f),                        // TextureAddressCaps
        (0x50, 0),                           // VolumeTextureAddressCaps
        (0x54, 0x1f),                        // LineCaps
        (0x58, 4096),                        // MaxTextureWidth
        (0x5c, 4096),                        // MaxTextureHeight
        (0x60, 0),                           // MaxVolumeExtent
        (0x64, 8192),                        // MaxTextureRepeat
        (0x68, 4096),                        // MaxTextureAspectRatio
        (0x6c, 16),                          // MaxAnisotropy
        (0x70, f(1e10)),                     // MaxVertexW
        (0x74, f(-1e8)),
        (0x78, f(-1e8)),
        (0x7c, f(1e8)),
        (0x80, f(1e8)),
        (0x84, f(0.0)),                      // ExtentsAdjust
        (0x88, 0xff),                        // StencilCaps
        (0x8c, 0x0018_0008),                 // FVFCaps: 8 texcoords, DONOTSTRIPELEMENTS, PSIZE
        (0x90, 0x03fe_ffff),                 // TextureOpCaps: every op but PREMODULATE
        (0x94, 8),                           // MaxTextureBlendStages
        (0x98, 8),                           // MaxSimultaneousTextures
        (0x9c, 0x3b),                        // VertexProcessingCaps: TEXGEN, MATERIALSOURCE7, DIRECTIONAL/POSITIONAL LIGHTS, LOCALVIEWER
        (0xa0, 8),                           // MaxActiveLights
        (0xa4, 0),                           // MaxUserClipPlanes
        (0xa8, 0),                           // MaxVertexBlendMatrices
        (0xac, 0),                           // MaxVertexBlendMatrixIndex
        (0xb0, f(64.0)),                     // MaxPointSize
        (0xb4, 0x000f_ffff),                 // MaxPrimitiveCount
        (0xb8, 0x000f_ffff),                 // MaxVertexIndex
        (0xbc, 16),                          // MaxStreams
        (0xc0, 256),                         // MaxStreamStride
        (0xc4, 0xfffe_0101),                 // VertexShaderVersion 1.1
        (0xc8, 96),                          // MaxVertexShaderConst
        (0xcc, 0xffff_0101),                 // PixelShaderVersion 1.1
        (0xd0, f(1.0)),                      // MaxPixelShaderValue
    ];
    for &(off, v) in entries {
        c[off / 4] = v;
    }
    c
}

/// `CheckDeviceFormat`.
pub fn check_device_format(adapter_format: u32, usage: u32, resource_type: u32, format: u32) -> HResult {
    if !ADAPTER_FORMATS.contains(&adapter_format) {
        return D3DERR_NOTAVAILABLE;
    }
    let ok = if usage & USAGE_DEPTHSTENCIL != 0 {
        DEPTH_FORMATS.contains(&format) && matches!(resource_type, RTYPE_SURFACE | RTYPE_TEXTURE)
    } else if usage & USAGE_RENDERTARGET != 0 {
        RENDER_TARGET_FORMATS.contains(&format) && matches!(resource_type, RTYPE_SURFACE | RTYPE_TEXTURE | RTYPE_CUBETEXTURE)
    } else {
        match resource_type {
            RTYPE_TEXTURE | RTYPE_CUBETEXTURE => TEXTURE_FORMATS.contains(&format),
            RTYPE_SURFACE => FormatInfo::of(format).is_some_and(|f| !f.is_depth()),
            RTYPE_VERTEXBUFFER => format == fmt::VERTEXDATA,
            RTYPE_INDEXBUFFER => format == fmt::INDEX16 || format == fmt::INDEX32,
            _ => false,
        }
    };
    if ok { D3D_OK } else { D3DERR_NOTAVAILABLE }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_enable_the_paths_d3ddrv_tests() {
        let c = device_caps();
        // UseVertexShaders: vs >= 1.1 and the low word of the pixel shader
        // version >= 0x40.
        assert!(c[0xc4 / 4] & 0xffff >= 0x101);
        assert!(c[0xcc / 4] & 0xffff >= 0x40);
        // Windowed rendering, cube maps and mip cube maps.
        assert_ne!(c[0x0c / 4] & 0x8_0000, 0);
        assert_ne!(c[0x3c / 4] & 0x800, 0);
        assert_ne!(c[0x3c / 4] & 0x1_0000, 0);
        assert_eq!(c[0x3c / 4] & 0x20, 0, "not square-only");
        // Hardware T&L.
        assert_ne!(c[0x1c / 4] & 0x1_0000, 0);
        let id = adapter_identifier();
        assert_eq!(u32::from_le_bytes(id[0x408..0x40c].try_into().unwrap()), VENDOR_ID);
        assert!(u32::from_le_bytes(id[0x40c..0x410].try_into().unwrap()) >= 0x200, "not taken for a GeForce2");
        assert_eq!(check_device_format(fmt::X8R8G8B8, 0, RTYPE_TEXTURE, fmt::DXT1), D3D_OK);
        assert_eq!(check_device_format(fmt::X8R8G8B8, 0, RTYPE_TEXTURE, fmt::P8), D3DERR_NOTAVAILABLE);
        assert_eq!(check_device_format(fmt::X8R8G8B8, USAGE_DEPTHSTENCIL, RTYPE_SURFACE, fmt::D24S8), D3D_OK);
    }
}
