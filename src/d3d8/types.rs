//! Direct3D 8 constants and plain-data structures as laid out in guest
//! memory (`d3d8.h`, `d3d8types.h`, `d3d8caps.h`).

#![allow(dead_code)]

pub type HResult = u32;

pub const D3D_OK: HResult = 0;
pub const E_NOINTERFACE: HResult = 0x8000_4002;
pub const E_NOTIMPL: HResult = 0x8000_4001;
pub const E_OUTOFMEMORY: HResult = 0x8007_000E;
pub const D3DERR_INVALIDCALL: HResult = 0x8876_086C;
pub const D3DERR_NOTAVAILABLE: HResult = 0x8876_086A;
pub const D3DERR_OUTOFVIDEOMEMORY: HResult = 0x8876_017C;
pub const D3DERR_DEVICELOST: HResult = 0x8876_0868;
pub const D3DERR_DEVICENOTRESET: HResult = 0x8876_0869;
pub const D3DERR_NOTFOUND: HResult = 0x8876_0866;

pub const D3D_SDK_VERSION: u32 = 220;

/// `D3DFORMAT` values.
pub mod fmt {
    pub const UNKNOWN: u32 = 0;
    pub const R8G8B8: u32 = 20;
    pub const A8R8G8B8: u32 = 21;
    pub const X8R8G8B8: u32 = 22;
    pub const R5G6B5: u32 = 23;
    pub const X1R5G5B5: u32 = 24;
    pub const A1R5G5B5: u32 = 25;
    pub const A4R4G4B4: u32 = 26;
    pub const R3G3B2: u32 = 27;
    pub const A8: u32 = 28;
    pub const A8R3G3B2: u32 = 29;
    pub const X4R4G4B4: u32 = 30;
    pub const A2B10G10R10: u32 = 31;
    pub const G16R16: u32 = 34;
    pub const A8P8: u32 = 40;
    pub const P8: u32 = 41;
    pub const L8: u32 = 50;
    pub const A8L8: u32 = 51;
    pub const A4L4: u32 = 52;
    pub const V8U8: u32 = 60;
    pub const L6V5U5: u32 = 61;
    pub const X8L8V8U8: u32 = 62;
    pub const Q8W8V8U8: u32 = 63;
    pub const V16U16: u32 = 64;
    pub const W11V11U10: u32 = 65;
    pub const A2W10V10U10: u32 = 67;
    pub const D16_LOCKABLE: u32 = 70;
    pub const D32: u32 = 71;
    pub const D15S1: u32 = 73;
    pub const D24S8: u32 = 75;
    pub const D16: u32 = 80;
    pub const D24X8: u32 = 77;
    pub const D24X4S4: u32 = 79;
    pub const VERTEXDATA: u32 = 100;
    pub const INDEX16: u32 = 101;
    pub const INDEX32: u32 = 102;
    pub const DXT1: u32 = u32::from_le_bytes(*b"DXT1");
    pub const DXT2: u32 = u32::from_le_bytes(*b"DXT2");
    pub const DXT3: u32 = u32::from_le_bytes(*b"DXT3");
    pub const DXT4: u32 = u32::from_le_bytes(*b"DXT4");
    pub const DXT5: u32 = u32::from_le_bytes(*b"DXT5");
    pub const UYVY: u32 = u32::from_le_bytes(*b"UYVY");
    pub const YUY2: u32 = u32::from_le_bytes(*b"YUY2");
}

/// `D3DRESOURCETYPE`.
pub const RTYPE_SURFACE: u32 = 1;
pub const RTYPE_VOLUME: u32 = 2;
pub const RTYPE_TEXTURE: u32 = 3;
pub const RTYPE_VOLUMETEXTURE: u32 = 4;
pub const RTYPE_CUBETEXTURE: u32 = 5;
pub const RTYPE_VERTEXBUFFER: u32 = 6;
pub const RTYPE_INDEXBUFFER: u32 = 7;

