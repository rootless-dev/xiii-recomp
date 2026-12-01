//! `IDirect3DDevice8` as a host object: render state, resources bound to
//! the pipeline, draw submission to Metal and presentation.
//!
//! All D3D state lives in `State`; a draw turns the relevant part of it
//! into a `ProgramKey`/`PipelineKey` (cached compiled Metal objects) plus
//! uniform arrays, binds vertex data and issues the Metal draw. Work is
//! recorded into one command buffer per frame, committed by `Present`
//! (or whenever the CPU needs GPU results).

use std::collections::{HashMap, VecDeque};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, Weak};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLBuffer, MTLClearColor, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder, MTLCommandQueue,
    MTLCullMode, MTLDrawable, MTLIndexType, MTLLoadAction, MTLPrimitiveType, MTLRenderCommandEncoder,
    MTLRenderPassDescriptor, MTLScissorRect, MTLStoreAction, MTLTexture, MTLTriangleFillMode, MTLViewport, MTLWinding,
};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};

use super::format::FormatInfo;
use super::gpu::{BlendKey, DepthKey, Gpu, MtlBuffer, PipelineKey, SamplerKey, VertexAttr, VertexFormat};
use super::resources::{Buffer, BufferKind, Image, ImageKind, SurfaceRef, write_buffer};
use super::shadergen::{self, FixedVertexKey, FragmentKey, ProgramKey, ShaderBody, StageKey, TexCoordKey, TexKind, VertexProgram, fsu, vsu};
use super::types::*;
use super::vs::{self, Declaration, ElementType};
use super::{log_once, notify_present, present_layer};
use crate::win32::Process;

type CommandBuffer = Retained<ProtocolObject<dyn MTLCommandBuffer>>;
type RenderEncoder = Retained<ProtocolObject<dyn MTLRenderCommandEncoder>>;

const RING_CHUNK: usize = 8 << 20;
const MAX_IN_FLIGHT: usize = 3;
/// Depth units per `D3DRS_ZBIAS` step.
const ZBIAS_UNIT: f32 = 1.0 / 65536.0;

/// A vertex shader object: a declaration and an optional vs.1.x function.
pub struct VertexShader {
    pub declaration: Declaration,
    pub declaration_tokens: Vec<u32>,
    pub function: Option<Vec<u32>>,
    pub body: Option<ShaderBody>,
}

/// All state set through the device.
#[derive(Clone)]
pub struct State {
    pub rs: Vec<u32>,
    pub tss: [[u32; tss::COUNT]; 8],
    pub world: Matrix,
    pub view: Matrix,
    pub projection: Matrix,
    pub texture_matrix: [Matrix; 8],
    pub lights: HashMap<u32, (Light, bool)>,
    pub material: Material,
    pub viewport: Viewport,
    pub clip_planes: [[f32; 4]; 6],
    pub textures: [Option<Arc<Image>>; 8],
    pub streams: [Option<(Arc<Buffer>, u32)>; 16],
    pub indices: Option<Arc<Buffer>>,
    pub base_vertex: u32,
    pub vertex_shader: u32,
    pub pixel_shader: u32,
    pub vs_constants: Vec<[f32; 4]>,
    pub ps_constants: [[f32; 4]; 8],
    pub palette: u32,
}

fn f(v: f32) -> u32 {
    v.to_bits()
}

impl State {
    pub fn new(depth: bool, viewport: Viewport) -> State {
        let mut rs = vec![0u32; rs::COUNT];
        let defaults: &[(u32, u32)] = &[
            (rs::ZENABLE, u32::from(depth)),
            (rs::FILLMODE, FILL_SOLID),
            (rs::SHADEMODE, 2),
            (rs::ZWRITEENABLE, 1),
            (rs::LASTPIXEL, 1),
            (rs::SRCBLEND, blend::ONE),
            (rs::DESTBLEND, blend::ZERO),
            (rs::CULLMODE, CULL_CCW),
            (rs::ZFUNC, CMP_LESSEQUAL),
            (rs::ALPHAFUNC, CMP_ALWAYS),
            (rs::FOGEND, f(1.0)),
            (rs::FOGDENSITY, f(1.0)),
            (rs::STENCILFAIL, STENCILOP_KEEP),
            (rs::STENCILZFAIL, STENCILOP_KEEP),
            (rs::STENCILPASS, STENCILOP_KEEP),
            (rs::STENCILFUNC, CMP_ALWAYS),
            (rs::STENCILMASK, u32::MAX),
            (rs::STENCILWRITEMASK, u32::MAX),
            (rs::TEXTUREFACTOR, u32::MAX),
            (rs::CLIPPING, 1),
            (rs::LIGHTING, 1),
            (rs::COLORVERTEX, 1),
            (rs::LOCALVIEWER, 1),
            (rs::DIFFUSEMATERIALSOURCE, MCS_COLOR1),
            (rs::SPECULARMATERIALSOURCE, MCS_COLOR2),
            (rs::POINTSIZE, f(1.0)),
            (rs::POINTSIZE_MIN, f(0.0)),
            (rs::POINTSCALE_A, f(1.0)),
            (rs::MULTISAMPLEANTIALIAS, 1),
            (rs::MULTISAMPLEMASK, u32::MAX),
            (rs::POINTSIZE_MAX, f(64.0)),
            (rs::COLORWRITEENABLE, 0xf),
            (rs::BLENDOP, BLENDOP_ADD),
        ];
        for &(k, v) in defaults {
            rs[k as usize] = v;
        }
        let mut tss_all = [[0u32; tss::COUNT]; 8];
        for (i, t) in tss_all.iter_mut().enumerate() {
            t[tss::COLOROP as usize] = if i == 0 { top::MODULATE } else { top::DISABLE };
            t[tss::COLORARG1 as usize] = ta::TEXTURE;
            t[tss::COLORARG2 as usize] = ta::CURRENT;
            t[tss::ALPHAOP as usize] = if i == 0 { top::SELECTARG1 } else { top::DISABLE };
            t[tss::ALPHAARG1 as usize] = ta::TEXTURE;
            t[tss::ALPHAARG2 as usize] = ta::CURRENT;
            t[tss::TEXCOORDINDEX as usize] = i as u32;
            t[tss::ADDRESSU as usize] = TADDRESS_WRAP;
            t[tss::ADDRESSV as usize] = TADDRESS_WRAP;
            t[tss::ADDRESSW as usize] = TADDRESS_WRAP;
            t[tss::MAGFILTER as usize] = TEXF_POINT;
            t[tss::MINFILTER as usize] = TEXF_POINT;
            t[tss::MIPFILTER as usize] = TEXF_NONE;
            t[tss::MAXANISOTROPY as usize] = 1;
            t[tss::COLORARG0 as usize] = ta::CURRENT;
            t[tss::ALPHAARG0 as usize] = ta::CURRENT;
            t[tss::RESULTARG as usize] = ta::CURRENT;
        }
        State {
            rs,
            tss: tss_all,
            world: IDENTITY,
            view: IDENTITY,
            projection: IDENTITY,
            texture_matrix: [IDENTITY; 8],
            lights: HashMap::new(),
            material: Material::default(),
            viewport,
            clip_planes: [[0.0; 4]; 6],
            textures: Default::default(),
            streams: Default::default(),
            indices: None,
            base_vertex: 0,
            vertex_shader: 0,
            pixel_shader: 0,
            vs_constants: vec![[0.0; 4]; vs::CONSTANTS],
            ps_constants: [[0.0; 4]; 8],
            palette: 0,
        }
    }

    fn rsf(&self, state: u32) -> f32 {
        f32::from_bits(self.rs[state as usize])
    }

    fn ts(&self, stage: usize, kind: u32) -> u32 {
        self.tss[stage][kind as usize]
    }
}

/// Per-frame upload memory for dynamic and user vertex/index data.
#[derive(Default)]
struct Ring {
    current: Option<(MtlBuffer, usize, usize)>,
    used: Vec<MtlBuffer>,
    free: Vec<MtlBuffer>,
}

impl Ring {
    /// Copies `data` into upload memory; returns the buffer and offset.
    fn push(&mut self, gpu: &Gpu, data: &[u8]) -> Option<(MtlBuffer, usize)> {
        let len = data.len().max(4);
        let fits = self.current.as_ref().is_some_and(|(_, used, cap)| used.next_multiple_of(256) + len <= *cap);
        if !fits {
            if let Some((buf, _, _)) = self.current.take() {
                self.used.push(buf);
            }
            let cap = RING_CHUNK.max(len.next_power_of_two());
            let buf = match self.free.iter().position(|b| b.length() >= cap) {
                Some(i) => self.free.swap_remove(i),
                None => gpu.new_buffer(cap)?,
            };
            let cap = buf.length();
            self.current = Some((buf, 0, cap));
        }
        let (buf, used, _) = self.current.as_mut().unwrap();
        let off = used.next_multiple_of(256);
        write_buffer(buf, off, data);
        *used = off + len;
        Some((buf.clone(), off))
    }

    /// Hands the chunks used so far to a committed command buffer.
    fn take_used(&mut self) -> Vec<MtlBuffer> {
        if let Some((buf, _, _)) = self.current.take() {
            self.used.push(buf);
        }
        std::mem::take(&mut self.used)
    }
}

