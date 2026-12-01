//! The Metal side: device and queue, compiled programs and immutable state
//! objects cached by the D3D state they implement.

use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, OnceLock};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBlendFactor, MTLBlendOperation, MTLBuffer, MTLColorWriteMask, MTLCommandQueue, MTLCompareFunction,
    MTLCreateSystemDefaultDevice, MTLDepthStencilDescriptor, MTLDepthStencilState, MTLDevice, MTLFunction,
    MTLLibrary, MTLPixelFormat, MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLResourceOptions,
    MTLSamplerAddressMode, MTLSamplerBorderColor, MTLSamplerDescriptor, MTLSamplerMinMagFilter,
    MTLSamplerMipFilter, MTLSamplerState, MTLStencilDescriptor, MTLStencilOperation, MTLTexture,
    MTLTextureDescriptor, MTLTextureType, MTLTextureUsage, MTLStorageMode, MTLVertexDescriptor, MTLVertexFormat,
    MTLVertexStepFunction,
};

use super::shadergen::{self, ProgramKey};
use super::types::*;

pub type MtlTexture = Retained<ProtocolObject<dyn MTLTexture>>;
pub type MtlBuffer = Retained<ProtocolObject<dyn MTLBuffer>>;
pub type MtlPipeline = Retained<ProtocolObject<dyn MTLRenderPipelineState>>;
pub type MtlDepthState = Retained<ProtocolObject<dyn MTLDepthStencilState>>;
pub type MtlSampler = Retained<ProtocolObject<dyn MTLSamplerState>>;
type MtlFunction = Retained<ProtocolObject<dyn MTLFunction>>;

pub const COLOR_FORMAT: MTLPixelFormat = MTLPixelFormat::BGRA8Unorm;
pub const DEPTH_FORMAT: MTLPixelFormat = MTLPixelFormat::Depth32Float_Stencil8;

/// One vertex attribute fetched from a stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VertexAttr {
    pub register: u8,
    pub format: VertexFormat,
    pub offset: u32,
    pub stream: u8,
}

/// Vertex element formats the device fetches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VertexFormat {
    Float1,
    Float2,
    Float3,
    Float4,
    /// `D3DCOLOR`: bytes B, G, R, A.
    Color,
    UByte4,
    Short2,
    Short4,
}