/// `D3DUSAGE_*`.
pub const USAGE_RENDERTARGET: u32 = 0x1;
pub const USAGE_DEPTHSTENCIL: u32 = 0x2;
pub const USAGE_WRITEONLY: u32 = 0x8;
pub const USAGE_SOFTWAREPROCESSING: u32 = 0x10;
pub const USAGE_DONOTCLIP: u32 = 0x20;
pub const USAGE_POINTS: u32 = 0x40;
pub const USAGE_RTPATCHES: u32 = 0x80;
pub const USAGE_NPATCHES: u32 = 0x100;
pub const USAGE_DYNAMIC: u32 = 0x200;

/// `D3DPOOL`.
pub const POOL_DEFAULT: u32 = 0;
pub const POOL_MANAGED: u32 = 1;
pub const POOL_SYSTEMMEM: u32 = 2;
pub const POOL_SCRATCH: u32 = 3;

/// `D3DLOCK_*`.
pub const LOCK_READONLY: u32 = 0x10;
pub const LOCK_DISCARD: u32 = 0x2000;
pub const LOCK_NOOVERWRITE: u32 = 0x1000;
pub const LOCK_NOSYSLOCK: u32 = 0x800;
pub const LOCK_NO_DIRTY_UPDATE: u32 = 0x8000;

/// `D3DCLEAR_*`.
pub const CLEAR_TARGET: u32 = 1;
pub const CLEAR_ZBUFFER: u32 = 2;
pub const CLEAR_STENCIL: u32 = 4;

/// `D3DPRIMITIVETYPE`.
pub const PT_POINTLIST: u32 = 1;
pub const PT_LINELIST: u32 = 2;
pub const PT_LINESTRIP: u32 = 3;
pub const PT_TRIANGLELIST: u32 = 4;
pub const PT_TRIANGLESTRIP: u32 = 5;
pub const PT_TRIANGLEFAN: u32 = 6;

/// Vertex count of `count` primitives of type `pt`.
pub fn vertex_count(pt: u32, count: u32) -> u32 {
    match pt {
        PT_POINTLIST => count,
        PT_LINELIST => count * 2,
        PT_LINESTRIP => count + 1,
        PT_TRIANGLELIST => count * 3,
        PT_TRIANGLESTRIP | PT_TRIANGLEFAN => count + 2,
        _ => 0,
    }
}

/// `D3DTRANSFORMSTATETYPE`.
pub const TS_VIEW: u32 = 2;
pub const TS_PROJECTION: u32 = 3;
pub const TS_TEXTURE0: u32 = 16;
pub const TS_WORLD: u32 = 256;