/// How a draw finds its vertices.
enum DrawInput<'a> {
    Stream { start: u32 },
    Indexed { min: u32, num: u32, start_index: u32 },
    User { data: &'a [u8], stride: u32 },
    UserIndexed { data: &'a [u8], stride: u32, indices: &'a [u8], index32: bool, min: u32, num: u32 },
}

/// Vertex input layout of the current vertex shader or FVF.
struct Layout {
    attrs: Vec<VertexAttr>,
    inputs: u32,
    streams: Vec<u8>,
    pretransformed: bool,
    tex_dims: [u8; 8],
    psize: bool,
    shader: Option<Arc<VertexShader>>,
}

fn element_format(kind: ElementType) -> VertexFormat {
    match kind {
        ElementType::Float1 => VertexFormat::Float1,
        ElementType::Float2 => VertexFormat::Float2,
        ElementType::Float3 => VertexFormat::Float3,
        ElementType::Float4 => VertexFormat::Float4,
        ElementType::Color => VertexFormat::Color,
        ElementType::UByte4 => VertexFormat::UByte4,
        ElementType::Short2 => VertexFormat::Short2,
        ElementType::Short4 => VertexFormat::Short4,
    }
}

/// Attributes of an FVF and the vertex size.
fn fvf_layout(fvf: u32) -> (Vec<VertexAttr>, u32, [u8; 8]) {
    let mut attrs = Vec::new();
    let mut off = 0u32;
    let mut push = |reg: u32, format: VertexFormat, size: u32, off: &mut u32| {
        attrs.push(VertexAttr { register: reg as u8, format, offset: *off, stream: 0 });
        *off += size;
    };
    match fvf & fvf::POSITION_MASK {
        fvf::XYZ => push(shadergen::REG_POSITION, VertexFormat::Float3, 12, &mut off),
        fvf::XYZRHW => push(shadergen::REG_POSITION, VertexFormat::Float4, 16, &mut off),
        p @ fvf::XYZB1..=fvf::XYZB5 => {
            push(shadergen::REG_POSITION, VertexFormat::Float3, 12, &mut off);
            let betas = (p - fvf::XYZ) / 2;
            let format = match betas {
                1 => VertexFormat::Float1,
                2 => VertexFormat::Float2,
                3 => VertexFormat::Float3,
                _ => VertexFormat::Float4,
            };
            push(shadergen::REG_BLENDWEIGHT, format, 4 * betas, &mut off);
        }
        _ => {}
    }
    if fvf & fvf::NORMAL != 0 {
        push(shadergen::REG_NORMAL, VertexFormat::Float3, 12, &mut off);
    }
    if fvf & fvf::PSIZE != 0 {
        push(shadergen::REG_PSIZE, VertexFormat::Float1, 4, &mut off);
    }
    if fvf & fvf::DIFFUSE != 0 {
        push(shadergen::REG_DIFFUSE, VertexFormat::Color, 4, &mut off);
    }
    if fvf & fvf::SPECULAR != 0 {
        push(shadergen::REG_SPECULAR, VertexFormat::Color, 4, &mut off);
    }
    let mut dims = [0u8; 8];
    let count = ((fvf & fvf::TEXCOUNT_MASK) >> fvf::TEXCOUNT_SHIFT).min(8);
    for i in 0..count {
        let (format, n) = match (fvf >> (16 + 2 * i)) & 3 {
            0 => (VertexFormat::Float2, 2),
            1 => (VertexFormat::Float3, 3),
            2 => (VertexFormat::Float4, 4),
            _ => (VertexFormat::Float1, 1),
        };
        dims[i as usize] = n;
        push(shadergen::REG_TEXCOORD0 + i, format, 4 * u32::from(n), &mut off);
    }
    (attrs, off, dims)
}

struct Inner {
    params: PresentParameters,
    window: u32,
    back_buffer: Arc<Image>,
    auto_depth: Option<Arc<Image>>,
    rt: SurfaceRef,
    ds: Option<SurfaceRef>,
    st: State,
    vertex_shaders: HashMap<u32, Arc<VertexShader>>,
    pixel_shaders: HashMap<u32, Vec<u32>>,
    next_handle: u32,
    cmd: Option<CommandBuffer>,
    enc: Option<RenderEncoder>,
    ring: Ring,
    in_flight: VecDeque<(CommandBuffer, Vec<MtlBuffer>)>,
    gamma: Vec<u16>,
    in_scene: bool,
    clip_status: [u32; 2],
    palettes: HashMap<u32, Vec<u8>>,
    frames: u64,
    draws: u64,
}

/// A Direct3D 8 device.
pub struct Device {
    pub gpu: Arc<Gpu>,
    pub process: Arc<Process>,
    pub creation: (u32, u32, u32, u32),
    weak: Weak<Device>,
    inner: Mutex<Inner>,
}

// The Metal objects inside are only used under the mutex.
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

impl Device {
    /// Creates a device rendering to an offscreen back buffer that
    /// `present` shows in the `CAMetalLayer` attached to the device window.
    pub fn new(
        gpu: Arc<Gpu>,
        process: Arc<Process>,
        params: &PresentParameters,
        focus_window: u32,
        behavior: u32,
    ) -> Result<Arc<Device>, HResult> {
        let mut params = *params;
        if params.back_buffer_width == 0 || params.back_buffer_height == 0 {
            params.back_buffer_width = 640;
            params.back_buffer_height = 480;
        }
        if params.back_buffer_format == fmt::UNKNOWN {
            params.back_buffer_format = fmt::X8R8G8B8;
        }
        params.back_buffer_count = params.back_buffer_count.max(1);
        let window = if params.device_window != 0 { params.device_window } else { focus_window };
        let mut error = None;
        let device = Arc::new_cyclic(|weak: &Weak<Device>| {
            let built = Self::surfaces(weak, &gpu, &process, &params);
            let (back_buffer, auto_depth) = match built {
                Ok(b) => b,
                Err(e) => {
                    error = Some(e);
                    let bb = Image::new(weak, &gpu, &process, ImageKind::Surface, 1, 1, 1, USAGE_RENDERTARGET, fmt::X8R8G8B8, POOL_DEFAULT)
                        .expect("fallback surface");
                    (bb, None)
                }
            };
            let viewport = Viewport { x: 0, y: 0, width: back_buffer.width, height: back_buffer.height, min_z: 0.0, max_z: 1.0 };
            let mut gamma = vec![0u16; 768];
            for (i, g) in gamma.iter_mut().enumerate() {
                *g = ((i % 256) * 257) as u16;
            }
            Device {
                gpu: gpu.clone(),
                process: process.clone(),
                creation: (0, DEVTYPE_HAL, focus_window, behavior),
                weak: weak.clone(),
                inner: Mutex::new(Inner {
                    params,
                    window,
                    rt: SurfaceRef::whole(back_buffer.clone()),
                    ds: auto_depth.clone().map(SurfaceRef::whole),
                    st: State::new(auto_depth.is_some(), viewport),
                    back_buffer,
                    auto_depth,
                    vertex_shaders: HashMap::new(),
                    pixel_shaders: HashMap::new(),
                    next_handle: 1,
                    cmd: None,
                    enc: None,
                    ring: Ring::default(),
                    in_flight: VecDeque::new(),
                    gamma,
                    in_scene: false,
                    clip_status: [0, 0],
                    palettes: HashMap::new(),
                    frames: 0,
                    draws: 0,
                }),
            }
        });
        match error {
            Some(e) => Err(e),
            None => Ok(device),
        }
    }

    fn surfaces(
        weak: &Weak<Device>,
        gpu: &Arc<Gpu>,
        process: &Arc<Process>,
        params: &PresentParameters,
    ) -> Result<(Arc<Image>, Option<Arc<Image>>), HResult> {
        let (w, h) = (params.back_buffer_width, params.back_buffer_height);
        if FormatInfo::of(params.back_buffer_format).is_none_or(|f| f.is_depth() || f.is_block()) {
            return Err(D3DERR_INVALIDCALL);
        }
        let back = Image::new(weak, gpu, process, ImageKind::Surface, w, h, 1, USAGE_RENDERTARGET, params.back_buffer_format, POOL_DEFAULT)?;
        let depth = if params.enable_auto_depth_stencil != 0 {
            Some(Image::new(weak, gpu, process, ImageKind::Surface, w, h, 1, USAGE_DEPTHSTENCIL, params.auto_depth_stencil_format, POOL_DEFAULT)?)
        } else {
            None
        };
        Ok((back, depth))
    }

    pub fn params(&self) -> PresentParameters {
        self.inner.lock().unwrap().params
    }

    /// Frames presented and draws issued so far.
    #[allow(dead_code)]
    pub fn stats(&self) -> (u64, u64) {
        let inner = self.inner.lock().unwrap();
        (inner.frames, inner.draws)
    }

    // ------------------------------------------------------------ resources

    #[allow(clippy::too_many_arguments)]
    pub fn create_image(&self, kind: ImageKind, width: u32, height: u32, levels: u32, usage: u32, format: u32, pool: u32) -> Result<Arc<Image>, HResult> {
        Image::new(&self.weak, &self.gpu, &self.process, kind, width, height, levels, usage, format, pool)
    }