impl VertexFormat {
    fn metal(self) -> MTLVertexFormat {
        match self {
            VertexFormat::Float1 => MTLVertexFormat::Float,
            VertexFormat::Float2 => MTLVertexFormat::Float2,
            VertexFormat::Float3 => MTLVertexFormat::Float3,
            VertexFormat::Float4 => MTLVertexFormat::Float4,
            VertexFormat::Color => MTLVertexFormat::UChar4Normalized_BGRA,
            VertexFormat::UByte4 => MTLVertexFormat::UChar4,
            VertexFormat::Short2 => MTLVertexFormat::Short2,
            VertexFormat::Short4 => MTLVertexFormat::Short4,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct BlendKey {
    pub enable: bool,
    pub src: u8,
    pub dst: u8,
    pub op: u8,
    /// `D3DCOLORWRITEENABLE_*` bits.
    pub write_mask: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PipelineKey {
    pub program: ProgramKey,
    pub attrs: Vec<VertexAttr>,
    /// Stride of each stream the attributes read.
    pub strides: Vec<(u8, u32)>,
    pub has_color: bool,
    pub has_depth: bool,
    pub blend: BlendKey,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct DepthKey {
    pub depth_test: bool,
    pub depth_write: bool,
    pub depth_func: u8,
    pub stencil: bool,
    pub stencil_fail: u8,
    pub stencil_zfail: u8,
    pub stencil_pass: u8,
    pub stencil_func: u8,
    pub stencil_read: u32,
    pub stencil_write: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SamplerKey {
    pub min: u8,
    pub mag: u8,
    pub mip: u8,
    pub address: [u8; 3],
    pub max_anisotropy: u8,
    pub max_mip_level: u8,
    pub border: u8,
}

#[derive(Default)]
struct Caches {
    programs: HashMap<ProgramKey, (MtlFunction, MtlFunction)>,
    pipelines: HashMap<PipelineKey, MtlPipeline>,
    depth_states: HashMap<DepthKey, MtlDepthState>,
    samplers: HashMap<SamplerKey, MtlSampler>,
    clear_pipelines: HashMap<(bool, bool, u8), MtlPipeline>,
    present_pipelines: HashMap<usize, MtlPipeline>,
}

/// The Metal device shared by every D3D device of the host process.
pub struct Gpu {
    pub device: Retained<ProtocolObject<dyn MTLDevice>>,
    pub queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    utility: Retained<ProtocolObject<dyn MTLLibrary>>,
    caches: Mutex<Caches>,
}

// Metal devices, queues, libraries and immutable state objects are
// thread-safe; mutable encoders are never stored here.
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

impl Gpu {
    /// The system default Metal device, or `None` when Metal is unavailable.
    pub fn shared() -> Option<Arc<Gpu>> {
        static GPU: OnceLock<Option<Arc<Gpu>>> = OnceLock::new();
        GPU.get_or_init(|| {
            let device = MTLCreateSystemDefaultDevice()?;
            let queue = device.newCommandQueue()?;
            let utility = match device.newLibraryWithSource_options_error(&NSString::from_str(shadergen::UTILITY_SOURCE), None) {
                Ok(lib) => lib,
                Err(e) => {
                    eprintln!("d3d8: utility shaders failed to compile: {}", e.localizedDescription());
                    return None;
                }
            };
            Some(Arc::new(Gpu { device, queue, utility, caches: Mutex::new(Caches::default()) }))
        })
        .clone()
    }

    /// A 2D or cube texture.
    pub fn new_texture(
        &self,
        format: MTLPixelFormat,
        width: u32,
        height: u32,
        levels: u32,
        cube: bool,
        render_target: bool,
    ) -> Option<MtlTexture> {
        let desc = MTLTextureDescriptor::new();
        desc.setTextureType(if cube { MTLTextureType::TypeCube } else { MTLTextureType::Type2D });
        desc.setPixelFormat(format);
        unsafe {
            desc.setWidth(width as usize);
            desc.setHeight(height as usize);
            desc.setMipmapLevelCount(levels as usize);
        }
        let depth = format == DEPTH_FORMAT;
        desc.setStorageMode(if depth { MTLStorageMode::Private } else { MTLStorageMode::Shared });
        let mut usage = MTLTextureUsage::ShaderRead;
        if render_target || depth {
            usage |= MTLTextureUsage::RenderTarget;
        }
        if render_target {
            // Render targets are read back by the CPU (the engine locks the
            // back buffer every frame); a compressed layout makes every
            // read-back decompress the whole surface.
            desc.setAllowGPUOptimizedContents(false);
        }
        desc.setUsage(usage);
        self.device.newTextureWithDescriptor(&desc)
    }

    /// A shared buffer holding a copy of `data` (at least 16 bytes long).
    pub fn new_buffer_with(&self, data: &[u8]) -> Option<MtlBuffer> {
        if data.is_empty() {
            return self.new_buffer(16);
        }
        let ptr = NonNull::new(data.as_ptr() as *mut std::ffi::c_void)?;
        unsafe { self.device.newBufferWithBytes_length_options(ptr, data.len(), MTLResourceOptions::StorageModeShared) }
    }

    pub fn new_buffer(&self, len: usize) -> Option<MtlBuffer> {
        self.device.newBufferWithLength_options(len.max(16), MTLResourceOptions::StorageModeShared)
    }

    fn program(&self, caches: &mut Caches, key: &ProgramKey) -> Result<(MtlFunction, MtlFunction), String> {
        if let Some(p) = caches.programs.get(key) {
            return Ok(p.clone());
        }
        let source = shadergen::generate(key);
        let library = self
            .device
            .newLibraryWithSource_options_error(&NSString::from_str(&source), None)
            .map_err(|e| format!("{}\n--- source ---\n{source}", e.localizedDescription()))?;
        let vs = library.newFunctionWithName(&NSString::from_str("vs_main")).ok_or("vs_main missing")?;
        let fs = library.newFunctionWithName(&NSString::from_str("fs_main")).ok_or("fs_main missing")?;
        caches.programs.insert(key.clone(), (vs.clone(), fs.clone()));
        Ok((vs, fs))
    }

    /// The render pipeline for `key`, compiled on first use.
    pub fn pipeline(&self, key: &PipelineKey) -> Result<MtlPipeline, String> {
        let mut caches = self.caches.lock().unwrap();
        if let Some(p) = caches.pipelines.get(key) {
            return Ok(p.clone());
        }
        let (vs, fs) = self.program(&mut caches, &key.program)?;
        let desc = MTLRenderPipelineDescriptor::new();
        desc.setVertexFunction(Some(&vs));
        desc.setFragmentFunction(Some(&fs));
        let vd = MTLVertexDescriptor::vertexDescriptor();
        for a in &key.attrs {
            let attr = unsafe { vd.attributes().objectAtIndexedSubscript(a.register as usize) };
            attr.setFormat(a.format.metal());
            unsafe {
                attr.setOffset(a.offset as usize);
                attr.setBufferIndex(a.stream as usize);
            }
        }
        if key.attrs.is_empty() {
            // The program declares one attribute even without inputs.
            let attr = unsafe { vd.attributes().objectAtIndexedSubscript(0) };
            attr.setFormat(MTLVertexFormat::Float4);
            unsafe { attr.setBufferIndex(0) };
        }
        for &(stream, stride) in &key.strides {
            let layout = unsafe { vd.layouts().objectAtIndexedSubscript(stream as usize) };
            if stride == 0 {
                layout.setStepFunction(MTLVertexStepFunction::Constant);
                unsafe { layout.setStepRate(0) };
                unsafe { layout.setStride(16) };
            } else {
                unsafe { layout.setStride(stride.next_multiple_of(4) as usize) };
            }
        }
        desc.setVertexDescriptor(Some(&vd));
        let ca = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
        if key.has_color {
            ca.setPixelFormat(COLOR_FORMAT);
            let b = key.blend;
            ca.setBlendingEnabled(b.enable);
            if b.enable {
                let (src, dst) = blend_factors(u32::from(b.src), u32::from(b.dst));
                ca.setSourceRGBBlendFactor(src);
                ca.setDestinationRGBBlendFactor(dst);
                ca.setSourceAlphaBlendFactor(alpha_factor(src));
                ca.setDestinationAlphaBlendFactor(alpha_factor(dst));
                let op = blend_op(u32::from(b.op));
                ca.setRgbBlendOperation(op);
                ca.setAlphaBlendOperation(op);
            }
            ca.setWriteMask(write_mask(b.write_mask));
        }
        if key.has_depth {
            desc.setDepthAttachmentPixelFormat(DEPTH_FORMAT);
            desc.setStencilAttachmentPixelFormat(DEPTH_FORMAT);
        }
        let pso = self.device.newRenderPipelineStateWithDescriptor_error(&desc).map_err(|e| e.localizedDescription().to_string())?;
        caches.pipelines.insert(key.clone(), pso.clone());
        Ok(pso)
    }

    pub fn depth_state(&self, key: &DepthKey) -> MtlDepthState {
        let mut caches = self.caches.lock().unwrap();
        if let Some(s) = caches.depth_states.get(key) {
            return s.clone();
        }
        let desc = MTLDepthStencilDescriptor::new();
        desc.setDepthCompareFunction(if key.depth_test { compare(u32::from(key.depth_func)) } else { MTLCompareFunction::Always });
        desc.setDepthWriteEnabled(key.depth_test && key.depth_write);
        if key.stencil {
            let sd = MTLStencilDescriptor::new();
            sd.setStencilCompareFunction(compare(u32::from(key.stencil_func)));
            sd.setStencilFailureOperation(stencil_op(u32::from(key.stencil_fail)));
            sd.setDepthFailureOperation(stencil_op(u32::from(key.stencil_zfail)));
            sd.setDepthStencilPassOperation(stencil_op(u32::from(key.stencil_pass)));
            sd.setReadMask(key.stencil_read & 0xff);
            sd.setWriteMask(key.stencil_write & 0xff);
            desc.setFrontFaceStencil(Some(&sd));
            desc.setBackFaceStencil(Some(&sd));
        }
        let state = self.device.newDepthStencilStateWithDescriptor(&desc).expect("depth stencil state");
        caches.depth_states.insert(*key, state.clone());
        state
    }

    pub fn sampler(&self, key: &SamplerKey) -> MtlSampler {
        let mut caches = self.caches.lock().unwrap();
        if let Some(s) = caches.samplers.get(key) {
            return s.clone();
        }
        let desc = MTLSamplerDescriptor::new();
        let filter = |f: u8| if u32::from(f) == TEXF_POINT || f == 0 { MTLSamplerMinMagFilter::Nearest } else { MTLSamplerMinMagFilter::Linear };
        desc.setMinFilter(filter(key.min));
        desc.setMagFilter(filter(key.mag));
        desc.setMipFilter(match u32::from(key.mip) {
            TEXF_NONE => MTLSamplerMipFilter::NotMipmapped,
            TEXF_POINT => MTLSamplerMipFilter::Nearest,
            _ => MTLSamplerMipFilter::Linear,
        });
        if u32::from(key.min) == TEXF_ANISOTROPIC || u32::from(key.mag) == TEXF_ANISOTROPIC {
            desc.setMaxAnisotropy(key.max_anisotropy.clamp(1, 16) as usize);
        }
        let addr = |a: u8| match u32::from(a) {
            TADDRESS_MIRROR => MTLSamplerAddressMode::MirrorRepeat,
            TADDRESS_CLAMP => MTLSamplerAddressMode::ClampToEdge,
            TADDRESS_BORDER => MTLSamplerAddressMode::ClampToBorderColor,
            TADDRESS_MIRRORONCE => MTLSamplerAddressMode::MirrorClampToEdge,
            _ => MTLSamplerAddressMode::Repeat,
        };
        desc.setSAddressMode(addr(key.address[0]));
        desc.setTAddressMode(addr(key.address[1]));
        desc.setRAddressMode(addr(key.address[2]));
        desc.setBorderColor(match key.border {
            1 => MTLSamplerBorderColor::OpaqueBlack,
            2 => MTLSamplerBorderColor::OpaqueWhite,
            _ => MTLSamplerBorderColor::TransparentBlack,
        });
        desc.setLodMinClamp(f32::from(key.max_mip_level));
        let state = self.device.newSamplerStateWithDescriptor(&desc).expect("sampler state");
        caches.samplers.insert(*key, state.clone());
        state
    }

    /// Pipeline drawing the full-target quad of `Clear`.
    pub fn clear_pipeline(&self, has_color: bool, has_depth: bool, mask: u8) -> MtlPipeline {
        let mut caches = self.caches.lock().unwrap();
        if let Some(p) = caches.clear_pipelines.get(&(has_color, has_depth, mask)) {
            return p.clone();
        }
        let desc = MTLRenderPipelineDescriptor::new();
        let vs = self.utility.newFunctionWithName(&NSString::from_str("clear_vs")).unwrap();
        let fs = self.utility.newFunctionWithName(&NSString::from_str("clear_fs")).unwrap();
        desc.setVertexFunction(Some(&vs));
        desc.setFragmentFunction(Some(&fs));
        if has_color {
            let ca = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
            ca.setPixelFormat(COLOR_FORMAT);
            ca.setWriteMask(write_mask(mask));
        }
        if has_depth {
            desc.setDepthAttachmentPixelFormat(DEPTH_FORMAT);
            desc.setStencilAttachmentPixelFormat(DEPTH_FORMAT);
        }
        let pso = self.device.newRenderPipelineStateWithDescriptor_error(&desc).expect("clear pipeline");
        caches.clear_pipelines.insert((has_color, has_depth, mask), pso.clone());
        pso
    }

    /// Pipeline copying the back buffer to a drawable of `format`.
    pub fn present_pipeline(&self, format: MTLPixelFormat) -> MtlPipeline {
        let mut caches = self.caches.lock().unwrap();
        if let Some(p) = caches.present_pipelines.get(&(format.0 as usize)) {
            return p.clone();
        }
        let desc = MTLRenderPipelineDescriptor::new();
        let vs = self.utility.newFunctionWithName(&NSString::from_str("present_vs")).unwrap();
        let fs = self.utility.newFunctionWithName(&NSString::from_str("present_fs")).unwrap();
        desc.setVertexFunction(Some(&vs));
        desc.setFragmentFunction(Some(&fs));
        let ca = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
        ca.setPixelFormat(format);
        let pso = self.device.newRenderPipelineStateWithDescriptor_error(&desc).expect("present pipeline");
        caches.present_pipelines.insert(format.0 as usize, pso.clone());
        pso
    }
}

pub fn compare(func: u32) -> MTLCompareFunction {
    match func {
        CMP_NEVER => MTLCompareFunction::Never,
        CMP_LESS => MTLCompareFunction::Less,
        CMP_EQUAL => MTLCompareFunction::Equal,
        CMP_LESSEQUAL => MTLCompareFunction::LessEqual,
        CMP_GREATER => MTLCompareFunction::Greater,
        CMP_NOTEQUAL => MTLCompareFunction::NotEqual,
        CMP_GREATEREQUAL => MTLCompareFunction::GreaterEqual,
        _ => MTLCompareFunction::Always,
    }
}

fn stencil_op(op: u32) -> MTLStencilOperation {
    match op {
        STENCILOP_ZERO => MTLStencilOperation::Zero,
        STENCILOP_REPLACE => MTLStencilOperation::Replace,
        STENCILOP_INCRSAT => MTLStencilOperation::IncrementClamp,
        STENCILOP_DECRSAT => MTLStencilOperation::DecrementClamp,
        STENCILOP_INVERT => MTLStencilOperation::Invert,
        STENCILOP_INCR => MTLStencilOperation::IncrementWrap,
        STENCILOP_DECR => MTLStencilOperation::DecrementWrap,
        _ => MTLStencilOperation::Keep,
    }
}

fn blend_factor(f: u32) -> MTLBlendFactor {
    match f {
        blend::ZERO => MTLBlendFactor::Zero,
        blend::SRCCOLOR => MTLBlendFactor::SourceColor,
        blend::INVSRCCOLOR => MTLBlendFactor::OneMinusSourceColor,
        blend::SRCALPHA => MTLBlendFactor::SourceAlpha,
        blend::INVSRCALPHA => MTLBlendFactor::OneMinusSourceAlpha,
        blend::DESTALPHA => MTLBlendFactor::DestinationAlpha,
        blend::INVDESTALPHA => MTLBlendFactor::OneMinusDestinationAlpha,
        blend::DESTCOLOR => MTLBlendFactor::DestinationColor,
        blend::INVDESTCOLOR => MTLBlendFactor::OneMinusDestinationColor,
        blend::SRCALPHASAT => MTLBlendFactor::SourceAlphaSaturated,
        _ => MTLBlendFactor::One,
    }
}

/// Source and destination factors, resolving the `BOTH*` shorthands.
pub fn blend_factors(src: u32, dst: u32) -> (MTLBlendFactor, MTLBlendFactor) {
    match src {
        blend::BOTHSRCALPHA => (MTLBlendFactor::SourceAlpha, MTLBlendFactor::OneMinusSourceAlpha),
        blend::BOTHINVSRCALPHA => (MTLBlendFactor::OneMinusSourceAlpha, MTLBlendFactor::SourceAlpha),
        _ => (blend_factor(src), blend_factor(dst)),
    }
}

/// The factor D3D applies to alpha for a colour factor.
fn alpha_factor(f: MTLBlendFactor) -> MTLBlendFactor {
    match f {
        MTLBlendFactor::SourceColor => MTLBlendFactor::SourceAlpha,
        MTLBlendFactor::OneMinusSourceColor => MTLBlendFactor::OneMinusSourceAlpha,
        MTLBlendFactor::DestinationColor => MTLBlendFactor::DestinationAlpha,
        MTLBlendFactor::OneMinusDestinationColor => MTLBlendFactor::OneMinusDestinationAlpha,
        MTLBlendFactor::SourceAlphaSaturated => MTLBlendFactor::One,
        other => other,
    }
}

fn blend_op(op: u32) -> MTLBlendOperation {
    match op {
        BLENDOP_SUBTRACT => MTLBlendOperation::Subtract,
        BLENDOP_REVSUBTRACT => MTLBlendOperation::ReverseSubtract,
        BLENDOP_MIN => MTLBlendOperation::Min,
        BLENDOP_MAX => MTLBlendOperation::Max,
        _ => MTLBlendOperation::Add,
    }
}

fn write_mask(d3d: u8) -> MTLColorWriteMask {
    let mut m = MTLColorWriteMask::None;
    if d3d & 1 != 0 {
        m |= MTLColorWriteMask::Red;
    }
    if d3d & 2 != 0 {
        m |= MTLColorWriteMask::Green;
    }
    if d3d & 4 != 0 {
        m |= MTLColorWriteMask::Blue;
    }
    if d3d & 8 != 0 {
        m |= MTLColorWriteMask::Alpha;
    }
    m
}