/// `D3DRENDERSTATETYPE`.
pub mod rs {
    pub const ZENABLE: u32 = 7;
    pub const FILLMODE: u32 = 8;
    pub const SHADEMODE: u32 = 9;
    pub const LINEPATTERN: u32 = 10;
    pub const ZWRITEENABLE: u32 = 14;
    pub const ALPHATESTENABLE: u32 = 15;
    pub const LASTPIXEL: u32 = 16;
    pub const SRCBLEND: u32 = 19;
    pub const DESTBLEND: u32 = 20;
    pub const CULLMODE: u32 = 22;
    pub const ZFUNC: u32 = 23;
    pub const ALPHAREF: u32 = 24;
    pub const ALPHAFUNC: u32 = 25;
    pub const DITHERENABLE: u32 = 26;
    pub const ALPHABLENDENABLE: u32 = 27;
    pub const FOGENABLE: u32 = 28;
    pub const SPECULARENABLE: u32 = 29;
    pub const ZVISIBLE: u32 = 30;
    pub const FOGCOLOR: u32 = 34;
    pub const FOGTABLEMODE: u32 = 35;
    pub const FOGSTART: u32 = 36;
    pub const FOGEND: u32 = 37;
    pub const FOGDENSITY: u32 = 38;
    pub const EDGEANTIALIAS: u32 = 40;
    pub const ZBIAS: u32 = 47;
    pub const RANGEFOGENABLE: u32 = 48;
    pub const STENCILENABLE: u32 = 52;
    pub const STENCILFAIL: u32 = 53;
    pub const STENCILZFAIL: u32 = 54;
    pub const STENCILPASS: u32 = 55;
    pub const STENCILFUNC: u32 = 56;
    pub const STENCILREF: u32 = 57;
    pub const STENCILMASK: u32 = 58;
    pub const STENCILWRITEMASK: u32 = 59;
    pub const TEXTUREFACTOR: u32 = 60;
    pub const WRAP0: u32 = 128;
    pub const CLIPPING: u32 = 136;
    pub const LIGHTING: u32 = 137;
    pub const AMBIENT: u32 = 139;
    pub const FOGVERTEXMODE: u32 = 140;
    pub const COLORVERTEX: u32 = 141;
    pub const LOCALVIEWER: u32 = 142;
    pub const NORMALIZENORMALS: u32 = 143;
    pub const DIFFUSEMATERIALSOURCE: u32 = 145;
    pub const SPECULARMATERIALSOURCE: u32 = 146;
    pub const AMBIENTMATERIALSOURCE: u32 = 147;
    pub const EMISSIVEMATERIALSOURCE: u32 = 148;
    pub const VERTEXBLEND: u32 = 151;
    pub const CLIPPLANEENABLE: u32 = 152;
    pub const SOFTWAREVERTEXPROCESSING: u32 = 153;
    pub const POINTSIZE: u32 = 154;
    pub const POINTSIZE_MIN: u32 = 155;
    pub const POINTSPRITEENABLE: u32 = 156;
    pub const POINTSCALEENABLE: u32 = 157;
    pub const POINTSCALE_A: u32 = 158;
    pub const POINTSCALE_B: u32 = 159;
    pub const POINTSCALE_C: u32 = 160;
    pub const MULTISAMPLEANTIALIAS: u32 = 161;
    pub const MULTISAMPLEMASK: u32 = 162;
    pub const PATCHEDGESTYLE: u32 = 163;
    pub const PATCHSEGMENTS: u32 = 164;
    pub const DEBUGMONITORTOKEN: u32 = 165;
    pub const POINTSIZE_MAX: u32 = 166;
    pub const INDEXEDVERTEXBLENDENABLE: u32 = 167;
    pub const COLORWRITEENABLE: u32 = 168;
    pub const TWEENFACTOR: u32 = 170;
    pub const BLENDOP: u32 = 171;
    pub const POSITIONORDER: u32 = 172;
    pub const NORMALORDER: u32 = 173;
    /// One past the largest render state.
    pub const COUNT: usize = 174;
}

/// `D3DTEXTURESTAGESTATETYPE`.
pub mod tss {
    pub const COLOROP: u32 = 1;
    pub const COLORARG1: u32 = 2;
    pub const COLORARG2: u32 = 3;
    pub const ALPHAOP: u32 = 4;
    pub const ALPHAARG1: u32 = 5;
    pub const ALPHAARG2: u32 = 6;
    pub const BUMPENVMAT00: u32 = 7;
    pub const BUMPENVMAT01: u32 = 8;
    pub const BUMPENVMAT10: u32 = 9;
    pub const BUMPENVMAT11: u32 = 10;
    pub const TEXCOORDINDEX: u32 = 11;
    pub const ADDRESSU: u32 = 13;
    pub const ADDRESSV: u32 = 14;
    pub const BORDERCOLOR: u32 = 15;
    pub const MAGFILTER: u32 = 16;
    pub const MINFILTER: u32 = 17;
    pub const MIPFILTER: u32 = 18;
    pub const MIPMAPLODBIAS: u32 = 19;
    pub const MAXMIPLEVEL: u32 = 20;
    pub const MAXANISOTROPY: u32 = 21;
    pub const BUMPENVLSCALE: u32 = 22;
    pub const BUMPENVLOFFSET: u32 = 23;
    pub const TEXTURETRANSFORMFLAGS: u32 = 24;
    pub const ADDRESSW: u32 = 25;
    pub const COLORARG0: u32 = 26;
    pub const ALPHAARG0: u32 = 27;
    pub const RESULTARG: u32 = 28;
    pub const COUNT: usize = 29;
}