    pub fn create_buffer(&self, kind: BufferKind, length: u32, usage: u32, format: u32, pool: u32) -> Result<Arc<Buffer>, HResult> {
        Buffer::new(&self.gpu, &self.process, kind, length, usage, format, pool)
    }

    pub fn back_buffer(&self) -> Arc<Image> {
        self.inner.lock().unwrap().back_buffer.clone()
    }

    pub fn render_target(&self) -> SurfaceRef {
        self.inner.lock().unwrap().rt.clone()
    }

    pub fn depth_stencil(&self) -> Option<SurfaceRef> {
        self.inner.lock().unwrap().ds.clone()
    }

    pub fn set_render_target(&self, rt: Option<SurfaceRef>, ds: Option<SurfaceRef>) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        if let Some(rt) = &rt
            && rt.image.usage & USAGE_RENDERTARGET == 0
        {
            return D3DERR_INVALIDCALL;
        }
        if let Some(ds) = &ds
            && !ds.image.info.is_depth()
        {
            return D3DERR_INVALIDCALL;
        }
        Self::end_encoder(&mut inner);
        if let Some(rt) = rt {
            inner.rt = rt;
        }
        inner.ds = ds;
        let (w, h) = inner.rt.size();
        inner.st.viewport = Viewport { x: 0, y: 0, width: w, height: h, min_z: 0.0, max_z: 1.0 };
        D3D_OK
    }

    // ---------------------------------------------------------------- state

    pub fn with_state<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut self.inner.lock().unwrap().st)
    }

    pub fn set_render_state(&self, state: u32, value: u32) -> HResult {
        if state as usize >= rs::COUNT {
            return D3DERR_INVALIDCALL;
        }
        match state {
            rs::CLIPPLANEENABLE if value != 0 => log_once("D3DRS_CLIPPLANEENABLE (user clip planes)"),
            rs::VERTEXBLEND if value != 0 => log_once("D3DRS_VERTEXBLEND (vertex blending)"),
            rs::FILLMODE if value == FILL_POINT => log_once("D3DFILL_POINT"),
            rs::LINEPATTERN if value != 0 => log_once("D3DRS_LINEPATTERN"),
            rs::INDEXEDVERTEXBLENDENABLE if value != 0 => log_once("D3DRS_INDEXEDVERTEXBLENDENABLE"),
            _ => {}
        }
        self.inner.lock().unwrap().st.rs[state as usize] = value;
        D3D_OK
    }

    pub fn render_state(&self, state: u32) -> Option<u32> {
        self.inner.lock().unwrap().st.rs.get(state as usize).copied()
    }

    pub fn set_texture_stage_state(&self, stage: u32, kind: u32, value: u32) -> HResult {
        if stage >= 8 || kind as usize >= tss::COUNT {
            return D3DERR_INVALIDCALL;
        }
        self.inner.lock().unwrap().st.tss[stage as usize][kind as usize] = value;
        D3D_OK
    }

    pub fn texture_stage_state(&self, stage: u32, kind: u32) -> Option<u32> {
        if stage >= 8 || kind as usize >= tss::COUNT {
            return None;
        }
        Some(self.inner.lock().unwrap().st.tss[stage as usize][kind as usize])
    }

    fn transform_slot(st: &mut State, kind: u32) -> Option<&mut Matrix> {
        match kind {
            TS_VIEW => Some(&mut st.view),
            TS_PROJECTION => Some(&mut st.projection),
            TS_WORLD => Some(&mut st.world),
            k if (TS_TEXTURE0..TS_TEXTURE0 + 8).contains(&k) => Some(&mut st.texture_matrix[(k - TS_TEXTURE0) as usize]),
            k if (TS_WORLD + 1..TS_WORLD + 256).contains(&k) => {
                log_once("D3DTS_WORLDMATRIX(n>0) (vertex blending matrices)");
                None
            }
            _ => None,
        }
    }

    pub fn set_transform(&self, kind: u32, m: &Matrix) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        match Self::transform_slot(&mut inner.st, kind) {
            Some(slot) => *slot = *m,
            None => return if kind > TS_WORLD && kind < TS_WORLD + 256 { D3D_OK } else { D3DERR_INVALIDCALL },
        }
        D3D_OK
    }

    pub fn transform(&self, kind: u32) -> Option<Matrix> {
        let mut inner = self.inner.lock().unwrap();
        if kind > TS_WORLD && kind < TS_WORLD + 256 {
            return Some(IDENTITY);
        }
        Self::transform_slot(&mut inner.st, kind).map(|m| *m)
    }

    pub fn multiply_transform(&self, kind: u32, m: &Matrix) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        match Self::transform_slot(&mut inner.st, kind) {
            Some(slot) => {
                *slot = mat_mul(m, slot);
                D3D_OK
            }
            None => D3DERR_INVALIDCALL,
        }
    }

    pub fn set_viewport(&self, vp: Viewport) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        let (w, h) = inner.rt.size();
        if vp.width == 0 || vp.height == 0 || vp.x + vp.width > w || vp.y + vp.height > h {
            eprintln!("d3d8: SetViewport {vp:?} rejected: render target {w}x{h}, back buffer {}x{}", inner.back_buffer.width, inner.back_buffer.height);
            return D3DERR_INVALIDCALL;
        }
        inner.st.viewport = vp;
        D3D_OK
    }

    pub fn viewport(&self) -> Viewport {
        self.inner.lock().unwrap().st.viewport
    }

    pub fn set_material(&self, m: Material) {
        self.inner.lock().unwrap().st.material = m;
    }

    pub fn material(&self) -> Material {
        self.inner.lock().unwrap().st.material
    }

    pub fn set_light(&self, index: u32, light: Light) -> HResult {
        if !(LIGHT_POINT..=LIGHT_DIRECTIONAL).contains(&light.kind) {
            return D3DERR_INVALIDCALL;
        }
        let mut inner = self.inner.lock().unwrap();
        let entry = inner.st.lights.entry(index).or_insert((light, false));
        entry.0 = light;
        D3D_OK
    }

    pub fn light(&self, index: u32) -> Option<(Light, bool)> {
        self.inner.lock().unwrap().st.lights.get(&index).copied()
    }

    pub fn light_enable(&self, index: u32, enable: bool) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        let entry = inner.st.lights.entry(index).or_insert((Light::default_light(), false));
        entry.1 = enable;
        D3D_OK
    }

    pub fn set_clip_plane(&self, index: u32, plane: [f32; 4]) -> HResult {
        if index >= 6 {
            return D3DERR_INVALIDCALL;
        }
        self.inner.lock().unwrap().st.clip_planes[index as usize] = plane;
        D3D_OK
    }

    pub fn clip_plane(&self, index: u32) -> Option<[f32; 4]> {
        (index < 6).then(|| self.inner.lock().unwrap().st.clip_planes[index as usize])
    }

    pub fn set_clip_status(&self, status: [u32; 2]) {
        self.inner.lock().unwrap().clip_status = status;
    }

    pub fn clip_status(&self) -> [u32; 2] {
        self.inner.lock().unwrap().clip_status
    }

    pub fn set_texture(&self, stage: u32, texture: Option<Arc<Image>>) -> HResult {
        if stage >= 8 {
            return D3DERR_INVALIDCALL;
        }
        let old = std::mem::replace(&mut self.inner.lock().unwrap().st.textures[stage as usize], texture);
        drop(old);
        D3D_OK
    }

    pub fn texture(&self, stage: u32) -> Option<Arc<Image>> {
        self.inner.lock().unwrap().st.textures.get(stage as usize).cloned().flatten()
    }

    pub fn set_stream_source(&self, stream: u32, buffer: Option<Arc<Buffer>>, stride: u32) -> HResult {
        if stream >= 16 || buffer.as_ref().is_some_and(|b| b.kind != BufferKind::Vertex) {
            return D3DERR_INVALIDCALL;
        }
        let old = std::mem::replace(&mut self.inner.lock().unwrap().st.streams[stream as usize], buffer.map(|b| (b, stride)));
        drop(old);
        D3D_OK
    }

    pub fn stream_source(&self, stream: u32) -> Option<(Arc<Buffer>, u32)> {
        self.inner.lock().unwrap().st.streams.get(stream as usize).cloned().flatten()
    }

    pub fn set_indices(&self, buffer: Option<Arc<Buffer>>, base_vertex: u32) -> HResult {
        if buffer.as_ref().is_some_and(|b| b.kind != BufferKind::Index) {
            return D3DERR_INVALIDCALL;
        }
        let mut inner = self.inner.lock().unwrap();
        let old = std::mem::replace(&mut inner.st.indices, buffer);
        inner.st.base_vertex = base_vertex;
        drop(inner);
        drop(old);
        D3D_OK
    }

    pub fn indices(&self) -> (Option<Arc<Buffer>>, u32) {
        let inner = self.inner.lock().unwrap();
        (inner.st.indices.clone(), inner.st.base_vertex)
    }

    pub fn set_gamma_ramp(&self, ramp: &[u16]) {
        if ramp.len() == 768 {
            self.inner.lock().unwrap().gamma.copy_from_slice(ramp);
        }
    }

    pub fn gamma_ramp(&self) -> Vec<u16> {
        self.inner.lock().unwrap().gamma.clone()
    }

    pub fn set_palette(&self, index: u32, entries: Vec<u8>) {
        self.inner.lock().unwrap().palettes.insert(index, entries);
    }

    pub fn palette(&self, index: u32) -> Option<Vec<u8>> {
        self.inner.lock().unwrap().palettes.get(&index).cloned()
    }

    // -------------------------------------------------------------- shaders

    /// `CreateVertexShader`: returns the handle (odd, so it never collides
    /// with an FVF code).
    pub fn create_vertex_shader(&self, declaration: &[u32], function: Option<&[u32]>) -> Result<u32, HResult> {
        let decl = vs::parse_declaration(declaration).map_err(|e| {
            eprintln!("d3d8: bad vertex shader declaration: {e}");
            D3DERR_INVALIDCALL
        })?;
        let declaration_tokens = declaration[..decl.tokens].to_vec();
        let mut inner = self.inner.lock().unwrap();
        let handle = inner.next_handle * 2 + 1;
        inner.next_handle += 1;
        let body = match function {
            Some(code) => match vs::translate(code) {
                Ok(t) => Some(ShaderBody { id: super::resources::next_id(), text: t.body.into() }),
                Err(e) => {
                    eprintln!("d3d8: vertex shader not translated: {e}");
                    return Err(D3DERR_INVALIDCALL);
                }
            },
            None => None,
        };
        let shader = VertexShader { declaration: decl, declaration_tokens, function: function.map(|f| f.to_vec()), body };
        inner.vertex_shaders.insert(handle, Arc::new(shader));
        Ok(handle)
    }

    pub fn vertex_shader_object(&self, handle: u32) -> Option<Arc<VertexShader>> {
        self.inner.lock().unwrap().vertex_shaders.get(&handle).cloned()
    }

    pub fn delete_vertex_shader(&self, handle: u32) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        if inner.vertex_shaders.remove(&handle).is_none() {
            return D3DERR_INVALIDCALL;
        }
        if inner.st.vertex_shader == handle {
            inner.st.vertex_shader = 0;
        }
        D3D_OK
    }

    pub fn set_vertex_shader(&self, handle: u32) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        if handle & 1 != 0 {
            let Some(shader) = inner.vertex_shaders.get(&handle).cloned() else { return D3DERR_INVALIDCALL };
            for (first, values) in &shader.declaration.constants {
                for (i, v) in values.iter().enumerate() {
                    if let Some(slot) = inner.st.vs_constants.get_mut(*first as usize + i) {
                        *slot = *v;
                    }
                }
            }
        }
        inner.st.vertex_shader = handle;
        D3D_OK
    }

    pub fn vertex_shader(&self) -> u32 {
        self.inner.lock().unwrap().st.vertex_shader
    }

    pub fn set_vertex_shader_constants(&self, first: u32, values: &[[f32; 4]]) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        if first as usize + values.len() > vs::CONSTANTS {
            return D3DERR_INVALIDCALL;
        }
        inner.st.vs_constants[first as usize..first as usize + values.len()].copy_from_slice(values);
        D3D_OK
    }

    pub fn vertex_shader_constants(&self, first: u32, count: u32) -> Option<Vec<[f32; 4]>> {
        let inner = self.inner.lock().unwrap();
        inner.st.vs_constants.get(first as usize..(first + count) as usize).map(<[_]>::to_vec)
    }

    pub fn create_pixel_shader(&self, function: &[u32]) -> u32 {
        log_once("pixel shaders (ps.1.x bytecode is kept but not translated; the fixed-function cascade is used)");
        let mut inner = self.inner.lock().unwrap();
        let handle = inner.next_handle * 2 + 1;
        inner.next_handle += 1;
        inner.pixel_shaders.insert(handle, function.to_vec());
        handle
    }

    pub fn pixel_shader_function(&self, handle: u32) -> Option<Vec<u32>> {
        self.inner.lock().unwrap().pixel_shaders.get(&handle).cloned()
    }

    pub fn delete_pixel_shader(&self, handle: u32) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        if inner.pixel_shaders.remove(&handle).is_none() {
            return D3DERR_INVALIDCALL;
        }
        if inner.st.pixel_shader == handle {
            inner.st.pixel_shader = 0;
        }
        D3D_OK
    }

    pub fn set_pixel_shader(&self, handle: u32) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        if handle != 0 && !inner.pixel_shaders.contains_key(&handle) {
            return D3DERR_INVALIDCALL;
        }
        inner.st.pixel_shader = handle;
        D3D_OK
    }

    pub fn pixel_shader(&self) -> u32 {
        self.inner.lock().unwrap().st.pixel_shader
    }

    pub fn set_pixel_shader_constants(&self, first: u32, values: &[[f32; 4]]) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        if first as usize + values.len() > 8 {
            return D3DERR_INVALIDCALL;
        }
        inner.st.ps_constants[first as usize..first as usize + values.len()].copy_from_slice(values);
        D3D_OK
    }

    pub fn pixel_shader_constants(&self, first: u32, count: u32) -> Option<Vec<[f32; 4]>> {
        let inner = self.inner.lock().unwrap();
        inner.st.ps_constants.get(first as usize..(first + count) as usize).map(<[_]>::to_vec)
    }

    // ------------------------------------------------------- command stream

    fn ensure_cmd(&self, inner: &mut Inner) -> CommandBuffer {
        if inner.cmd.is_none() {
            // Recycle upload chunks of finished frames.
            while let Some((cmd, _)) = inner.in_flight.front() {
                if cmd.status() != MTLCommandBufferStatus::Completed && cmd.status() != MTLCommandBufferStatus::Error {
                    break;
                }
                let (_, chunks) = inner.in_flight.pop_front().unwrap();
                inner.ring.free.extend(chunks);
            }
            inner.cmd = self.gpu.queue.commandBuffer();
        }
        inner.cmd.clone().expect("Metal command buffer")
    }

    fn end_encoder(inner: &mut Inner) {
        if let Some(enc) = inner.enc.take() {
            enc.endEncoding();
        }
    }

    /// Commits the recorded work.
    fn commit(&self, inner: &mut Inner) {
        Self::end_encoder(inner);
        if let Some(cmd) = inner.cmd.take() {
            cmd.commit();
            let chunks = inner.ring.take_used();
            inner.in_flight.push_back((cmd, chunks));
        }
        while inner.in_flight.len() > MAX_IN_FLIGHT {
            let (cmd, chunks) = inner.in_flight.pop_front().unwrap();
            cmd.waitUntilCompleted();
            inner.ring.free.extend(chunks);
        }
    }

    /// Commits all work and waits for the GPU to finish it.
    pub fn finish(&self) {
        let mut inner = self.inner.lock().unwrap();
        self.commit(&mut inner);
        while let Some((cmd, chunks)) = inner.in_flight.pop_front() {
            cmd.waitUntilCompleted();
            inner.ring.free.extend(chunks);
        }
    }

    /// Uploads pending CPU writes of `images` in command order.
    fn upload(&self, inner: &mut Inner, images: &[Arc<Image>]) {
        let pending: Vec<&Arc<Image>> = images.iter().filter(|i| i.needs_upload()).collect();
        if pending.is_empty() {
            return;
        }
        Self::end_encoder(inner);
        let cmd = self.ensure_cmd(inner);
        let Some(blit) = cmd.blitCommandEncoder() else { return };
        for image in pending {
            image.encode_upload(&blit);
        }
        blit.endEncoding();
    }

    fn pass_descriptor(inner: &Inner) -> Retained<MTLRenderPassDescriptor> {
        let desc = MTLRenderPassDescriptor::new();
        let ca = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
        ca.setTexture(inner.rt.image.texture().as_deref());
        ca.setLevel(inner.rt.level as usize);
        ca.setSlice(inner.rt.face as usize);
        ca.setLoadAction(MTLLoadAction::Load);
        ca.setStoreAction(MTLStoreAction::Store);
        if let Some(ds) = &inner.ds {
            let tex = ds.image.texture();
            let da = desc.depthAttachment();
            da.setTexture(tex.as_deref());
            da.setLoadAction(MTLLoadAction::Load);
            da.setStoreAction(MTLStoreAction::Store);
            let sa = desc.stencilAttachment();
            sa.setTexture(tex.as_deref());
            sa.setLoadAction(MTLLoadAction::Load);
            sa.setStoreAction(MTLStoreAction::Store);
        }
        desc
    }

    fn open_encoder(&self, inner: &mut Inner, desc: &MTLRenderPassDescriptor) -> Option<RenderEncoder> {
        let cmd = self.ensure_cmd(inner);
        let enc = cmd.renderCommandEncoderWithDescriptor(desc)?;
        enc.setFrontFacingWinding(MTLWinding::Clockwise);
        let (w, h) = inner.rt.size();
        enc.setScissorRect(MTLScissorRect { x: 0, y: 0, width: w as usize, height: h as usize });
        inner.enc = Some(enc.clone());
        Some(enc)
    }

    fn encoder(&self, inner: &mut Inner) -> Option<RenderEncoder> {
        if let Some(enc) = &inner.enc {
            return Some(enc.clone());
        }
        let rt = inner.rt.image.clone();
        self.upload(inner, &[rt]);
        let desc = Self::pass_descriptor(inner);
        self.open_encoder(inner, &desc)
    }

    fn mark_targets(inner: &Inner) {
        inner.rt.image.mark_rendered(inner.rt.face, inner.rt.level);
        if let Some(ds) = &inner.ds {
            ds.image.mark_rendered(ds.face, ds.level);
        }
    }

    // ---------------------------------------------------------------- clear

    /// `Clear`: fills the given rectangles (the viewport when empty),
    /// clipped to the viewport.
    pub fn clear(&self, rects: &[Rect], flags: u32, color: u32, z: f32, stencil: u32) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        let has_ds = inner.ds.is_some();
        if flags & (CLEAR_ZBUFFER | CLEAR_STENCIL) != 0 && !has_ds {
            return D3DERR_INVALIDCALL;
        }
        let vp = inner.st.viewport;
        let vp_rect = Rect::new(vp.x as i32, vp.y as i32, (vp.x + vp.width) as i32, (vp.y + vp.height) as i32);
        let list: Vec<Rect> = if rects.is_empty() { vec![vp_rect] } else { rects.to_vec() };
        let clipped: Vec<Rect> = list
            .iter()
            .map(|r| Rect::new(r.left.max(vp_rect.left), r.top.max(vp_rect.top), r.right.min(vp_rect.right), r.bottom.min(vp_rect.bottom)))
            .filter(|r| r.width() > 0 && r.height() > 0)
            .collect();
        let x8 = matches!(inner.rt.image.format, fmt::X8R8G8B8 | fmt::R5G6B5 | fmt::X1R5G5B5);
        let mut c = color_to_floats(color);
        if x8 {
            c[3] = 1.0;
        }
        let (w, h) = inner.rt.size();
        let full = clipped.len() == 1 && clipped[0] == Rect::new(0, 0, w as i32, h as i32);
        let whole_ds = !has_ds || flags & (CLEAR_ZBUFFER | CLEAR_STENCIL) == (CLEAR_ZBUFFER | CLEAR_STENCIL);
        if inner.enc.is_none() && full && whole_ds && flags & CLEAR_TARGET != 0 {
            // Clear with the load actions of a new pass.
            let desc = Self::pass_descriptor(&inner);
            let ca = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
            ca.setLoadAction(MTLLoadAction::Clear);
            ca.setClearColor(MTLClearColor { red: c[0] as f64, green: c[1] as f64, blue: c[2] as f64, alpha: c[3] as f64 });
            if has_ds {
                let da = desc.depthAttachment();
                da.setLoadAction(MTLLoadAction::Clear);
                da.setClearDepth(f64::from(z.clamp(0.0, 1.0)));
                let sa = desc.stencilAttachment();
                sa.setLoadAction(MTLLoadAction::Clear);
                sa.setClearStencil(stencil & 0xff);
            }
            let rt = inner.rt.image.clone();
            self.upload(&mut inner, &[rt]);
            if self.open_encoder(&mut inner, &desc).is_none() {
                return D3DERR_INVALIDCALL;
            }
            Self::mark_targets(&inner);
            return D3D_OK;
        }
        let Some(enc) = self.encoder(&mut inner) else { return D3DERR_INVALIDCALL };
        let mask = if flags & CLEAR_TARGET != 0 { 0xf } else { 0 };
        let pso = self.gpu.clear_pipeline(true, has_ds, mask);
        enc.setRenderPipelineState(&pso);
        let dkey = DepthKey {
            depth_test: flags & CLEAR_ZBUFFER != 0,
            depth_write: flags & CLEAR_ZBUFFER != 0,
            depth_func: CMP_ALWAYS as u8,
            stencil: flags & CLEAR_STENCIL != 0,
            stencil_fail: STENCILOP_REPLACE as u8,
            stencil_zfail: STENCILOP_REPLACE as u8,
            stencil_pass: STENCILOP_REPLACE as u8,
            stencil_func: CMP_ALWAYS as u8,
            stencil_read: 0xff,
            stencil_write: 0xff,
        };
        if has_ds {
            enc.setDepthStencilState(Some(&self.gpu.depth_state(&dkey)));
            enc.setStencilReferenceValue(stencil & 0xff);
        }
        enc.setCullMode(MTLCullMode::None);
        enc.setTriangleFillMode(MTLTriangleFillMode::Fill);
        enc.setViewport(MTLViewport { originX: 0.0, originY: 0.0, width: w as f64, height: h as f64, znear: 0.0, zfar: 1.0 });
        let params: [f32; 8] = [c[0], c[1], c[2], c[3], z.clamp(0.0, 1.0), 0.0, 0.0, 0.0];
        unsafe {
            let ptr = NonNull::new(params.as_ptr() as *mut std::ffi::c_void).unwrap();
            enc.setVertexBytes_length_atIndex(ptr, 32, 0);
            enc.setFragmentBytes_length_atIndex(ptr, 32, 0);
        }
        for r in &clipped {
            enc.setScissorRect(MTLScissorRect { x: r.left as usize, y: r.top as usize, width: r.width() as usize, height: r.height() as usize });
            unsafe { enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3) };
        }
        enc.setScissorRect(MTLScissorRect { x: 0, y: 0, width: w as usize, height: h as usize });
        Self::mark_targets(&inner);
        D3D_OK
    }

    // ----------------------------------------------------------------- draw

    pub fn draw_primitive(&self, pt: u32, start: u32, count: u32) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        self.draw(&mut inner, pt, count, DrawInput::Stream { start })
    }

    pub fn draw_indexed_primitive(&self, pt: u32, min: u32, num: u32, start_index: u32, count: u32) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        self.draw(&mut inner, pt, count, DrawInput::Indexed { min, num, start_index })
    }

    pub fn draw_primitive_up(&self, pt: u32, count: u32, data: &[u8], stride: u32) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        // D3D8 unbinds stream 0 after a user-pointer draw.
        let old = inner.st.streams[0].take();
        let r = self.draw(&mut inner, pt, count, DrawInput::User { data, stride });
        drop(inner);
        drop(old);
        r
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_indexed_primitive_up(
        &self,
        pt: u32,
        min: u32,
        num: u32,
        count: u32,
        indices: &[u8],
        index_format: u32,
        data: &[u8],
        stride: u32,
    ) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        let old = (inner.st.streams[0].take(), inner.st.indices.take());
        let r = self.draw(
            &mut inner,
            pt,
            count,
            DrawInput::UserIndexed { data, stride, indices, index32: index_format == fmt::INDEX32, min, num },
        );
        drop(inner);
        drop(old);
        r
    }

    fn layout(inner: &Inner) -> Option<Layout> {
        let handle = inner.st.vertex_shader;
        if handle & 1 != 0 {
            let shader = inner.vertex_shaders.get(&handle)?.clone();
            let mut attrs = Vec::new();
            let mut inputs = 0;
            let mut streams = Vec::new();
            let mut tex_dims = [0u8; 8];
            let mut psize = false;
            for e in &shader.declaration.elements {
                attrs.push(VertexAttr { register: e.register, format: element_format(e.kind), offset: u32::from(e.offset), stream: e.stream });
                inputs |= 1 << e.register;
                if !streams.contains(&e.stream) {
                    streams.push(e.stream);
                }
                let r = u32::from(e.register);
                if (shadergen::REG_TEXCOORD0..shadergen::REG_TEXCOORD0 + 8).contains(&r) {
                    tex_dims[(r - shadergen::REG_TEXCOORD0) as usize] = e.kind.components();
                }
                psize |= r == shadergen::REG_PSIZE;
            }
            Some(Layout { attrs, inputs, streams, pretransformed: false, tex_dims, psize, shader: Some(shader) })
        } else {
            let (attrs, _, tex_dims) = fvf_layout(handle);
            let inputs = attrs.iter().fold(0, |m, a| m | 1 << a.register);
            Some(Layout {
                pretransformed: handle & fvf::POSITION_MASK == fvf::XYZRHW,
                psize: handle & fvf::PSIZE != 0,
                attrs,
                inputs,
                streams: vec![0],
                tex_dims,
                shader: None,
            })
        }
    }

    fn fragment_key(st: &State, point_sprite: bool) -> FragmentKey {
        let mut stages = Vec::new();
        for s in 0..8 {
            let op = st.ts(s, tss::COLOROP);
            if op == top::DISABLE || !(top::DISABLE..=top::LERP).contains(&op) {
                break;
            }
            let texture = match &st.textures[s] {
                Some(img) if img.kind == ImageKind::Cube => TexKind::Cube,
                Some(img) if img.texture().is_some() => TexKind::Tex2D,
                _ => TexKind::None,
            };
            let flags = st.ts(s, tss::TEXTURETRANSFORMFLAGS);
            stages.push(StageKey {
                color_op: op as u8,
                color_args: [st.ts(s, tss::COLORARG0) as u8, st.ts(s, tss::COLORARG1) as u8, st.ts(s, tss::COLORARG2) as u8],
                alpha_op: st.ts(s, tss::ALPHAOP) as u8,
                alpha_args: [st.ts(s, tss::ALPHAARG0) as u8, st.ts(s, tss::ALPHAARG1) as u8, st.ts(s, tss::ALPHAARG2) as u8],
                result_temp: st.ts(s, tss::RESULTARG) == ta::TEMP,
                texture,
                projected: flags & TTFF_PROJECTED != 0,
                projected_count: (flags & 0xff) as u8,
            });
        }
        let fog = st.rs[rs::FOGENABLE as usize] != 0;
        FragmentKey {
            stages,
            specular_add: st.rs[rs::SPECULARENABLE as usize] != 0,
            fog_enable: fog,
            table_fog: if fog { st.rs[rs::FOGTABLEMODE as usize] as u8 } else { 0 },
            alpha_func: if st.rs[rs::ALPHATESTENABLE as usize] != 0 { st.rs[rs::ALPHAFUNC as usize] as u8 } else { CMP_ALWAYS as u8 },
            flat: st.rs[rs::SHADEMODE as usize] == 1,
            point_sprite,
        }
    }

    fn vertex_key(st: &State, layout: &Layout) -> FixedVertexKey {
        let has = |r: u32| layout.inputs & (1 << r) != 0;
        let lighting = st.rs[rs::LIGHTING as usize] != 0 && !layout.pretransformed;
        let mut enabled: Vec<(&u32, &(Light, bool))> = st.lights.iter().filter(|(_, (_, on))| *on).collect();
        enabled.sort_by_key(|(i, _)| **i);
        let lights = if lighting { enabled.iter().take(shadergen::MAX_LIGHTS).map(|(_, (l, _))| l.kind as u8).collect() } else { Vec::new() };
        let color_vertex = st.rs[rs::COLORVERTEX as usize] != 0;
        let source = |state: u32| -> u8 {
            let v = st.rs[state as usize];
            let ok = color_vertex
                && match v {
                    MCS_COLOR1 => has(shadergen::REG_DIFFUSE),
                    MCS_COLOR2 => has(shadergen::REG_SPECULAR),
                    _ => false,
                };
            if ok { v as u8 } else { MCS_MATERIAL as u8 }
        };
        let fog = st.rs[rs::FOGENABLE as usize] != 0;
        let vertex_fog = if fog && st.rs[rs::FOGTABLEMODE as usize] == FOG_NONE { st.rs[rs::FOGVERTEXMODE as usize] as u8 } else { 0 };
        let mut tex = [TexCoordKey::default(); 8];
        for (s, t) in tex.iter_mut().enumerate() {
            let tci = st.ts(s, tss::TEXCOORDINDEX);
            let index = (tci & 0xffff).min(7) as u8;
            let flags = st.ts(s, tss::TEXTURETRANSFORMFLAGS);
            *t = TexCoordKey {
                index,
                generate: (tci >> 16) as u8,
                input_dims: layout.tex_dims[index as usize],
                transform_count: (flags & 0xff) as u8,
            };
        }
        FixedVertexKey {
            pretransformed: layout.pretransformed,
            has_normal: has(shadergen::REG_NORMAL),
            has_diffuse: has(shadergen::REG_DIFFUSE),
            has_specular: has(shadergen::REG_SPECULAR),
            has_psize: layout.psize,
            lighting,
            lights,
            normalize_normals: st.rs[rs::NORMALIZENORMALS as usize] != 0,
            local_viewer: st.rs[rs::LOCALVIEWER as usize] != 0,
            specular: st.rs[rs::SPECULARENABLE as usize] != 0,
            material_sources: [
                source(rs::DIFFUSEMATERIALSOURCE),
                source(rs::SPECULARMATERIALSOURCE),
                source(rs::AMBIENTMATERIALSOURCE),
                source(rs::EMISSIVEMATERIALSOURCE),
            ],
            vertex_fog,
            range_fog: st.rs[rs::RANGEFOGENABLE as usize] != 0,
            tex,
            point_scale: st.rs[rs::POINTSCALEENABLE as usize] != 0,
        }
    }

    fn vertex_uniforms(st: &State, rt_height: u32) -> Vec<[f32; 4]> {
        let mut u = vec![[0f32; 4]; vsu::COUNT];
        let rows = |u: &mut Vec<[f32; 4]>, at: usize, m: &Matrix| {
            for r in 0..4 {
                u[at + r] = [m[r * 4], m[r * 4 + 1], m[r * 4 + 2], m[r * 4 + 3]];
            }
        };
        let wv = mat_mul(&st.world, &st.view);
        rows(&mut u, vsu::WORLD_VIEW, &wv);
        rows(&mut u, vsu::PROJECTION, &st.projection);
        rows(&mut u, vsu::WVP, &mat_mul(&wv, &st.projection));
        rows(&mut u, vsu::NORMAL_MATRIX, &mat_transpose(&mat_inverse(&wv)));
        let m = &st.material;
        u[vsu::MAT_DIFFUSE] = m.diffuse.to_array();
        u[vsu::MAT_AMBIENT] = m.ambient.to_array();
        u[vsu::MAT_SPECULAR] = m.specular.to_array();
        u[vsu::MAT_EMISSIVE] = m.emissive.to_array();
        u[vsu::MISC] = [m.power, st.rsf(rs::FOGSTART), st.rsf(rs::FOGEND), st.rsf(rs::FOGDENSITY)];
        u[vsu::AMBIENT] = color_to_floats(st.rs[rs::AMBIENT as usize]);
        let vp = st.viewport;
        u[vsu::VIEWPORT] = [vp.x as f32, vp.y as f32, vp.width as f32, vp.height as f32];
        let pmin = st.rsf(rs::POINTSIZE_MIN);
        let pmax = st.rsf(rs::POINTSIZE_MAX).max(pmin);
        u[vsu::POINT] = [st.rs[rs::ZBIAS as usize].min(16) as f32 * ZBIAS_UNIT, st.rsf(rs::POINTSIZE), pmin, pmax];
        u[vsu::POINT_SCALE] = [st.rsf(rs::POINTSCALE_A), st.rsf(rs::POINTSCALE_B), st.rsf(rs::POINTSCALE_C), vp.min_z];
        u[vsu::DEPTH_RANGE] = [vp.max_z, rt_height as f32, 0.0, 0.0];
        for s in 0..8 {
            rows(&mut u, vsu::TEX_MATRIX + 4 * s, &st.texture_matrix[s]);
        }
        let mut enabled: Vec<(&u32, &(Light, bool))> = st.lights.iter().filter(|(_, (_, on))| *on).collect();
        enabled.sort_by_key(|(i, _)| **i);
        for (i, (_, (l, _))) in enabled.iter().take(shadergen::MAX_LIGHTS).enumerate() {
            let b = vsu::LIGHTS + i * vsu::LIGHT_STRIDE;
            let v = &st.view;
            let p = l.position;
            let d = l.direction;
            let pos = [
                p[0] * v[0] + p[1] * v[4] + p[2] * v[8] + v[12],
                p[0] * v[1] + p[1] * v[5] + p[2] * v[9] + v[13],
                p[0] * v[2] + p[1] * v[6] + p[2] * v[10] + v[14],
            ];
            let dir = [
                d[0] * v[0] + d[1] * v[4] + d[2] * v[8],
                d[0] * v[1] + d[1] * v[5] + d[2] * v[9],
                d[0] * v[2] + d[1] * v[6] + d[2] * v[10],
            ];
            u[b] = l.diffuse.to_array();
            u[b + 1] = l.specular.to_array();
            u[b + 2] = l.ambient.to_array();
            u[b + 3] = [pos[0], pos[1], pos[2], if l.range > 0.0 { l.range } else { f32::MAX }];
            u[b + 4] = [dir[0], dir[1], dir[2], l.falloff];
            u[b + 5] = [l.attenuation0, l.attenuation1, l.attenuation2, 0.0];
            u[b + 6] = [(l.theta * 0.5).cos(), (l.phi * 0.5).cos(), 0.0, 0.0];
        }
        u
    }

    fn fragment_uniforms(st: &State) -> Vec<[f32; 4]> {
        let mut u = vec![[0f32; 4]; fsu::COUNT];
        u[fsu::TFACTOR] = color_to_floats(st.rs[rs::TEXTUREFACTOR as usize]);
        u[fsu::FOG_COLOR] = color_to_floats(st.rs[rs::FOGCOLOR as usize]);
        u[fsu::MISC] = [(st.rs[rs::ALPHAREF as usize] & 0xff) as f32, st.rsf(rs::FOGSTART), st.rsf(rs::FOGEND), st.rsf(rs::FOGDENSITY)];
        for s in 0..8 {
            let t = |k: u32| f32::from_bits(st.ts(s, k));
            u[fsu::BUMP_MATRIX + s] = [t(tss::BUMPENVMAT00), t(tss::BUMPENVMAT01), t(tss::BUMPENVMAT10), t(tss::BUMPENVMAT11)];
            u[fsu::STAGE_MISC + s] = [t(tss::BUMPENVLSCALE), t(tss::BUMPENVLOFFSET), t(tss::MIPMAPLODBIAS), 0.0];
        }
        u
    }

    fn sampler_key(st: &State, s: usize) -> SamplerKey {
        let border = color_to_floats(st.ts(s, tss::BORDERCOLOR));
        SamplerKey {
            min: st.ts(s, tss::MINFILTER) as u8,
            mag: st.ts(s, tss::MAGFILTER) as u8,
            mip: st.ts(s, tss::MIPFILTER) as u8,
            address: [st.ts(s, tss::ADDRESSU) as u8, st.ts(s, tss::ADDRESSV) as u8, st.ts(s, tss::ADDRESSW) as u8],
            max_anisotropy: st.ts(s, tss::MAXANISOTROPY).min(16) as u8,
            max_mip_level: st.ts(s, tss::MAXMIPLEVEL).min(15) as u8,
            border: if border[3] < 0.5 { 0 } else if border[0] + border[1] + border[2] > 1.5 { 2 } else { 1 },
        }
    }

    fn draw(&self, inner: &mut Inner, pt: u32, prim_count: u32, input: DrawInput) -> HResult {
        if !(PT_POINTLIST..=PT_TRIANGLEFAN).contains(&pt) {
            return D3DERR_INVALIDCALL;
        }
        if prim_count == 0 {
            return D3D_OK;
        }
        let count = vertex_count(pt, prim_count);
        let Some(layout) = Self::layout(inner) else { return D3DERR_INVALIDCALL };
        let st = &inner.st;

        // Vertex data.
        let mut bindings: Vec<(u8, MtlBuffer, usize, u32)> = Vec::new();
        let mut vertex_start = 0u32;
        let mut base_vertex = 0i64;
        let mut index_data: Option<(MtlBuffer, usize, bool)> = None;
        let mut index_list: Option<Vec<u32>> = None;
        match &input {
            DrawInput::User { data, stride } | DrawInput::UserIndexed { data, stride, .. } => {
                let needed = match &input {
                    DrawInput::UserIndexed { min, num, .. } => (*min + *num) as usize * *stride as usize,
                    _ => count as usize * *stride as usize,
                };
                let Some(bytes) = data.get(..needed.min(data.len())) else { return D3DERR_INVALIDCALL };
                let Some((buf, off)) = inner.ring.push(&self.gpu, bytes) else { return D3DERR_OUTOFVIDEOMEMORY };
                bindings.push((0, buf, off, *stride));
                if let DrawInput::UserIndexed { indices, index32, .. } = &input {
                    let size = if *index32 { 4 } else { 2 };
                    let bytes = &indices[..(count as usize * size).min(indices.len())];
                    if pt == PT_TRIANGLEFAN {
                        index_list = Some(read_indices(bytes, *index32));
                    } else {
                        let Some((buf, off)) = inner.ring.push(&self.gpu, bytes) else { return D3DERR_OUTOFVIDEOMEMORY };
                        index_data = Some((buf, off, *index32));
                    }
                }
            }
            DrawInput::Stream { start } | DrawInput::Indexed { start_index: start, .. } => {
                let indexed = matches!(input, DrawInput::Indexed { .. });
                let (lo, hi) = match &input {
                    DrawInput::Indexed { min, num, .. } => (st.base_vertex, st.base_vertex + min + num),
                    _ => (*start, *start + count),
                };
                for &s in &layout.streams {
                    let Some((vb, stride)) = st.streams[s as usize].clone() else {
                        log_once("draw with an unbound vertex stream");
                        return D3DERR_INVALIDCALL;
                    };
                    if vb.is_dynamic() {
                        let from = (lo as usize * stride as usize).min(vb.length as usize);
                        let to = (hi as usize * stride as usize).min(vb.length as usize);
                        let Some((buf, off)) = inner.ring.push(&self.gpu, &vb.bytes()[from..to]) else { return D3DERR_OUTOFVIDEOMEMORY };
                        bindings.push((s, buf, off, stride));
                    } else {
                        let Some(buf) = vb.gpu_buffer() else { return D3DERR_OUTOFVIDEOMEMORY };
                        bindings.push((s, buf, lo as usize * stride as usize, stride));
                    }
                }
                if indexed {
                    let Some(ib) = st.indices.clone() else { return D3DERR_INVALIDCALL };
                    let size = ib.index_size() as usize;
                    let from = (*start as usize * size).min(ib.length as usize);
                    let to = (from + count as usize * size).min(ib.length as usize);
                    let bytes = &ib.bytes()[from..to];
                    if pt == PT_TRIANGLEFAN {
                        index_list = Some(read_indices(bytes, size == 4));
                    } else if ib.is_dynamic() || from % 4 != 0 {
                        let Some((buf, off)) = inner.ring.push(&self.gpu, bytes) else { return D3DERR_OUTOFVIDEOMEMORY };
                        index_data = Some((buf, off, size == 4));
                    } else {
                        let Some(buf) = ib.gpu_buffer() else { return D3DERR_OUTOFVIDEOMEMORY };
                        index_data = Some((buf, from, size == 4));
                    }
                    // Vertex buffers are bound at the vertex the indices
                    // count from.
                    base_vertex = 0;
                } else {
                    vertex_start = 0;
                }
            }
        }
        // Triangle fans become triangle lists.
        let (mtl_type, draw_count) = match pt {
            PT_POINTLIST => (MTLPrimitiveType::Point, count),
            PT_LINELIST => (MTLPrimitiveType::Line, count),
            PT_LINESTRIP => (MTLPrimitiveType::LineStrip, count),
            PT_TRIANGLELIST => (MTLPrimitiveType::Triangle, count),
            PT_TRIANGLESTRIP => (MTLPrimitiveType::TriangleStrip, count),
            _ => (MTLPrimitiveType::Triangle, prim_count * 3),
        };
        if pt == PT_TRIANGLEFAN {
            let source: Vec<u32> = index_list.take().unwrap_or_else(|| (0..count).collect());
            let mut list = Vec::with_capacity(prim_count as usize * 3);
            for i in 0..prim_count as usize {
                if i + 2 < source.len() {
                    list.extend_from_slice(&[source[0], source[i + 1], source[i + 2]]);
                }
            }
            let bytes: Vec<u8> = list.iter().flat_map(|v| v.to_le_bytes()).collect();
            let Some((buf, off)) = inner.ring.push(&self.gpu, &bytes) else { return D3DERR_OUTOFVIDEOMEMORY };
            index_data = Some((buf, off, true));
        }

        let st = &inner.st;
        let point_sprite = pt == PT_POINTLIST && st.rs[rs::POINTSPRITEENABLE as usize] != 0;
        let fragment = Self::fragment_key(st, point_sprite);
        let vertex = match &layout.shader {
            Some(shader) if shader.body.is_some() => {
                let fog = st.rs[rs::FOGENABLE as usize] != 0 && st.rs[rs::FOGTABLEMODE as usize] == FOG_NONE;
                VertexProgram::Shader {
                    body: shader.body.clone().unwrap(),
                    vertex_fog: if fog { st.rs[rs::FOGVERTEXMODE as usize] as u8 } else { 0 },
                }
            }
            _ => VertexProgram::Fixed(Self::vertex_key(st, &layout)),
        };
        if st.pixel_shader != 0 {
            log_once("SetPixelShader with a pixel shader (drawn with the fixed-function cascade)");
        }
        let program = ProgramKey { inputs: layout.inputs, vertex, fragment };
        let mut strides: Vec<(u8, u32)> = bindings.iter().map(|(s, _, _, stride)| (*s, *stride)).collect();
        strides.sort();
        let has_depth = inner.ds.is_some();
        let x8 = matches!(inner.rt.image.format, fmt::X8R8G8B8 | fmt::R5G6B5 | fmt::X1R5G5B5);
        let mut write_mask = (st.rs[rs::COLORWRITEENABLE as usize] & 0xf) as u8;
        if x8 {
            write_mask &= 0x7;
        }
        let key = PipelineKey {
            program,
            attrs: layout.attrs.clone(),
            strides,
            has_color: true,
            has_depth,
            blend: BlendKey {
                enable: st.rs[rs::ALPHABLENDENABLE as usize] != 0,
                src: st.rs[rs::SRCBLEND as usize] as u8,
                dst: st.rs[rs::DESTBLEND as usize] as u8,
                op: st.rs[rs::BLENDOP as usize] as u8,
                write_mask,
            },
        };
        let pso = match self.gpu.pipeline(&key) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("d3d8: pipeline creation failed: {e}");
                return D3DERR_INVALIDCALL;
            }
        };
        let stencil = st.rs[rs::STENCILENABLE as usize] != 0 && has_depth;
        let dkey = DepthKey {
            depth_test: st.rs[rs::ZENABLE as usize] != 0 && has_depth,
            depth_write: st.rs[rs::ZWRITEENABLE as usize] != 0,
            depth_func: st.rs[rs::ZFUNC as usize] as u8,
            stencil,
            stencil_fail: st.rs[rs::STENCILFAIL as usize] as u8,
            stencil_zfail: st.rs[rs::STENCILZFAIL as usize] as u8,
            stencil_pass: st.rs[rs::STENCILPASS as usize] as u8,
            stencil_func: st.rs[rs::STENCILFUNC as usize] as u8,
            stencil_read: st.rs[rs::STENCILMASK as usize],
            stencil_write: st.rs[rs::STENCILWRITEMASK as usize],
        };
        let (_, rt_h) = inner.rt.size();
        let vs_uniforms = Self::vertex_uniforms(st, rt_h);
        let fs_uniforms = Self::fragment_uniforms(st);
        let vs_constants = st.vs_constants.clone();
        let stage_count = key.program.fragment.stages.len();
        let mut textures: Vec<(usize, Arc<Image>, SamplerKey)> = Vec::new();
        for s in 0..stage_count {
            if let Some(img) = &st.textures[s]
                && key.program.fragment.stages[s].texture != TexKind::None
            {
                textures.push((s, img.clone(), Self::sampler_key(st, s)));
            }
        }
        let cull = match st.rs[rs::CULLMODE as usize] {
            CULL_CW => MTLCullMode::Front,
            CULL_CCW => MTLCullMode::Back,
            _ => MTLCullMode::None,
        };
        let fill = if st.rs[rs::FILLMODE as usize] == FILL_WIREFRAME { MTLTriangleFillMode::Lines } else { MTLTriangleFillMode::Fill };
        let stencil_ref = st.rs[rs::STENCILREF as usize] & 0xff;
        let vp = st.viewport;

        let images: Vec<Arc<Image>> = textures.iter().map(|(_, i, _)| i.clone()).collect();
        self.upload(inner, &images);
        let Some(enc) = self.encoder(inner) else { return D3DERR_INVALIDCALL };
        enc.setRenderPipelineState(&pso);
        if has_depth {
            enc.setDepthStencilState(Some(&self.gpu.depth_state(&dkey)));
            enc.setStencilReferenceValue(stencil_ref);
        }
        enc.setCullMode(cull);
        enc.setTriangleFillMode(fill);
        enc.setViewport(MTLViewport {
            originX: vp.x as f64,
            originY: vp.y as f64,
            width: vp.width as f64,
            height: vp.height as f64,
            znear: f64::from(vp.min_z),
            zfar: f64::from(vp.max_z),
        });
        unsafe {
            enc.setVertexBytes_length_atIndex(
                NonNull::new(vs_uniforms.as_ptr() as *mut std::ffi::c_void).unwrap(),
                vs_uniforms.len() * 16,
                shadergen::VS_UNIFORM_BUFFER as usize,
            );
            enc.setVertexBytes_length_atIndex(
                NonNull::new(vs_constants.as_ptr() as *mut std::ffi::c_void).unwrap(),
                vs_constants.len() * 16,
                shadergen::VS_CONST_BUFFER as usize,
            );
            enc.setFragmentBytes_length_atIndex(
                NonNull::new(fs_uniforms.as_ptr() as *mut std::ffi::c_void).unwrap(),
                fs_uniforms.len() * 16,
                0,
            );
            for (s, buf, off, _) in &bindings {
                enc.setVertexBuffer_offset_atIndex(Some(buf), *off, *s as usize);
            }
            for (s, img, skey) in &textures {
                let tex = img.texture();
                enc.setFragmentTexture_atIndex(tex.as_deref(), *s);
                enc.setFragmentSamplerState_atIndex(Some(&self.gpu.sampler(skey)), *s);
            }
            match &index_data {
                Some((buf, off, index32)) => {
                    enc.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset_instanceCount_baseVertex_baseInstance(
                        mtl_type,
                        draw_count as usize,
                        if *index32 { MTLIndexType::UInt32 } else { MTLIndexType::UInt16 },
                        buf,
                        *off,
                        1,
                        base_vertex as isize,
                        0,
                    );
                }
                None => enc.drawPrimitives_vertexStart_vertexCount(mtl_type, vertex_start as usize, draw_count as usize),
            }
        }
        Self::mark_targets(inner);
        inner.draws += 1;
        D3D_OK
    }

    // -------------------------------------------------------------- frames

    pub fn begin_scene(&self) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        if inner.in_scene {
            return D3DERR_INVALIDCALL;
        }
        inner.in_scene = true;
        D3D_OK
    }

    pub fn end_scene(&self) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        if !inner.in_scene {
            return D3DERR_INVALIDCALL;
        }
        inner.in_scene = false;
        D3D_OK
    }

    /// `Present`: shows the back buffer in the window's `CAMetalLayer`
    /// (scaled to the drawable, through the gamma ramp) and ends the frame.
    pub fn present(&self) -> HResult {
        let mut inner = self.inner.lock().unwrap();
        let back = inner.back_buffer.clone();
        self.upload(&mut inner, std::slice::from_ref(&back));
        Self::end_encoder(&mut inner);
        if let Some(layer) = present_layer(inner.window, back.width, back.height) {
            self.present_to_layer(&mut inner, &layer, &back);
        }
        self.commit(&mut inner);
        inner.frames += 1;
        drop(inner);
        notify_present(self);
        D3D_OK
    }

    /// The device ramp followed by the display ramp set through GDI, as
    /// the hardware would apply both.
    fn output_ramp(inner: &Inner) -> Vec<[f32; 4]> {
        let display = crate::win32::gdi32::display_gamma_ramp();
        (0..256)
            .map(|i| {
                let g = |c: usize| {
                    let v = inner.gamma[c * 256 + i];
                    let v = match &display {
                        Some(ramp) => ramp[c * 256 + usize::from(v >> 8)],
                        None => v,
                    };
                    f32::from(v) / 65535.0
                };
                [g(0), g(1), g(2), 1.0]
            })
            .collect()
    }

    fn present_to_layer(&self, inner: &mut Inner, layer: &CAMetalLayer, back: &Arc<Image>) {
        let Some(drawable) = layer.nextDrawable() else { return };
        let target = drawable.texture();
        let Some(source) = back.texture() else { return };
        let cmd = self.ensure_cmd(inner);
        let desc = MTLRenderPassDescriptor::new();
        let ca = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
        ca.setTexture(Some(&target));
        ca.setLoadAction(MTLLoadAction::DontCare);
        ca.setStoreAction(MTLStoreAction::Store);
        let Some(enc) = cmd.renderCommandEncoderWithDescriptor(&desc) else { return };
        enc.setRenderPipelineState(&self.gpu.present_pipeline(target.pixelFormat()));
        let ramp = Self::output_ramp(inner);
        let sampler = self.gpu.sampler(&SamplerKey { min: 2, mag: 2, mip: 0, address: [3, 3, 3], ..Default::default() });
        unsafe {
            enc.setFragmentTexture_atIndex(Some(&source), 0);
            enc.setFragmentSamplerState_atIndex(Some(&sampler), 0);
            enc.setFragmentBytes_length_atIndex(NonNull::new(ramp.as_ptr() as *mut std::ffi::c_void).unwrap(), ramp.len() * 16, 0);
            enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
        }
        enc.endEncoding();
        let drawable: &ProtocolObject<dyn MTLDrawable> = (*drawable).as_ref();
        cmd.presentDrawable(drawable);
    }

    /// `Reset`: new back buffer and depth buffer, default state.
    pub fn reset(&self, params: &PresentParameters) -> HResult {
        let mut params = *params;
        if params.back_buffer_format == fmt::UNKNOWN {
            params.back_buffer_format = fmt::X8R8G8B8;
        }
        if params.back_buffer_width == 0 || params.back_buffer_height == 0 {
            let old = self.params();
            params.back_buffer_width = old.back_buffer_width;
            params.back_buffer_height = old.back_buffer_height;
        }
        self.finish();
        let (back, depth) = match Self::surfaces(&self.weak, &self.gpu, &self.process, &params) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let mut inner = self.inner.lock().unwrap();
        let viewport = Viewport { x: 0, y: 0, width: back.width, height: back.height, min_z: 0.0, max_z: 1.0 };
        let old_state = std::mem::replace(&mut inner.st, State::new(depth.is_some(), viewport));
        inner.params = params;
        if params.device_window != 0 {
            inner.window = params.device_window;
        }
        inner.rt = SurfaceRef::whole(back.clone());
        inner.ds = depth.clone().map(SurfaceRef::whole);
        inner.back_buffer = back;
        inner.auto_depth = depth;
        inner.in_scene = false;
        drop(inner);
        drop(old_state);
        D3D_OK
    }

    /// Reads a surface as 0xAARRGGBB pixels after the GPU finished all
    /// work.
    pub fn read_surface(&self, surface: &SurfaceRef) -> Vec<u32> {
        self.finish();
        surface.image.read_pixels(surface.face, surface.level)
    }
}

fn read_indices(bytes: &[u8], index32: bool) -> Vec<u32> {
    if index32 {
        bytes.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
    } else {
        bytes.chunks_exact(2).map(|c| u32::from(u16::from_le_bytes([c[0], c[1]]))).collect()
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.inner.lock() {
            Self::end_encoder(&mut inner);
            if let Some(cmd) = inner.cmd.take() {
                cmd.commit();
                cmd.waitUntilCompleted();
            }
            for (cmd, _) in inner.in_flight.drain(..) {
                cmd.waitUntilCompleted();
            }
        }
    }
}