/// `D3DTEXTUREOP`.
pub mod top {
    pub const DISABLE: u32 = 1;
    pub const SELECTARG1: u32 = 2;
    pub const SELECTARG2: u32 = 3;
    pub const MODULATE: u32 = 4;
    pub const MODULATE2X: u32 = 5;
    pub const MODULATE4X: u32 = 6;
    pub const ADD: u32 = 7;
    pub const ADDSIGNED: u32 = 8;
    pub const ADDSIGNED2X: u32 = 9;
    pub const SUBTRACT: u32 = 10;
    pub const ADDSMOOTH: u32 = 11;
    pub const BLENDDIFFUSEALPHA: u32 = 12;
    pub const BLENDTEXTUREALPHA: u32 = 13;
    pub const BLENDFACTORALPHA: u32 = 14;
    pub const BLENDTEXTUREALPHAPM: u32 = 15;
    pub const BLENDCURRENTALPHA: u32 = 16;
    pub const PREMODULATE: u32 = 17;
    pub const MODULATEALPHA_ADDCOLOR: u32 = 18;
    pub const MODULATECOLOR_ADDALPHA: u32 = 19;
    pub const MODULATEINVALPHA_ADDCOLOR: u32 = 20;
    pub const MODULATEINVCOLOR_ADDALPHA: u32 = 21;
    pub const BUMPENVMAP: u32 = 22;
    pub const BUMPENVMAPLUMINANCE: u32 = 23;
    pub const DOTPRODUCT3: u32 = 24;
    pub const MULTIPLYADD: u32 = 25;
    pub const LERP: u32 = 26;
}

/// `D3DTA_*` texture arguments.
pub mod ta {
    pub const SELECTMASK: u32 = 0x0f;
    pub const DIFFUSE: u32 = 0;
    pub const CURRENT: u32 = 1;
    pub const TEXTURE: u32 = 2;
    pub const TFACTOR: u32 = 3;
    pub const SPECULAR: u32 = 4;
    pub const TEMP: u32 = 5;
    pub const COMPLEMENT: u32 = 0x10;
    pub const ALPHAREPLICATE: u32 = 0x20;
}

/// `D3DTSS_TCI_*` texture coordinate generation modes (high word of
/// `TEXCOORDINDEX`).
pub const TCI_PASSTHRU: u32 = 0;
pub const TCI_CAMERASPACENORMAL: u32 = 0x1_0000;
pub const TCI_CAMERASPACEPOSITION: u32 = 0x2_0000;
pub const TCI_CAMERASPACEREFLECTIONVECTOR: u32 = 0x3_0000;

/// `D3DTEXTURETRANSFORMFLAGS`.
pub const TTFF_DISABLE: u32 = 0;
pub const TTFF_PROJECTED: u32 = 256;

/// `D3DTEXTUREADDRESS`.
pub const TADDRESS_WRAP: u32 = 1;
pub const TADDRESS_MIRROR: u32 = 2;
pub const TADDRESS_CLAMP: u32 = 3;
pub const TADDRESS_BORDER: u32 = 4;
pub const TADDRESS_MIRRORONCE: u32 = 5;

/// `D3DTEXTUREFILTERTYPE`.
pub const TEXF_NONE: u32 = 0;
pub const TEXF_POINT: u32 = 1;
pub const TEXF_LINEAR: u32 = 2;
pub const TEXF_ANISOTROPIC: u32 = 3;

/// `D3DBLEND`.
pub mod blend {
    pub const ZERO: u32 = 1;
    pub const ONE: u32 = 2;
    pub const SRCCOLOR: u32 = 3;
    pub const INVSRCCOLOR: u32 = 4;
    pub const SRCALPHA: u32 = 5;
    pub const INVSRCALPHA: u32 = 6;
    pub const DESTALPHA: u32 = 7;
    pub const INVDESTALPHA: u32 = 8;
    pub const DESTCOLOR: u32 = 9;
    pub const INVDESTCOLOR: u32 = 10;
    pub const SRCALPHASAT: u32 = 11;
    pub const BOTHSRCALPHA: u32 = 12;
    pub const BOTHINVSRCALPHA: u32 = 13;
}

/// `D3DBLENDOP`.
pub const BLENDOP_ADD: u32 = 1;
pub const BLENDOP_SUBTRACT: u32 = 2;
pub const BLENDOP_REVSUBTRACT: u32 = 3;
pub const BLENDOP_MIN: u32 = 4;
pub const BLENDOP_MAX: u32 = 5;

/// `D3DCMPFUNC`.
pub const CMP_NEVER: u32 = 1;
pub const CMP_LESS: u32 = 2;
pub const CMP_EQUAL: u32 = 3;
pub const CMP_LESSEQUAL: u32 = 4;
pub const CMP_GREATER: u32 = 5;
pub const CMP_NOTEQUAL: u32 = 6;
pub const CMP_GREATEREQUAL: u32 = 7;
pub const CMP_ALWAYS: u32 = 8;

/// `D3DSTENCILOP`.
pub const STENCILOP_KEEP: u32 = 1;
pub const STENCILOP_ZERO: u32 = 2;
pub const STENCILOP_REPLACE: u32 = 3;
pub const STENCILOP_INCRSAT: u32 = 4;
pub const STENCILOP_DECRSAT: u32 = 5;
pub const STENCILOP_INVERT: u32 = 6;
pub const STENCILOP_INCR: u32 = 7;
pub const STENCILOP_DECR: u32 = 8;

/// `D3DCULL`.
pub const CULL_NONE: u32 = 1;
pub const CULL_CW: u32 = 2;
pub const CULL_CCW: u32 = 3;

/// `D3DFILLMODE`.
pub const FILL_POINT: u32 = 1;
pub const FILL_WIREFRAME: u32 = 2;
pub const FILL_SOLID: u32 = 3;

/// `D3DFOGMODE`.
pub const FOG_NONE: u32 = 0;
pub const FOG_EXP: u32 = 1;
pub const FOG_EXP2: u32 = 2;
pub const FOG_LINEAR: u32 = 3;

/// `D3DMATERIALCOLORSOURCE`.
pub const MCS_MATERIAL: u32 = 0;
pub const MCS_COLOR1: u32 = 1;
pub const MCS_COLOR2: u32 = 2;

/// `D3DLIGHTTYPE`.
pub const LIGHT_POINT: u32 = 1;
pub const LIGHT_SPOT: u32 = 2;
pub const LIGHT_DIRECTIONAL: u32 = 3;

/// `D3DFVF_*`.
pub mod fvf {
    pub const POSITION_MASK: u32 = 0x00e;
    pub const XYZ: u32 = 0x002;
    pub const XYZRHW: u32 = 0x004;
    pub const XYZB1: u32 = 0x006;
    pub const XYZB2: u32 = 0x008;
    pub const XYZB3: u32 = 0x00a;
    pub const XYZB4: u32 = 0x00c;
    pub const XYZB5: u32 = 0x00e;
    pub const NORMAL: u32 = 0x010;
    pub const PSIZE: u32 = 0x020;
    pub const DIFFUSE: u32 = 0x040;
    pub const SPECULAR: u32 = 0x080;
    pub const TEXCOUNT_MASK: u32 = 0xf00;
    pub const TEXCOUNT_SHIFT: u32 = 8;
    pub const LASTBETA_UBYTE4: u32 = 0x1000;
}

/// `D3DDEVTYPE`.
pub const DEVTYPE_HAL: u32 = 1;
pub const DEVTYPE_REF: u32 = 2;
pub const DEVTYPE_SW: u32 = 3;

/// `D3DSWAPEFFECT`.
pub const SWAPEFFECT_DISCARD: u32 = 1;
pub const SWAPEFFECT_FLIP: u32 = 2;
pub const SWAPEFFECT_COPY: u32 = 3;
pub const SWAPEFFECT_COPY_VSYNC: u32 = 4;

/// `D3DCREATE_*`.
pub const CREATE_SOFTWARE_VERTEXPROCESSING: u32 = 0x20;
pub const CREATE_HARDWARE_VERTEXPROCESSING: u32 = 0x40;
pub const CREATE_MIXED_VERTEXPROCESSING: u32 = 0x80;
pub const CREATE_PUREDEVICE: u32 = 0x10;

/// `D3DCUBEMAP_FACES`.
pub const CUBEMAP_FACE_POSITIVE_X: u32 = 0;

/// A rectangle (`RECT`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Rect { left, top, right, bottom }
    }

    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }

    pub fn from_words(w: [u32; 4]) -> Self {
        Rect { left: w[0] as i32, top: w[1] as i32, right: w[2] as i32, bottom: w[3] as i32 }
    }
}

/// `D3DVIEWPORT8`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Viewport {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub min_z: f32,
    pub max_z: f32,
}

/// `D3DPRESENT_PARAMETERS` (52 bytes).
#[derive(Clone, Copy, Debug, Default)]
pub struct PresentParameters {
    pub back_buffer_width: u32,
    pub back_buffer_height: u32,
    pub back_buffer_format: u32,
    pub back_buffer_count: u32,
    pub multi_sample_type: u32,
    pub swap_effect: u32,
    pub device_window: u32,
    pub windowed: u32,
    pub enable_auto_depth_stencil: u32,
    pub auto_depth_stencil_format: u32,
    pub flags: u32,
    pub refresh_rate: u32,
    pub presentation_interval: u32,
}

impl PresentParameters {
    pub const SIZE: u32 = 52;

    pub fn from_words(w: &[u32]) -> Self {
        PresentParameters {
            back_buffer_width: w[0],
            back_buffer_height: w[1],
            back_buffer_format: w[2],
            back_buffer_count: w[3],
            multi_sample_type: w[4],
            swap_effect: w[5],
            device_window: w[6],
            windowed: w[7],
            enable_auto_depth_stencil: w[8],
            auto_depth_stencil_format: w[9],
            flags: w[10],
            refresh_rate: w[11],
            presentation_interval: w[12],
        }
    }

    pub fn to_words(&self) -> [u32; 13] {
        [
            self.back_buffer_width,
            self.back_buffer_height,
            self.back_buffer_format,
            self.back_buffer_count,
            self.multi_sample_type,
            self.swap_effect,
            self.device_window,
            self.windowed,
            self.enable_auto_depth_stencil,
            self.auto_depth_stencil_format,
            self.flags,
            self.refresh_rate,
            self.presentation_interval,
        ]
    }
}

/// A colour with float components (`D3DCOLORVALUE`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ColorValue {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl ColorValue {
    pub fn rgba(r: f32, g: f32, b: f32, a: f32) -> Self {
        ColorValue { r, g, b, a }
    }

    pub fn to_array(self) -> [f32; 4] {
        [self.r, self.g, self.b, self.a]
    }
}

/// `D3DMATERIAL8` (68 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Material {
    pub diffuse: ColorValue,
    pub ambient: ColorValue,
    pub specular: ColorValue,
    pub emissive: ColorValue,
    pub power: f32,
}

impl Material {
    pub const SIZE: u32 = 68;

    pub fn from_floats(f: &[f32]) -> Self {
        let c = |i: usize| ColorValue::rgba(f[i], f[i + 1], f[i + 2], f[i + 3]);
        Material { diffuse: c(0), ambient: c(4), specular: c(8), emissive: c(12), power: f[16] }
    }

    pub fn to_floats(&self) -> [f32; 17] {
        let mut out = [0.0; 17];
        for (i, c) in [self.diffuse, self.ambient, self.specular, self.emissive].iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&c.to_array());
        }
        out[16] = self.power;
        out
    }
}

/// `D3DLIGHT8` (104 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Light {
    pub kind: u32,
    pub diffuse: ColorValue,
    pub specular: ColorValue,
    pub ambient: ColorValue,
    pub position: [f32; 3],
    pub direction: [f32; 3],
    pub range: f32,
    pub falloff: f32,
    pub attenuation0: f32,
    pub attenuation1: f32,
    pub attenuation2: f32,
    pub theta: f32,
    pub phi: f32,
}

impl Light {
    pub const SIZE: u32 = 104;

    /// Decodes the 26 dwords of a `D3DLIGHT8`.
    pub fn from_words(w: &[u32]) -> Self {
        let f = |i: usize| f32::from_bits(w[i]);
        let c = |i: usize| ColorValue::rgba(f(i), f(i + 1), f(i + 2), f(i + 3));
        Light {
            kind: w[0],
            diffuse: c(1),
            specular: c(5),
            ambient: c(9),
            position: [f(13), f(14), f(15)],
            direction: [f(16), f(17), f(18)],
            range: f(19),
            falloff: f(20),
            attenuation0: f(21),
            attenuation1: f(22),
            attenuation2: f(23),
            theta: f(24),
            phi: f(25),
        }
    }

    pub fn to_words(&self) -> [u32; 26] {
        let mut f = [0f32; 26];
        for (i, c) in [self.diffuse, self.specular, self.ambient].iter().enumerate() {
            f[1 + i * 4..5 + i * 4].copy_from_slice(&c.to_array());
        }
        f[13..16].copy_from_slice(&self.position);
        f[16..19].copy_from_slice(&self.direction);
        f[19] = self.range;
        f[20] = self.falloff;
        f[21] = self.attenuation0;
        f[22] = self.attenuation1;
        f[23] = self.attenuation2;
        f[24] = self.theta;
        f[25] = self.phi;
        let mut w = f.map(f32::to_bits);
        w[0] = self.kind;
        w
    }

    /// The light `SetLight` uses for an index that was never set.
    pub fn default_light() -> Self {
        Light {
            kind: LIGHT_DIRECTIONAL,
            diffuse: ColorValue::rgba(1.0, 1.0, 1.0, 0.0),
            direction: [0.0, 0.0, 1.0],
            ..Default::default()
        }
    }
}

/// A row-major 4x4 matrix as D3D stores it (`_11` first).
pub type Matrix = [f32; 16];

pub const IDENTITY: Matrix = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0];

/// `a * b` for row-vector matrices (`v * a * b`).
pub fn mat_mul(a: &Matrix, b: &Matrix) -> Matrix {
    let mut out = [0.0; 16];
    for r in 0..4 {
        for c in 0..4 {
            out[r * 4 + c] = (0..4).map(|k| a[r * 4 + k] * b[k * 4 + c]).sum();
        }
    }
    out
}

/// Inverse of a general 4x4 matrix (identity when singular).
pub fn mat_inverse(m: &Matrix) -> Matrix {
    let mut a = [[0f64; 8]; 4];
    for r in 0..4 {
        for c in 0..4 {
            a[r][c] = f64::from(m[r * 4 + c]);
        }
        a[r][4 + r] = 1.0;
    }
    for col in 0..4 {
        let pivot = (col..4).max_by(|&x, &y| a[x][col].abs().total_cmp(&a[y][col].abs())).unwrap();
        if a[pivot][col].abs() < 1e-20 {
            return IDENTITY;
        }
        a.swap(col, pivot);
        let p = a[col][col];
        for v in a[col].iter_mut() {
            *v /= p;
        }
        for r in 0..4 {
            if r != col {
                let f = a[r][col];
                for c in 0..8 {
                    a[r][c] -= f * a[col][c];
                }
            }
        }
    }
    let mut out = [0f32; 16];
    for r in 0..4 {
        for c in 0..4 {
            out[r * 4 + c] = a[r][4 + c] as f32;
        }
    }
    out
}

pub fn mat_transpose(m: &Matrix) -> Matrix {
    let mut out = [0.0; 16];
    for r in 0..4 {
        for c in 0..4 {
            out[c * 4 + r] = m[r * 4 + c];
        }
    }
    out
}

/// Unpacks a `D3DCOLOR` (0xAARRGGBB) to floats in 0..1.
pub fn color_to_floats(c: u32) -> [f32; 4] {
    let ch = |s: u32| ((c >> s) & 0xff) as f32 / 255.0;
    [ch(16), ch(8), ch(0), ch(24)]
}
