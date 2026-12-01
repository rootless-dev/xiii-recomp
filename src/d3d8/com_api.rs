//! Guest-visible COM interfaces of Direct3D 8: argument marshalling
//! between guest memory and the host object model (`Device`, `Image`,
//! `Buffer`).
//!
//! Lifetimes follow D3D8: `SetTexture`, `SetStreamSource`, `SetIndices`
//! and `SetRenderTarget` add a reference to the object they bind and
//! release the one they replace; surfaces obtained from a texture keep the
//! texture alive; `Get*` methods return an added reference. Every method
//! of every interface exists: the ones this implementation does not
//! support log their name once and fail with `D3DERR_INVALIDCALL`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use super::caps;
use super::device::Device;
use super::format::FormatInfo;
use super::gpu::Gpu;
use super::resources::{Buffer, BufferKind, Image, ImageKind, SurfaceRef};
use super::types::*;
use super::log_once;
use crate::mem::Fault;
use crate::win32::Process;
use crate::win32::abi::{Ctx, stdcall};
use crate::win32::com::{Guid, Interface, guid};
use crate::win32::table::HostTable;
use crate::win32::user32::window::{self, WindowedState};

const DLL: &str = "d3d8";

pub static IDIRECT3D8: Interface = Interface {
    name: "IDirect3D8",
    dll: DLL,
    methods: &[
        "QueryInterface", "AddRef", "Release", "RegisterSoftwareDevice", "GetAdapterCount", "GetAdapterIdentifier",
        "GetAdapterModeCount", "EnumAdapterModes", "GetAdapterDisplayMode", "CheckDeviceType", "CheckDeviceFormat",
        "CheckDeviceMultiSampleType", "CheckDepthStencilMatch", "GetDeviceCaps", "GetAdapterMonitor", "CreateDevice",
    ],
    iids: &[guid(0x1dd9_e8da, 0x1c77, 0x4d40, [0xb0, 0xcf, 0x98, 0xfe, 0xfd, 0xff, 0x95, 0x12])],
};

pub static IDIRECT3DDEVICE8: Interface = Interface {
    name: "IDirect3DDevice8",
    dll: DLL,
    methods: &[
        "QueryInterface", "AddRef", "Release", "TestCooperativeLevel", "GetAvailableTextureMem",
        "ResourceManagerDiscardBytes", "GetDirect3D", "GetDeviceCaps", "GetDisplayMode", "GetCreationParameters",
        "SetCursorProperties", "SetCursorPosition", "ShowCursor", "CreateAdditionalSwapChain", "Reset", "Present",
        "GetBackBuffer", "GetRasterStatus", "SetGammaRamp", "GetGammaRamp", "CreateTexture", "CreateVolumeTexture",
        "CreateCubeTexture", "CreateVertexBuffer", "CreateIndexBuffer", "CreateRenderTarget",
        "CreateDepthStencilSurface", "CreateImageSurface", "CopyRects", "UpdateTexture", "GetFrontBuffer",
        "SetRenderTarget", "GetRenderTarget", "GetDepthStencilSurface", "BeginScene", "EndScene", "Clear",
        "SetTransform", "GetTransform", "MultiplyTransform", "SetViewport", "GetViewport", "SetMaterial",
        "GetMaterial", "SetLight", "GetLight", "LightEnable", "GetLightEnable", "SetClipPlane", "GetClipPlane",
        "SetRenderState", "GetRenderState", "BeginStateBlock", "EndStateBlock", "ApplyStateBlock",
        "CaptureStateBlock", "DeleteStateBlock", "CreateStateBlock", "SetClipStatus", "GetClipStatus", "GetTexture",
        "SetTexture", "GetTextureStageState", "SetTextureStageState", "ValidateDevice", "GetInfo",
        "SetPaletteEntries", "GetPaletteEntries", "SetCurrentTexturePalette", "GetCurrentTexturePalette",
        "DrawPrimitive", "DrawIndexedPrimitive", "DrawPrimitiveUP", "DrawIndexedPrimitiveUP", "ProcessVertices",
        "CreateVertexShader", "SetVertexShader", "GetVertexShader", "DeleteVertexShader", "SetVertexShaderConstant",
        "GetVertexShaderConstant", "GetVertexShaderDeclaration", "GetVertexShaderFunction", "SetStreamSource",
        "GetStreamSource", "SetIndices", "GetIndices", "CreatePixelShader", "SetPixelShader", "GetPixelShader",
        "DeletePixelShader", "SetPixelShaderConstant", "GetPixelShaderConstant", "GetPixelShaderFunction",
        "DrawRectPatch", "DrawTriPatch", "DeletePatch",
    ],
    iids: &[guid(0x7385_e5df, 0x8fe8, 0x41d5, [0x86, 0xb6, 0xd7, 0xb4, 0x85, 0x47, 0xb6, 0xcf])],
};

const IID_RESOURCE: Guid = guid(0x1b36_bb7b, 0x09b7, 0x410a, [0xb4, 0x45, 0x7d, 0x14, 0x30, 0xd7, 0xb3, 0x3f]);
const IID_BASE_TEXTURE: Guid = guid(0xb421_1cfa, 0x51b9, 0x4a9f, [0xab, 0x78, 0xdb, 0x99, 0xb2, 0xbb, 0x67, 0x8e]);

pub static IDIRECT3DTEXTURE8: Interface = Interface {
    name: "IDirect3DTexture8",
    dll: DLL,
    methods: &[
        "QueryInterface", "AddRef", "Release", "GetDevice", "SetPrivateData", "GetPrivateData", "FreePrivateData",
        "SetPriority", "GetPriority", "PreLoad", "GetType", "SetLOD", "GetLOD", "GetLevelCount", "GetLevelDesc",
        "GetSurfaceLevel", "LockRect", "UnlockRect", "AddDirtyRect",
    ],
    iids: &[IID_RESOURCE, IID_BASE_TEXTURE, guid(0xe4cd_d575, 0x2866, 0x4f01, [0xb1, 0x2e, 0x7e, 0xec, 0xe1, 0xec, 0x93, 0x58])],
};

pub static IDIRECT3DCUBETEXTURE8: Interface = Interface {
    name: "IDirect3DCubeTexture8",
    dll: DLL,
    methods: &[
        "QueryInterface", "AddRef", "Release", "GetDevice", "SetPrivateData", "GetPrivateData", "FreePrivateData",
        "SetPriority", "GetPriority", "PreLoad", "GetType", "SetLOD", "GetLOD", "GetLevelCount", "GetLevelDesc",
        "GetCubeMapSurface", "LockRect", "UnlockRect", "AddDirtyRect",
    ],
    iids: &[IID_RESOURCE, IID_BASE_TEXTURE, guid(0x3ee5_b968, 0x2aca, 0x4c34, [0x8b, 0xb5, 0x7e, 0x0c, 0x3d, 0x19, 0xb7, 0x50])],
};

pub static IDIRECT3DVERTEXBUFFER8: Interface = Interface {
    name: "IDirect3DVertexBuffer8",
    dll: DLL,
    methods: &[
        "QueryInterface", "AddRef", "Release", "GetDevice", "SetPrivateData", "GetPrivateData", "FreePrivateData",
        "SetPriority", "GetPriority", "PreLoad", "GetType", "Lock", "Unlock", "GetDesc",
    ],
    iids: &[IID_RESOURCE, guid(0x8aee_eac7, 0x05f9, 0x44d4, [0xb5, 0x91, 0x00, 0x0b, 0x0d, 0xf1, 0xcb, 0x95])],
};

pub static IDIRECT3DINDEXBUFFER8: Interface = Interface {
    name: "IDirect3DIndexBuffer8",
    dll: DLL,
    methods: &[
        "QueryInterface", "AddRef", "Release", "GetDevice", "SetPrivateData", "GetPrivateData", "FreePrivateData",
        "SetPriority", "GetPriority", "PreLoad", "GetType", "Lock", "Unlock", "GetDesc",
    ],
    iids: &[IID_RESOURCE, guid(0x0e68_9c9a, 0x053d, 0x44a0, [0x9d, 0x92, 0xdb, 0x0e, 0x3d, 0x75, 0x0f, 0x86])],
};

pub static IDIRECT3DSURFACE8: Interface = Interface {
    name: "IDirect3DSurface8",
    dll: DLL,
    methods: &[
        "QueryInterface", "AddRef", "Release", "GetDevice", "SetPrivateData", "GetPrivateData", "FreePrivateData",
        "GetContainer", "GetDesc", "LockRect", "UnlockRect",
    ],
    iids: &[guid(0xb96e_ebca, 0xb326, 0x4ea5, [0x88, 0x2f, 0x2f, 0xf5, 0xba, 0xe0, 0x21, 0xdd])],
};

#[cfg(test)]
pub static INTERFACES: [&Interface; 7] = [
    &IDIRECT3D8,
    &IDIRECT3DDEVICE8,
    &IDIRECT3DTEXTURE8,
    &IDIRECT3DCUBETEXTURE8,
    &IDIRECT3DVERTEXBUFFER8,
    &IDIRECT3DINDEXBUFFER8,
    &IDIRECT3DSURFACE8,
];

// ------------------------------------------------------------ host objects

/// Host state of the `IDirect3D8` object.
pub struct Direct3D;

/// Application data attached with `SetPrivateData`, and the priority and
/// LOD values, which only round-trip.
#[derive(Default)]
struct Extra {
    private: HashMap<Guid, Vec<u8>>,
    priority: u32,
    lod: u32,
}

#[derive(Default)]
struct Bindings {
    textures: [u32; 8],
    streams: [u32; 16],
    indices: u32,
    render_target: u32,
    depth_stencil: u32,
}

/// Host state of an `IDirect3DDevice8` object.
pub struct DeviceCom {
    pub device: Arc<Device>,
    process: Arc<Process>,
    /// Guest address of the device object.
    this: AtomicU32,
    /// The `IDirect3D8` that created the device (one reference held).
    d3d: u32,
    images: Mutex<HashMap<u64, u32>>,
    buffers: Mutex<HashMap<u64, u32>>,
    surfaces: Mutex<HashMap<(u64, u32, u32), u32>>,
    bound: Mutex<Bindings>,
    /// The device window as it was before full screen took it over.
    windowed: Mutex<Option<WindowedState>>,
}

impl Drop for DeviceCom {
    fn drop(&mut self) {
        let bound = std::mem::take(&mut *self.bound.lock().unwrap());
        let com = &self.process.com;
        for this in bound.textures.iter().chain(bound.streams.iter()).chain([bound.indices, bound.render_target, bound.depth_stencil].iter()) {
            if *this != 0 {
                com.release(&self.process, *this);
            }
        }
        com.release(&self.process, self.d3d);
    }
}

/// Host state of a texture, cube texture, vertex buffer or index buffer.
pub struct ResourceCom<T: Send + Sync + 'static> {
    pub res: Arc<T>,
    dev: Arc<DeviceCom>,
    extra: Mutex<Extra>,
}

pub type ImageCom = ResourceCom<Image>;
pub type BufferCom = ResourceCom<Buffer>;

impl<T: Send + Sync + 'static> Drop for ResourceCom<T> {
    fn drop(&mut self) {
        let any: &dyn std::any::Any = &*self.res;
        if let Some(image) = any.downcast_ref::<Image>() {
            self.dev.images.lock().unwrap().remove(&image.id);
        } else if let Some(buffer) = any.downcast_ref::<Buffer>() {
            self.dev.buffers.lock().unwrap().remove(&buffer.id);
        }
    }
}

/// Host state of an `IDirect3DSurface8`.
pub struct SurfaceCom {
    pub surface: SurfaceRef,
    /// Texture holding the surface (a reference is held), or 0.
    container: u32,
    dev: Arc<DeviceCom>,
    extra: Mutex<Extra>,
}

impl Drop for SurfaceCom {
    fn drop(&mut self) {
        let s = &self.surface;
        self.dev.surfaces.lock().unwrap().remove(&(s.image.id, s.face, s.level));
        if self.container != 0 {
            self.dev.process.com.release(&self.dev.process, self.container);
        }
    }
}

fn get<T: Send + Sync + 'static>(ctx: &Ctx, this: u32) -> Option<Arc<T>> {
    ctx.process.com.get::<T>(this)
}

fn new_object(ctx: &Ctx, interface: &'static Interface, host: Arc<dyn std::any::Any + Send + Sync>) -> u32 {
    ctx.process.com.create(ctx.process, interface, host).unwrap_or(0)
}

/// The guest object for an image (created when the guest has none).
fn image_object(ctx: &Ctx, dev: &Arc<DeviceCom>, image: &Arc<Image>) -> u32 {
    if let Some(&this) = dev.images.lock().unwrap().get(&image.id)
        && ctx.process.com.is_live(this)
    {
        return this;
    }
    let interface = if image.kind == ImageKind::Cube { &IDIRECT3DCUBETEXTURE8 } else { &IDIRECT3DTEXTURE8 };
    let host = Arc::new(ResourceCom { res: image.clone(), dev: dev.clone(), extra: Mutex::default() });
    let this = new_object(ctx, interface, host);
    dev.images.lock().unwrap().insert(image.id, this);
    this
}

fn buffer_object(ctx: &Ctx, dev: &Arc<DeviceCom>, buffer: &Arc<Buffer>) -> u32 {
    if let Some(&this) = dev.buffers.lock().unwrap().get(&buffer.id)
        && ctx.process.com.is_live(this)
    {
        return this;
    }
    let interface = if buffer.kind == BufferKind::Vertex { &IDIRECT3DVERTEXBUFFER8 } else { &IDIRECT3DINDEXBUFFER8 };
    let host = Arc::new(ResourceCom { res: buffer.clone(), dev: dev.clone(), extra: Mutex::default() });
    let this = new_object(ctx, interface, host);
    dev.buffers.lock().unwrap().insert(buffer.id, this);
    this
}

/// The surface object for `surface` with an added reference.
fn surface_object(ctx: &Ctx, dev: &Arc<DeviceCom>, surface: &SurfaceRef) -> u32 {
    let key = (surface.image.id, surface.face, surface.level);
    if let Some(&this) = dev.surfaces.lock().unwrap().get(&key)
        && ctx.process.com.is_live(this)
    {
        ctx.process.com.add_ref(this);
        return this;
    }
    let container = if surface.image.kind == ImageKind::Surface {
        0
    } else {
        let this = image_object(ctx, dev, &surface.image);
        ctx.process.com.add_ref(this);
        this
    };
    let host = Arc::new(SurfaceCom { surface: surface.clone(), container, dev: dev.clone(), extra: Mutex::default() });
    let this = new_object(ctx, &IDIRECT3DSURFACE8, host);
    dev.surfaces.lock().unwrap().insert(key, this);
    this
}

/// Replaces a bound guest reference, adding one to the new object and
/// releasing the old one.
fn rebind(ctx: &Ctx, slot: &mut u32, this: u32) {
    if this != 0 {
        ctx.process.com.add_ref(this);
    }
    let old = std::mem::replace(slot, this);
    if old != 0 {
        ctx.process.com.release(ctx.process, old);
    }
}

fn read_words(ctx: &Ctx, addr: u32, n: usize) -> Result<Vec<u32>, Fault> {
    (0..n).map(|i| ctx.mem().read_u32(addr + 4 * i as u32)).collect()
}

fn read_floats(ctx: &Ctx, addr: u32, n: usize) -> Result<Vec<f32>, Fault> {
    Ok(read_words(ctx, addr, n)?.into_iter().map(f32::from_bits).collect())
}

fn write_words(ctx: &Ctx, addr: u32, words: &[u32]) -> Result<(), Fault> {
    for (i, w) in words.iter().enumerate() {
        ctx.mem().write_u32(addr + 4 * i as u32, *w)?;
    }
    Ok(())
}

fn read_rect(ctx: &Ctx, addr: u32) -> Result<Option<Rect>, Fault> {
    if addr == 0 {
        return Ok(None);
    }
    let w = read_words(ctx, addr, 4)?;
    Ok(Some(Rect::from_words([w[0], w[1], w[2], w[3]])))
}

fn hr(r: Result<(), HResult>) -> u32 {
    r.err().unwrap_or(D3D_OK)
}

macro_rules! or_invalid {
    ($e:expr) => {
        match $e {
            Some(v) => v,
            None => return Ok(D3DERR_INVALIDCALL),
        }
    };
}

macro_rules! unimplemented_method {
    ($table:expr, $iface:expr, $method:literal $(, $arg:ident)*) => {{
        #[allow(unused_variables)]
        fn not_implemented(_ctx: &mut Ctx, this: u32 $(, $arg: u32)*) -> u32 {
            log_once(concat!($method, " (not implemented)"));
            D3DERR_INVALIDCALL
        }
        $iface.register($table, $method, stdcall!(not_implemented));
    }};
}

// ------------------------------------------------------------------ d3d8.dll

/// `Direct3DCreate8`: the `IDirect3D8` object, or null when no Metal
/// device exists.
pub fn direct3d_create8(ctx: &mut Ctx, sdk_version: u32) -> u32 {
    if sdk_version != D3D_SDK_VERSION && sdk_version != 120 {
        eprintln!("d3d8: Direct3DCreate8 with SDK version {sdk_version}");
    }
    if Gpu::shared().is_none() {
        eprintln!("d3d8: no Metal device; Direct3DCreate8 fails");
        return 0;
    }
    new_object(ctx, &IDIRECT3D8, Arc::new(Direct3D))
}

// --------------------------------------------------------------- IDirect3D8

fn d3d_get_adapter_count(_ctx: &mut Ctx, _this: u32) -> u32 {
    1
}

fn d3d_get_adapter_identifier(ctx: &mut Ctx, _this: u32, adapter: u32, _flags: u32, out: u32) -> Result<u32, Fault> {
    if adapter != 0 || out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    ctx.mem().write_bytes(out, &caps::adapter_identifier())?;
    Ok(D3D_OK)
}

fn d3d_get_adapter_mode_count(_ctx: &mut Ctx, _this: u32, adapter: u32) -> u32 {
    if adapter != 0 { 0 } else { caps::modes().len() as u32 }
}

fn d3d_enum_adapter_modes(ctx: &mut Ctx, _this: u32, adapter: u32, mode: u32, out: u32) -> Result<u32, Fault> {
    let modes = caps::modes();
    let Some(&(w, h, r, f)) = modes.get(mode as usize).filter(|_| adapter == 0) else { return Ok(D3DERR_INVALIDCALL) };
    write_words(ctx, out, &[w, h, r, f])?;
    Ok(D3D_OK)
}

fn d3d_get_adapter_display_mode(ctx: &mut Ctx, _this: u32, adapter: u32, out: u32) -> Result<u32, Fault> {
    if adapter != 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let (w, h, r, f) = caps::desktop_mode(ctx);
    write_words(ctx, out, &[w, h, r, f])?;
    Ok(D3D_OK)
}

/// A full-screen device switches the display to its back buffer's mode and
/// turns its window into a frameless one covering the screen; a windowed
/// one runs in the desktop's mode, in the window as it was. As in Windows.
fn apply_display_mode(ctx: &mut Ctx, params: &PresentParameters, focus: u32, saved: &mut Option<WindowedState>) {
    set_display_mode(ctx, params);
    let window = if params.device_window != 0 { params.device_window } else { focus };
    if params.windowed == 0 {
        let entered = window::enter_fullscreen(ctx, window, params.back_buffer_width, params.back_buffer_height);
        if saved.is_none() {
            *saved = entered;
        }
    } else if let Some(state) = saved.take() {
        window::leave_fullscreen(ctx, state);
    }
}

fn set_display_mode(ctx: &mut Ctx, params: &PresentParameters) {
    use crate::win32::user32::misc;
    let current = misc::current_display_mode(ctx);
    let wanted = if params.windowed != 0 {
        crate::win32::user32::user(ctx).native_mode
    } else {
        let mut mode = current;
        mode.width = params.back_buffer_width;
        mode.height = params.back_buffer_height;
        mode.bits = if FormatInfo::of(params.back_buffer_format).is_some_and(|f| f.bits == 16) { 16 } else { 32 };
        mode
    };
    if wanted != current {
        misc::set_display_mode(ctx, wanted);
    }
}

fn d3d_check_device_type(_ctx: &mut Ctx, _this: u32, adapter: u32, dev_type: u32, display: u32, back: u32, _windowed: u32) -> u32 {
    let ok_back = back == display || (display == fmt::X8R8G8B8 && back == fmt::A8R8G8B8);
    if adapter == 0 && dev_type == DEVTYPE_HAL && caps::ADAPTER_FORMATS.contains(&display) && ok_back {
        D3D_OK
    } else {
        D3DERR_NOTAVAILABLE
    }
}

fn d3d_check_device_format(_ctx: &mut Ctx, _this: u32, adapter: u32, _dev_type: u32, adapter_format: u32, usage: u32, rtype: u32, format: u32) -> u32 {
    if adapter != 0 {
        return D3DERR_INVALIDCALL;
    }
    caps::check_device_format(adapter_format, usage, rtype, format)
}

fn d3d_check_multisample(_ctx: &mut Ctx, _this: u32, _adapter: u32, _dev_type: u32, _format: u32, _windowed: u32, kind: u32) -> u32 {
    if kind == 0 { D3D_OK } else { D3DERR_NOTAVAILABLE }
}

fn d3d_check_depth_stencil_match(_ctx: &mut Ctx, _this: u32, _adapter: u32, _dev_type: u32, _adapter_format: u32, _rt: u32, ds: u32) -> u32 {
    if super::format::DEPTH_FORMATS.contains(&ds) { D3D_OK } else { D3DERR_NOTAVAILABLE }
}

fn d3d_get_device_caps(ctx: &mut Ctx, _this: u32, adapter: u32, _dev_type: u32, out: u32) -> Result<u32, Fault> {
    if adapter != 0 || out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    write_words(ctx, out, &caps::device_caps())?;
    Ok(D3D_OK)
}

fn d3d_get_adapter_monitor(_ctx: &mut Ctx, _this: u32, adapter: u32) -> u32 {
    if adapter == 0 { 0x0001_0001 } else { 0 }
}

fn d3d_create_device(ctx: &mut Ctx, this: u32, adapter: u32, dev_type: u32, focus: u32, behavior: u32, params: u32, out: u32) -> Result<u32, Fault> {
    if adapter != 0 || params == 0 || out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    ctx.mem().write_u32(out, 0)?;
    if dev_type != DEVTYPE_HAL {
        return Ok(D3DERR_NOTAVAILABLE);
    }
    let pp = PresentParameters::from_words(&read_words(ctx, params, 13)?);
    let gpu = or_invalid!(Gpu::shared());
    let device = match Device::new(gpu, ctx.process.arc(), &pp, focus, behavior) {
        Ok(d) => d,
        Err(e) => return Ok(e),
    };
    // D3D fills in the defaults it chose.
    let chosen = device.params();
    write_words(ctx, params, &chosen.to_words())?;
    let mut windowed = None;
    apply_display_mode(ctx, &chosen, focus, &mut windowed);
    ctx.process.com.add_ref(this);
    let host = Arc::new(DeviceCom {
        device,
        process: ctx.process.arc(),
        this: AtomicU32::new(0),
        d3d: this,
        images: Mutex::default(),
        buffers: Mutex::default(),
        surfaces: Mutex::default(),
        bound: Mutex::default(),
        windowed: Mutex::new(windowed),
    });
    let dev = new_object(ctx, &IDIRECT3DDEVICE8, host.clone());
    host.this.store(dev, Ordering::Relaxed);
    ctx.mem().write_u32(out, dev)?;
    Ok(if dev == 0 { E_OUTOFMEMORY } else { D3D_OK })
}

// ------------------------------------------------------- IDirect3DDevice8

fn dev(ctx: &Ctx, this: u32) -> Option<Arc<DeviceCom>> {
    get::<DeviceCom>(ctx, this)
}

fn dev_test_cooperative_level(_ctx: &mut Ctx, _this: u32) -> u32 {
    D3D_OK
}

fn dev_get_available_texture_mem(_ctx: &mut Ctx, _this: u32) -> u32 {
    256 << 20
}

fn dev_resource_manager_discard_bytes(_ctx: &mut Ctx, _this: u32, _bytes: u32) -> u32 {
    D3D_OK
}

fn dev_get_direct3d(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    ctx.process.com.add_ref(d.d3d);
    ctx.mem().write_u32(out, d.d3d)?;
    Ok(D3D_OK)
}

fn dev_get_device_caps(ctx: &mut Ctx, _this: u32, out: u32) -> Result<u32, Fault> {
    write_words(ctx, out, &caps::device_caps())?;
    Ok(D3D_OK)
}

fn dev_get_display_mode(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let p = d.device.params();
    if p.windowed != 0 {
        let (w, h, r, f) = caps::desktop_mode(ctx);
        write_words(ctx, out, &[w, h, r, f])?;
    } else {
        write_words(ctx, out, &[p.back_buffer_width, p.back_buffer_height, 60, p.back_buffer_format])?;
    }
    Ok(D3D_OK)
}

fn dev_get_creation_parameters(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let (a, t, w, b) = d.device.creation;
    write_words(ctx, out, &[a, t, w, b])?;
    Ok(D3D_OK)
}

fn dev_set_cursor_properties(_ctx: &mut Ctx, _this: u32, _x: u32, _y: u32, _surface: u32) -> u32 {
    log_once("IDirect3DDevice8::SetCursorProperties (hardware cursor not drawn)");
    D3D_OK
}

fn dev_set_cursor_position(_ctx: &mut Ctx, _this: u32, _x: u32, _y: u32, _flags: u32) {}

fn dev_show_cursor(_ctx: &mut Ctx, _this: u32, _show: u32) -> u32 {
    0
}

fn dev_reset(ctx: &mut Ctx, this: u32, params: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let pp = PresentParameters::from_words(&read_words(ctx, params, 13)?);
    // Reset drops every binding.
    let bound = std::mem::take(&mut *d.bound.lock().unwrap());
    for this in bound.textures.iter().chain(bound.streams.iter()).chain([bound.indices, bound.render_target, bound.depth_stencil].iter()) {
        if *this != 0 {
            ctx.process.com.release(ctx.process, *this);
        }
    }
    let r = d.device.reset(&pp);
    if r == D3D_OK {
        let chosen = d.device.params();
        write_words(ctx, params, &chosen.to_words())?;
        let mut windowed = *d.windowed.lock().unwrap();
        apply_display_mode(ctx, &chosen, d.device.creation.2, &mut windowed);
        *d.windowed.lock().unwrap() = windowed;
    }
    Ok(r)
}

fn dev_present(ctx: &mut Ctx, this: u32, _src: u32, _dst: u32, _window: u32, _dirty: u32) -> u32 {
    match dev(ctx, this) {
        Some(d) => d.device.present(),
        None => D3DERR_INVALIDCALL,
    }
}

fn dev_get_back_buffer(ctx: &mut Ctx, this: u32, index: u32, _kind: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    if index != 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let s = surface_object(ctx, &d, &SurfaceRef::whole(d.device.back_buffer()));
    ctx.mem().write_u32(out, s)?;
    Ok(D3D_OK)
}

fn dev_get_raster_status(ctx: &mut Ctx, _this: u32, out: u32) -> Result<u32, Fault> {
    write_words(ctx, out, &[0, 0])?;
    Ok(D3D_OK)
}

fn dev_set_gamma_ramp(ctx: &mut Ctx, this: u32, _flags: u32, ramp: u32) -> Result<(), Fault> {
    if let Some(d) = dev(ctx, this) {
        let bytes = ctx.mem().read_bytes(ramp, 1536)?;
        let words: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        d.device.set_gamma_ramp(&words);
    }
    Ok(())
}

fn dev_get_gamma_ramp(ctx: &mut Ctx, this: u32, ramp: u32) -> Result<(), Fault> {
    if let Some(d) = dev(ctx, this) {
        let bytes: Vec<u8> = d.device.gamma_ramp().iter().flat_map(|v| v.to_le_bytes()).collect();
        ctx.mem().write_bytes(ramp, &bytes)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn create_image_common(ctx: &mut Ctx, this: u32, kind: ImageKind, w: u32, h: u32, levels: u32, usage: u32, format: u32, pool: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    if out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    ctx.mem().write_u32(out, 0)?;
    let image = match d.device.create_image(kind, w, h, levels, usage, format, pool) {
        Ok(i) => i,
        Err(e) => return Ok(e),
    };
    let result = if kind == ImageKind::Surface {
        // A new surface object starts with one reference.
        surface_object(ctx, &d, &SurfaceRef::whole(image))
    } else {
        image_object(ctx, &d, &image)
    };
    ctx.mem().write_u32(out, result)?;
    Ok(D3D_OK)
}

#[allow(clippy::too_many_arguments)]
fn dev_create_texture(ctx: &mut Ctx, this: u32, w: u32, h: u32, levels: u32, usage: u32, format: u32, pool: u32, out: u32) -> Result<u32, Fault> {
    create_image_common(ctx, this, ImageKind::Texture, w, h, levels, usage, format, pool, out)
}

fn dev_create_cube_texture(ctx: &mut Ctx, this: u32, edge: u32, levels: u32, usage: u32, format: u32, pool: u32, out: u32) -> Result<u32, Fault> {
    create_image_common(ctx, this, ImageKind::Cube, edge, edge, levels, usage, format, pool, out)
}

fn dev_create_vertex_buffer(ctx: &mut Ctx, this: u32, length: u32, usage: u32, fvf: u32, pool: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    ctx.mem().write_u32(out, 0)?;
    let b = match d.device.create_buffer(BufferKind::Vertex, length, usage, fvf, pool) {
        Ok(b) => b,
        Err(e) => return Ok(e),
    };
    let obj = buffer_object(ctx, &d, &b);
    ctx.mem().write_u32(out, obj)?;
    Ok(D3D_OK)
}

fn dev_create_index_buffer(ctx: &mut Ctx, this: u32, length: u32, usage: u32, format: u32, pool: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    ctx.mem().write_u32(out, 0)?;
    let b = match d.device.create_buffer(BufferKind::Index, length, usage, format, pool) {
        Ok(b) => b,
        Err(e) => return Ok(e),
    };
    let obj = buffer_object(ctx, &d, &b);
    ctx.mem().write_u32(out, obj)?;
    Ok(D3D_OK)
}

fn dev_create_render_target(ctx: &mut Ctx, this: u32, w: u32, h: u32, format: u32, _ms: u32, _lockable: u32, out: u32) -> Result<u32, Fault> {
    create_image_common(ctx, this, ImageKind::Surface, w, h, 1, USAGE_RENDERTARGET, format, POOL_DEFAULT, out)
}

fn dev_create_depth_stencil_surface(ctx: &mut Ctx, this: u32, w: u32, h: u32, format: u32, _ms: u32, out: u32) -> Result<u32, Fault> {
    if !super::format::DEPTH_FORMATS.contains(&format) {
        return Ok(D3DERR_INVALIDCALL);
    }
    create_image_common(ctx, this, ImageKind::Surface, w, h, 1, USAGE_DEPTHSTENCIL, format, POOL_DEFAULT, out)
}

fn dev_create_image_surface(ctx: &mut Ctx, this: u32, w: u32, h: u32, format: u32, out: u32) -> Result<u32, Fault> {
    create_image_common(ctx, this, ImageKind::Surface, w, h, 1, 0, format, POOL_SYSTEMMEM, out)
}

fn dev_copy_rects(ctx: &mut Ctx, _this: u32, src: u32, rects: u32, count: u32, dst: u32, points: u32) -> Result<u32, Fault> {
    let s = or_invalid!(get::<SurfaceCom>(ctx, src));
    let t = or_invalid!(get::<SurfaceCom>(ctx, dst));
    let (sw, sh) = s.surface.size();
    let list: Vec<(Rect, u32, u32)> = if count == 0 || rects == 0 {
        vec![(Rect::new(0, 0, sw as i32, sh as i32), 0, 0)]
    } else {
        let mut v = Vec::new();
        for i in 0..count {
            let r = read_rect(ctx, rects + 16 * i)?.unwrap();
            let (x, y) = if points != 0 {
                (ctx.mem().read_u32(points + 8 * i)?, ctx.mem().read_u32(points + 8 * i + 4)?)
            } else {
                (r.left as u32, r.top as u32)
            };
            v.push((r, x, y));
        }
        v
    };
    for (r, x, y) in list {
        let res = s.surface.image.copy_rect_to(s.surface.face, s.surface.level, r, &t.surface.image, t.surface.face, t.surface.level, x, y);
        if let Err(e) = res {
            return Ok(e);
        }
    }
    Ok(D3D_OK)
}

fn dev_update_texture(ctx: &mut Ctx, _this: u32, src: u32, dst: u32) -> u32 {
    let (Some(s), Some(t)) = (get::<ImageCom>(ctx, src), get::<ImageCom>(ctx, dst)) else { return D3DERR_INVALIDCALL };
    let (s, t) = (&s.res, &t.res);
    if s.kind != t.kind || s.format != t.format || s.width != t.width || s.height != t.height {
        return D3DERR_INVALIDCALL;
    }
    for face in 0..s.faces() {
        for level in 0..s.levels.min(t.levels) {
            let (w, h) = s.level_size(level);
            if let Err(e) = s.copy_rect_to(face, level, Rect::new(0, 0, w as i32, h as i32), t, face, level, 0, 0) {
                return e;
            }
        }
    }
    D3D_OK
}

fn dev_get_front_buffer(ctx: &mut Ctx, this: u32, dst: u32) -> u32 {
    let (Some(d), Some(t)) = (dev(ctx, this), get::<SurfaceCom>(ctx, dst)) else { return D3DERR_INVALIDCALL };
    let back = SurfaceRef::whole(d.device.back_buffer());
    let pixels = d.device.read_surface(&back);
    let (w, h) = back.size();
    let (tw, th) = t.surface.size();
    if t.surface.image.format != fmt::A8R8G8B8 || tw < w || th < h {
        return D3DERR_INVALIDCALL;
    }
    let Ok((ptr, pitch)) = t.surface.image.lock(t.surface.face, t.surface.level, None, 0) else { return D3DERR_INVALIDCALL };
    for y in 0..h {
        let row: Vec<u8> = pixels[(y * w) as usize..((y + 1) * w) as usize].iter().flat_map(|p| p.to_le_bytes()).collect();
        let _ = ctx.mem().write_bytes(ptr + y * pitch, &row);
    }
    hr(t.surface.image.unlock(t.surface.face, t.surface.level))
}

fn dev_set_render_target(ctx: &mut Ctx, this: u32, rt: u32, ds: u32) -> u32 {
    let Some(d) = dev(ctx, this) else { return D3DERR_INVALIDCALL };
    let rt_s = if rt != 0 {
        match get::<SurfaceCom>(ctx, rt) {
            Some(s) => Some(s.surface.clone()),
            None => return D3DERR_INVALIDCALL,
        }
    } else {
        None
    };
    let ds_s = if ds != 0 {
        match get::<SurfaceCom>(ctx, ds) {
            Some(s) => Some(s.surface.clone()),
            None => return D3DERR_INVALIDCALL,
        }
    } else {
        None
    };
    let r = d.device.set_render_target(rt_s, ds_s);
    if r == D3D_OK {
        let mut bound = d.bound.lock().unwrap();
        if rt != 0 {
            rebind(ctx, &mut bound.render_target, rt);
        }
        rebind(ctx, &mut bound.depth_stencil, ds);
    }
    r
}

fn dev_get_render_target(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let s = surface_object(ctx, &d, &d.device.render_target());
    ctx.mem().write_u32(out, s)?;
    Ok(D3D_OK)
}

fn dev_get_depth_stencil_surface(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    match d.device.depth_stencil() {
        Some(ds) => {
            let s = surface_object(ctx, &d, &ds);
            ctx.mem().write_u32(out, s)?;
            Ok(D3D_OK)
        }
        None => {
            ctx.mem().write_u32(out, 0)?;
            Ok(D3DERR_NOTFOUND)
        }
    }
}

fn dev_begin_scene(ctx: &mut Ctx, this: u32) -> u32 {
    dev(ctx, this).map_or(D3DERR_INVALIDCALL, |d| d.device.begin_scene())
}

fn dev_end_scene(ctx: &mut Ctx, this: u32) -> u32 {
    dev(ctx, this).map_or(D3DERR_INVALIDCALL, |d| d.device.end_scene())
}

fn dev_clear(ctx: &mut Ctx, this: u32, count: u32, rects: u32, flags: u32, color: u32, z: f32, stencil: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let mut list = Vec::new();
    if rects != 0 {
        for i in 0..count {
            list.push(read_rect(ctx, rects + 16 * i)?.unwrap());
        }
    }
    Ok(d.device.clear(&list, flags, color, z, stencil))
}

fn read_matrix(ctx: &Ctx, addr: u32) -> Result<Matrix, Fault> {
    let v = read_floats(ctx, addr, 16)?;
    let mut m = [0.0; 16];
    m.copy_from_slice(&v);
    Ok(m)
}

fn dev_set_transform(ctx: &mut Ctx, this: u32, kind: u32, m: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    Ok(d.device.set_transform(kind, &read_matrix(ctx, m)?))
}

fn dev_get_transform(ctx: &mut Ctx, this: u32, kind: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let m = or_invalid!(d.device.transform(kind));
    write_words(ctx, out, &m.map(f32::to_bits))?;
    Ok(D3D_OK)
}

fn dev_multiply_transform(ctx: &mut Ctx, this: u32, kind: u32, m: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    Ok(d.device.multiply_transform(kind, &read_matrix(ctx, m)?))
}

fn dev_set_viewport(ctx: &mut Ctx, this: u32, vp: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let w = read_words(ctx, vp, 6)?;
    Ok(d.device.set_viewport(Viewport { x: w[0], y: w[1], width: w[2], height: w[3], min_z: f32::from_bits(w[4]), max_z: f32::from_bits(w[5]) }))
}

fn dev_get_viewport(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let v = d.device.viewport();
    write_words(ctx, out, &[v.x, v.y, v.width, v.height, v.min_z.to_bits(), v.max_z.to_bits()])?;
    Ok(D3D_OK)
}

fn dev_set_material(ctx: &mut Ctx, this: u32, m: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    d.device.set_material(Material::from_floats(&read_floats(ctx, m, 17)?));
    Ok(D3D_OK)
}

fn dev_get_material(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    write_words(ctx, out, &d.device.material().to_floats().map(f32::to_bits))?;
    Ok(D3D_OK)
}

fn dev_set_light(ctx: &mut Ctx, this: u32, index: u32, light: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    Ok(d.device.set_light(index, Light::from_words(&read_words(ctx, light, 26)?)))
}

fn dev_get_light(ctx: &mut Ctx, this: u32, index: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let (l, _) = or_invalid!(d.device.light(index));
    write_words(ctx, out, &l.to_words())?;
    Ok(D3D_OK)
}

fn dev_light_enable(ctx: &mut Ctx, this: u32, index: u32, enable: u32) -> u32 {
    dev(ctx, this).map_or(D3DERR_INVALIDCALL, |d| d.device.light_enable(index, enable != 0))
}

fn dev_get_light_enable(ctx: &mut Ctx, this: u32, index: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let (_, on) = or_invalid!(d.device.light(index));
    ctx.mem().write_u32(out, u32::from(on))?;
    Ok(D3D_OK)
}

fn dev_set_clip_plane(ctx: &mut Ctx, this: u32, index: u32, plane: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let p = read_floats(ctx, plane, 4)?;
    Ok(d.device.set_clip_plane(index, [p[0], p[1], p[2], p[3]]))
}

fn dev_get_clip_plane(ctx: &mut Ctx, this: u32, index: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let p = or_invalid!(d.device.clip_plane(index));
    write_words(ctx, out, &p.map(f32::to_bits))?;
    Ok(D3D_OK)
}

fn dev_set_render_state(ctx: &mut Ctx, this: u32, state: u32, value: u32) -> u32 {
    dev(ctx, this).map_or(D3DERR_INVALIDCALL, |d| d.device.set_render_state(state, value))
}

fn dev_get_render_state(ctx: &mut Ctx, this: u32, state: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let v = or_invalid!(d.device.render_state(state));
    ctx.mem().write_u32(out, v)?;
    Ok(D3D_OK)
}

fn dev_set_clip_status(ctx: &mut Ctx, this: u32, status: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let w = read_words(ctx, status, 2)?;
    d.device.set_clip_status([w[0], w[1]]);
    Ok(D3D_OK)
}

fn dev_get_clip_status(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    write_words(ctx, out, &d.device.clip_status())?;
    Ok(D3D_OK)
}

fn dev_get_texture(ctx: &mut Ctx, this: u32, stage: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let obj = match d.device.texture(stage) {
        Some(img) => {
            let o = image_object(ctx, &d, &img);
            ctx.process.com.add_ref(o);
            o
        }
        None => 0,
    };
    ctx.mem().write_u32(out, obj)?;
    Ok(D3D_OK)
}

fn dev_set_texture(ctx: &mut Ctx, this: u32, stage: u32, texture: u32) -> u32 {
    let Some(d) = dev(ctx, this) else { return D3DERR_INVALIDCALL };
    if stage >= 8 {
        return D3DERR_INVALIDCALL;
    }
    let image = if texture != 0 {
        match get::<ImageCom>(ctx, texture) {
            Some(t) => Some(t.res.clone()),
            None => return D3DERR_INVALIDCALL,
        }
    } else {
        None
    };
    let r = d.device.set_texture(stage, image);
    if r == D3D_OK {
        rebind(ctx, &mut d.bound.lock().unwrap().textures[stage as usize], texture);
    }
    r
}

fn dev_get_texture_stage_state(ctx: &mut Ctx, this: u32, stage: u32, kind: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let v = or_invalid!(d.device.texture_stage_state(stage, kind));
    ctx.mem().write_u32(out, v)?;
    Ok(D3D_OK)
}

fn dev_set_texture_stage_state(ctx: &mut Ctx, this: u32, stage: u32, kind: u32, value: u32) -> u32 {
    dev(ctx, this).map_or(D3DERR_INVALIDCALL, |d| d.device.set_texture_stage_state(stage, kind, value))
}

fn dev_validate_device(ctx: &mut Ctx, _this: u32, passes: u32) -> Result<u32, Fault> {
    if passes != 0 {
        ctx.mem().write_u32(passes, 1)?;
    }
    Ok(D3D_OK)
}

fn dev_get_info(_ctx: &mut Ctx, _this: u32, _id: u32, _data: u32, _size: u32) -> u32 {
    // S_FALSE: no information of this kind.
    1
}

fn dev_set_palette_entries(ctx: &mut Ctx, this: u32, index: u32, entries: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    d.device.set_palette(index, ctx.mem().read_bytes(entries, 1024)?);
    Ok(D3D_OK)
}

fn dev_get_palette_entries(ctx: &mut Ctx, this: u32, index: u32, entries: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let p = or_invalid!(d.device.palette(index));
    ctx.mem().write_bytes(entries, &p)?;
    Ok(D3D_OK)
}

fn dev_set_current_texture_palette(ctx: &mut Ctx, this: u32, index: u32) -> u32 {
    match dev(ctx, this) {
        Some(d) => {
            d.device.with_state(|s| s.palette = index);
            D3D_OK
        }
        None => D3DERR_INVALIDCALL,
    }
}

fn dev_get_current_texture_palette(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    ctx.mem().write_u32(out, d.device.with_state(|s| s.palette))?;
    Ok(D3D_OK)
}

fn dev_draw_primitive(ctx: &mut Ctx, this: u32, pt: u32, start: u32, count: u32) -> u32 {
    dev(ctx, this).map_or(D3DERR_INVALIDCALL, |d| d.device.draw_primitive(pt, start, count))
}

fn dev_draw_indexed_primitive(ctx: &mut Ctx, this: u32, pt: u32, min: u32, num: u32, start: u32, count: u32) -> u32 {
    dev(ctx, this).map_or(D3DERR_INVALIDCALL, |d| d.device.draw_indexed_primitive(pt, min, num, start, count))
}

fn dev_draw_primitive_up(ctx: &mut Ctx, this: u32, pt: u32, count: u32, data: u32, stride: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let bytes = ctx.mem().read_bytes(data, vertex_count(pt, count) * stride)?;
    let r = d.device.draw_primitive_up(pt, count, &bytes, stride);
    let old = std::mem::take(&mut d.bound.lock().unwrap().streams[0]);
    release_slot(ctx, old);
    Ok(r)
}

/// Releases a bound reference and returns the empty slot value.
fn release_slot(ctx: &Ctx, this: u32) -> u32 {
    if this != 0 {
        ctx.process.com.release(ctx.process, this);
    }
    0
}

#[allow(clippy::too_many_arguments)]
fn dev_draw_indexed_primitive_up(ctx: &mut Ctx, this: u32, pt: u32, min: u32, num: u32, count: u32, indices: u32, index_format: u32, data: u32, stride: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let isize = if index_format == fmt::INDEX32 { 4 } else { 2 };
    let ibytes = ctx.mem().read_bytes(indices, vertex_count(pt, count) * isize)?;
    let vbytes = ctx.mem().read_bytes(data, (min + num) * stride)?;
    let r = d.device.draw_indexed_primitive_up(pt, min, num, count, &ibytes, index_format, &vbytes, stride);
    let (s0, ib) = {
        let mut b = d.bound.lock().unwrap();
        (std::mem::take(&mut b.streams[0]), std::mem::take(&mut b.indices))
    };
    release_slot(ctx, s0);
    release_slot(ctx, ib);
    Ok(r)
}

fn dev_create_vertex_shader(ctx: &mut Ctx, this: u32, decl: u32, function: u32, out: u32, _usage: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let mut tokens = Vec::new();
    loop {
        let t = ctx.mem().read_u32(decl + 4 * tokens.len() as u32)?;
        tokens.push(t);
        if t == 0xffff_ffff || tokens.len() > 4096 {
            break;
        }
    }
    let code = if function != 0 {
        let mut code = Vec::new();
        loop {
            let t = ctx.mem().read_u32(function + 4 * code.len() as u32)?;
            code.push(t);
            if t == 0x0000_ffff || code.len() > 65536 {
                break;
            }
        }
        Some(code)
    } else {
        None
    };
    match d.device.create_vertex_shader(&tokens, code.as_deref()) {
        Ok(h) => {
            ctx.mem().write_u32(out, h)?;
            Ok(D3D_OK)
        }
        Err(e) => Ok(e),
    }
}

fn dev_set_vertex_shader(ctx: &mut Ctx, this: u32, handle: u32) -> u32 {
    dev(ctx, this).map_or(D3DERR_INVALIDCALL, |d| d.device.set_vertex_shader(handle))
}

fn dev_get_vertex_shader(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    ctx.mem().write_u32(out, d.device.vertex_shader())?;
    Ok(D3D_OK)
}

fn dev_delete_vertex_shader(ctx: &mut Ctx, this: u32, handle: u32) -> u32 {
    dev(ctx, this).map_or(D3DERR_INVALIDCALL, |d| d.device.delete_vertex_shader(handle))
}

fn read_vectors(ctx: &Ctx, addr: u32, count: u32) -> Result<Vec<[f32; 4]>, Fault> {
    let f = read_floats(ctx, addr, 4 * count as usize)?;
    Ok(f.chunks_exact(4).map(|c| [c[0], c[1], c[2], c[3]]).collect())
}

fn dev_set_vertex_shader_constant(ctx: &mut Ctx, this: u32, reg: u32, data: u32, count: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    Ok(d.device.set_vertex_shader_constants(reg, &read_vectors(ctx, data, count.min(256))?))
}

fn dev_get_vertex_shader_constant(ctx: &mut Ctx, this: u32, reg: u32, data: u32, count: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let v = or_invalid!(d.device.vertex_shader_constants(reg, count));
    let words: Vec<u32> = v.iter().flatten().map(|f| f.to_bits()).collect();
    write_words(ctx, data, &words)?;
    Ok(D3D_OK)
}

/// Copies `tokens` to `data` (size query when `data` is null).
fn copy_tokens(ctx: &Ctx, tokens: &[u32], data: u32, size: u32) -> Result<u32, Fault> {
    let needed = tokens.len() as u32 * 4;
    if data == 0 {
        ctx.mem().write_u32(size, needed)?;
        return Ok(D3D_OK);
    }
    if ctx.mem().read_u32(size)? < needed {
        ctx.mem().write_u32(size, needed)?;
        return Ok(D3DERR_INVALIDCALL);
    }
    write_words(ctx, data, tokens)?;
    ctx.mem().write_u32(size, needed)?;
    Ok(D3D_OK)
}

fn dev_get_vertex_shader_declaration(ctx: &mut Ctx, this: u32, handle: u32, data: u32, size: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let s = or_invalid!(d.device.vertex_shader_object(handle));
    copy_tokens(ctx, &s.declaration_tokens, data, size)
}

fn dev_get_vertex_shader_function(ctx: &mut Ctx, this: u32, handle: u32, data: u32, size: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let s = or_invalid!(d.device.vertex_shader_object(handle));
    let f = or_invalid!(s.function.as_ref());
    copy_tokens(ctx, f, data, size)
}

fn dev_set_stream_source(ctx: &mut Ctx, this: u32, stream: u32, vb: u32, stride: u32) -> u32 {
    let Some(d) = dev(ctx, this) else { return D3DERR_INVALIDCALL };
    if stream >= 16 {
        return D3DERR_INVALIDCALL;
    }
    let buffer = if vb != 0 {
        match get::<BufferCom>(ctx, vb) {
            Some(b) => Some(b.res.clone()),
            None => return D3DERR_INVALIDCALL,
        }
    } else {
        None
    };
    let r = d.device.set_stream_source(stream, buffer, stride);
    if r == D3D_OK {
        rebind(ctx, &mut d.bound.lock().unwrap().streams[stream as usize], vb);
    }
    r
}

fn dev_get_stream_source(ctx: &mut Ctx, this: u32, stream: u32, out: u32, stride: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let (obj, s) = match d.device.stream_source(stream) {
        Some((b, s)) => {
            let o = buffer_object(ctx, &d, &b);
            ctx.process.com.add_ref(o);
            (o, s)
        }
        None => (0, 0),
    };
    ctx.mem().write_u32(out, obj)?;
    ctx.mem().write_u32(stride, s)?;
    Ok(D3D_OK)
}

fn dev_set_indices(ctx: &mut Ctx, this: u32, ib: u32, base: u32) -> u32 {
    let Some(d) = dev(ctx, this) else { return D3DERR_INVALIDCALL };
    let buffer = if ib != 0 {
        match get::<BufferCom>(ctx, ib) {
            Some(b) => Some(b.res.clone()),
            None => return D3DERR_INVALIDCALL,
        }
    } else {
        None
    };
    let r = d.device.set_indices(buffer, base);
    if r == D3D_OK {
        rebind(ctx, &mut d.bound.lock().unwrap().indices, ib);
    }
    r
}

fn dev_get_indices(ctx: &mut Ctx, this: u32, out: u32, base: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let (b, bv) = d.device.indices();
    let obj = match b {
        Some(b) => {
            let o = buffer_object(ctx, &d, &b);
            ctx.process.com.add_ref(o);
            o
        }
        None => 0,
    };
    ctx.mem().write_u32(out, obj)?;
    ctx.mem().write_u32(base, bv)?;
    Ok(D3D_OK)
}

fn dev_create_pixel_shader(ctx: &mut Ctx, this: u32, function: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let mut code = Vec::new();
    loop {
        let t = ctx.mem().read_u32(function + 4 * code.len() as u32)?;
        code.push(t);
        if t == 0x0000_ffff || code.len() > 65536 {
            break;
        }
    }
    let h = d.device.create_pixel_shader(&code);
    ctx.mem().write_u32(out, h)?;
    Ok(D3D_OK)
}

fn dev_set_pixel_shader(ctx: &mut Ctx, this: u32, handle: u32) -> u32 {
    dev(ctx, this).map_or(D3DERR_INVALIDCALL, |d| d.device.set_pixel_shader(handle))
}

fn dev_get_pixel_shader(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    ctx.mem().write_u32(out, d.device.pixel_shader())?;
    Ok(D3D_OK)
}

fn dev_delete_pixel_shader(ctx: &mut Ctx, this: u32, handle: u32) -> u32 {
    dev(ctx, this).map_or(D3DERR_INVALIDCALL, |d| d.device.delete_pixel_shader(handle))
}

fn dev_set_pixel_shader_constant(ctx: &mut Ctx, this: u32, reg: u32, data: u32, count: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    Ok(d.device.set_pixel_shader_constants(reg, &read_vectors(ctx, data, count.min(8))?))
}

fn dev_get_pixel_shader_constant(ctx: &mut Ctx, this: u32, reg: u32, data: u32, count: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let v = or_invalid!(d.device.pixel_shader_constants(reg, count));
    let words: Vec<u32> = v.iter().flatten().map(|f| f.to_bits()).collect();
    write_words(ctx, data, &words)?;
    Ok(D3D_OK)
}

fn dev_get_pixel_shader_function(ctx: &mut Ctx, this: u32, handle: u32, data: u32, size: u32) -> Result<u32, Fault> {
    let d = or_invalid!(dev(ctx, this));
    let f = or_invalid!(d.device.pixel_shader_function(handle));
    copy_tokens(ctx, &f, data, size)
}

// ------------------------------------------------- resources (shared part)

trait HasExtra {
    fn extra(&self) -> &Mutex<Extra>;
    fn device_com(&self) -> &Arc<DeviceCom>;
}

impl<T: Send + Sync + 'static> HasExtra for ResourceCom<T> {
    fn extra(&self) -> &Mutex<Extra> {
        &self.extra
    }
    fn device_com(&self) -> &Arc<DeviceCom> {
        &self.dev
    }
}

impl HasExtra for SurfaceCom {
    fn extra(&self) -> &Mutex<Extra> {
        &self.extra
    }
    fn device_com(&self) -> &Arc<DeviceCom> {
        &self.dev
    }
}

/// The host object of a resource of any kind.
fn resource(ctx: &Ctx, this: u32) -> Option<Arc<dyn HasExtra + Send + Sync>> {
    let com = &ctx.process.com;
    if let Some(r) = com.get::<ImageCom>(this) {
        return Some(r);
    }
    if let Some(r) = com.get::<BufferCom>(this) {
        return Some(r);
    }
    com.get::<SurfaceCom>(this).map(|s| s as Arc<dyn HasExtra + Send + Sync>)
}

fn res_get_device(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let r = or_invalid!(resource(ctx, this));
    let d = r.device_com().this.load(Ordering::Relaxed);
    if d == 0 || !ctx.process.com.is_live(d) {
        ctx.mem().write_u32(out, 0)?;
        return Ok(D3DERR_INVALIDCALL);
    }
    ctx.process.com.add_ref(d);
    ctx.mem().write_u32(out, d)?;
    Ok(D3D_OK)
}

fn read_guid(ctx: &Ctx, addr: u32) -> Result<Guid, Fault> {
    let mut g = [0u8; 16];
    ctx.mem().read_into(addr, &mut g)?;
    Ok(g)
}

fn res_set_private_data(ctx: &mut Ctx, this: u32, guid: u32, data: u32, size: u32, flags: u32) -> Result<u32, Fault> {
    let r = or_invalid!(resource(ctx, this));
    let g = read_guid(ctx, guid)?;
    // D3DSPD_IUNKNOWN (1) stores an interface pointer.
    let bytes = if flags & 1 != 0 { data.to_le_bytes().to_vec() } else { ctx.mem().read_bytes(data, size)? };
    r.extra().lock().unwrap().private.insert(g, bytes);
    Ok(D3D_OK)
}

fn res_get_private_data(ctx: &mut Ctx, this: u32, guid: u32, data: u32, size: u32) -> Result<u32, Fault> {
    let r = or_invalid!(resource(ctx, this));
    let g = read_guid(ctx, guid)?;
    let extra = r.extra().lock().unwrap();
    let Some(v) = extra.private.get(&g) else { return Ok(D3DERR_NOTFOUND) };
    let have = ctx.mem().read_u32(size)?;
    ctx.mem().write_u32(size, v.len() as u32)?;
    if data == 0 {
        return Ok(D3D_OK);
    }
    if (have as usize) < v.len() {
        return Ok(0x8876_0870); // D3DERR_MOREDATA
    }
    ctx.mem().write_bytes(data, v)?;
    Ok(D3D_OK)
}

fn res_free_private_data(ctx: &mut Ctx, this: u32, guid: u32) -> Result<u32, Fault> {
    let r = or_invalid!(resource(ctx, this));
    let g = read_guid(ctx, guid)?;
    Ok(if r.extra().lock().unwrap().private.remove(&g).is_some() { D3D_OK } else { D3DERR_NOTFOUND })
}

fn res_set_priority(ctx: &mut Ctx, this: u32, priority: u32) -> u32 {
    resource(ctx, this).map_or(0, |r| std::mem::replace(&mut r.extra().lock().unwrap().priority, priority))
}

fn res_get_priority(ctx: &mut Ctx, this: u32) -> u32 {
    resource(ctx, this).map_or(0, |r| r.extra().lock().unwrap().priority)
}

fn res_preload(_ctx: &mut Ctx, _this: u32) {}

fn tex_get_type(ctx: &mut Ctx, this: u32) -> u32 {
    match get::<ImageCom>(ctx, this) {
        Some(t) if t.res.kind == ImageKind::Cube => RTYPE_CUBETEXTURE,
        _ => RTYPE_TEXTURE,
    }
}

fn buf_get_type(ctx: &mut Ctx, this: u32) -> u32 {
    match get::<BufferCom>(ctx, this) {
        Some(b) if b.res.kind == BufferKind::Index => RTYPE_INDEXBUFFER,
        _ => RTYPE_VERTEXBUFFER,
    }
}

// --------------------------------------------------------------- textures

fn tex_set_lod(ctx: &mut Ctx, this: u32, lod: u32) -> u32 {
    match get::<ImageCom>(ctx, this) {
        Some(t) => {
            let lod = lod.min(t.res.levels - 1);
            std::mem::replace(&mut t.extra.lock().unwrap().lod, lod)
        }
        None => 0,
    }
}

fn tex_get_lod(ctx: &mut Ctx, this: u32) -> u32 {
    get::<ImageCom>(ctx, this).map_or(0, |t| t.extra.lock().unwrap().lod)
}

fn tex_get_level_count(ctx: &mut Ctx, this: u32) -> u32 {
    get::<ImageCom>(ctx, this).map_or(0, |t| t.res.levels)
}

fn surface_desc(image: &Image, level: u32) -> [u32; 8] {
    let (w, h) = image.level_size(level);
    [image.format, RTYPE_SURFACE, image.usage, image.pool, image.info.level_size(w, h), 0, w, h]
}

fn tex_get_level_desc(ctx: &mut Ctx, this: u32, level: u32, out: u32) -> Result<u32, Fault> {
    let t = or_invalid!(get::<ImageCom>(ctx, this));
    if level >= t.res.levels {
        return Ok(D3DERR_INVALIDCALL);
    }
    write_words(ctx, out, &surface_desc(&t.res, level))?;
    Ok(D3D_OK)
}

fn tex_get_surface_level(ctx: &mut Ctx, this: u32, level: u32, out: u32) -> Result<u32, Fault> {
    tex_surface(ctx, this, 0, level, out)
}

fn cube_get_cube_map_surface(ctx: &mut Ctx, this: u32, face: u32, level: u32, out: u32) -> Result<u32, Fault> {
    tex_surface(ctx, this, face, level, out)
}

fn tex_surface(ctx: &mut Ctx, this: u32, face: u32, level: u32, out: u32) -> Result<u32, Fault> {
    let t = or_invalid!(get::<ImageCom>(ctx, this));
    if level >= t.res.levels || face >= t.res.faces() {
        return Ok(D3DERR_INVALIDCALL);
    }
    let s = surface_object(ctx, &t.dev, &SurfaceRef { image: t.res.clone(), face, level });
    ctx.mem().write_u32(out, s)?;
    Ok(D3D_OK)
}

fn lock_common(ctx: &Ctx, image: &Image, face: u32, level: u32, out: u32, rect: u32, flags: u32) -> Result<u32, Fault> {
    let r = read_rect(ctx, rect)?;
    match image.lock(face, level, r, flags) {
        Ok((ptr, pitch)) => {
            write_words(ctx, out, &[pitch, ptr])?;
            Ok(D3D_OK)
        }
        Err(e) => {
            write_words(ctx, out, &[0, 0])?;
            Ok(e)
        }
    }
}

fn tex_lock_rect(ctx: &mut Ctx, this: u32, level: u32, out: u32, rect: u32, flags: u32) -> Result<u32, Fault> {
    let t = or_invalid!(get::<ImageCom>(ctx, this));
    lock_common(ctx, &t.res, 0, level, out, rect, flags)
}

fn tex_unlock_rect(ctx: &mut Ctx, this: u32, level: u32) -> u32 {
    get::<ImageCom>(ctx, this).map_or(D3DERR_INVALIDCALL, |t| hr(t.res.unlock(0, level)))
}

fn cube_lock_rect(ctx: &mut Ctx, this: u32, face: u32, level: u32, out: u32, rect: u32, flags: u32) -> Result<u32, Fault> {
    let t = or_invalid!(get::<ImageCom>(ctx, this));
    lock_common(ctx, &t.res, face, level, out, rect, flags)
}

fn cube_unlock_rect(ctx: &mut Ctx, this: u32, face: u32, level: u32) -> u32 {
    get::<ImageCom>(ctx, this).map_or(D3DERR_INVALIDCALL, |t| hr(t.res.unlock(face, level)))
}

fn tex_add_dirty_rect(_ctx: &mut Ctx, _this: u32, _rect: u32) -> u32 {
    D3D_OK
}

fn cube_add_dirty_rect(_ctx: &mut Ctx, _this: u32, _face: u32, _rect: u32) -> u32 {
    D3D_OK
}

// ----------------------------------------------------------------- buffers

fn buf_lock(ctx: &mut Ctx, this: u32, offset: u32, size: u32, out: u32, flags: u32) -> Result<u32, Fault> {
    let b = or_invalid!(get::<BufferCom>(ctx, this));
    match b.res.lock(offset, size, flags) {
        Ok(ptr) => {
            ctx.mem().write_u32(out, ptr)?;
            Ok(D3D_OK)
        }
        Err(e) => {
            ctx.mem().write_u32(out, 0)?;
            Ok(e)
        }
    }
}

fn buf_unlock(ctx: &mut Ctx, this: u32) -> u32 {
    get::<BufferCom>(ctx, this).map_or(D3DERR_INVALIDCALL, |b| hr(b.res.unlock()))
}

fn buf_get_desc(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let b = or_invalid!(get::<BufferCom>(ctx, this));
    let r = &b.res;
    match r.kind {
        BufferKind::Vertex => write_words(ctx, out, &[fmt::VERTEXDATA, RTYPE_VERTEXBUFFER, r.usage, r.pool, r.length, r.format])?,
        BufferKind::Index => write_words(ctx, out, &[r.format, RTYPE_INDEXBUFFER, r.usage, r.pool, r.length])?,
    }
    Ok(D3D_OK)
}

// ---------------------------------------------------------------- surfaces

fn surf_get_container(ctx: &mut Ctx, this: u32, riid: u32, out: u32) -> Result<u32, Fault> {
    let s = or_invalid!(get::<SurfaceCom>(ctx, this));
    let container = if s.container != 0 { s.container } else { s.dev.this.load(Ordering::Relaxed) };
    if container == 0 {
        ctx.mem().write_u32(out, 0)?;
        return Ok(E_NOINTERFACE);
    }
    crate::win32::com::query_interface(ctx, container, riid, out)
}

fn surf_get_desc(ctx: &mut Ctx, this: u32, out: u32) -> Result<u32, Fault> {
    let s = or_invalid!(get::<SurfaceCom>(ctx, this));
    write_words(ctx, out, &surface_desc(&s.surface.image, s.surface.level))?;
    Ok(D3D_OK)
}

fn surf_lock_rect(ctx: &mut Ctx, this: u32, out: u32, rect: u32, flags: u32) -> Result<u32, Fault> {
    let s = or_invalid!(get::<SurfaceCom>(ctx, this));
    lock_common(ctx, &s.surface.image, s.surface.face, s.surface.level, out, rect, flags)
}

fn surf_unlock_rect(ctx: &mut Ctx, this: u32) -> u32 {
    get::<SurfaceCom>(ctx, this).map_or(D3DERR_INVALIDCALL, |s| hr(s.surface.image.unlock(s.surface.face, s.surface.level)))
}

// ------------------------------------------------------------ registration

fn register_resource_common(t: &mut HostTable, iface: &'static Interface) {
    iface.register_unknown(t);
    iface.register(t, "GetDevice", stdcall!(res_get_device));
    iface.register(t, "SetPrivateData", stdcall!(res_set_private_data));
    iface.register(t, "GetPrivateData", stdcall!(res_get_private_data));
    iface.register(t, "FreePrivateData", stdcall!(res_free_private_data));
    if iface.offset("SetPriority").is_some() {
        iface.register(t, "SetPriority", stdcall!(res_set_priority));
        iface.register(t, "GetPriority", stdcall!(res_get_priority));
        iface.register(t, "PreLoad", stdcall!(res_preload));
    }
}

const E_FAIL: u32 = 0x8000_4005;

/// `ValidateVertexShader(code, declaration, caps, return_errors, errors)`:
/// accepts vs.1.0 and vs.1.1 bytecode, as the runtime does, and never
/// returns an error text.
fn validate_vertex_shader(ctx: &mut Ctx, code: u32, _declaration: u32, _caps: u32, _return_errors: u32, errors: u32) -> Result<u32, Fault> {
    if errors != 0 {
        ctx.mem().write_u32(errors, 0)?;
    }
    let version = if code == 0 { 0 } else { ctx.mem().read_u32(code)? };
    Ok(if matches!(version, 0xFFFE_0100 | 0xFFFE_0101) { D3D_OK } else { E_FAIL })
}

/// `ValidatePixelShader(code, caps, return_errors, errors)`: accepts
/// ps.1.0 to ps.1.4 bytecode.
fn validate_pixel_shader(ctx: &mut Ctx, code: u32, _caps: u32, _return_errors: u32, errors: u32) -> Result<u32, Fault> {
    if errors != 0 {
        ctx.mem().write_u32(errors, 0)?;
    }
    let version = if code == 0 { 0 } else { ctx.mem().read_u32(code)? };
    Ok(if (0xFFFF_0100..=0xFFFF_0104).contains(&version) { D3D_OK } else { E_FAIL })
}

pub fn register(t: &mut HostTable) {
    t.add(DLL, "Direct3DCreate8", stdcall!(direct3d_create8));
    t.add(DLL, "ValidateVertexShader", stdcall!(validate_vertex_shader));
    t.add(DLL, "ValidatePixelShader", stdcall!(validate_pixel_shader));

    let d = &IDIRECT3D8;
    d.register_unknown(t);
    unimplemented_method!(t, d, "RegisterSoftwareDevice", a);
    d.register(t, "GetAdapterCount", stdcall!(d3d_get_adapter_count));
    d.register(t, "GetAdapterIdentifier", stdcall!(d3d_get_adapter_identifier));
    d.register(t, "GetAdapterModeCount", stdcall!(d3d_get_adapter_mode_count));
    d.register(t, "EnumAdapterModes", stdcall!(d3d_enum_adapter_modes));
    d.register(t, "GetAdapterDisplayMode", stdcall!(d3d_get_adapter_display_mode));
    d.register(t, "CheckDeviceType", stdcall!(d3d_check_device_type));
    d.register(t, "CheckDeviceFormat", stdcall!(d3d_check_device_format));
    d.register(t, "CheckDeviceMultiSampleType", stdcall!(d3d_check_multisample));
    d.register(t, "CheckDepthStencilMatch", stdcall!(d3d_check_depth_stencil_match));
    d.register(t, "GetDeviceCaps", stdcall!(d3d_get_device_caps));
    d.register(t, "GetAdapterMonitor", stdcall!(d3d_get_adapter_monitor));
    d.register(t, "CreateDevice", stdcall!(d3d_create_device));

    let v = &IDIRECT3DDEVICE8;
    v.register_unknown(t);
    v.register(t, "TestCooperativeLevel", stdcall!(dev_test_cooperative_level));
    v.register(t, "GetAvailableTextureMem", stdcall!(dev_get_available_texture_mem));
    v.register(t, "ResourceManagerDiscardBytes", stdcall!(dev_resource_manager_discard_bytes));
    v.register(t, "GetDirect3D", stdcall!(dev_get_direct3d));
    v.register(t, "GetDeviceCaps", stdcall!(dev_get_device_caps));
    v.register(t, "GetDisplayMode", stdcall!(dev_get_display_mode));
    v.register(t, "GetCreationParameters", stdcall!(dev_get_creation_parameters));
    v.register(t, "SetCursorProperties", stdcall!(dev_set_cursor_properties));
    v.register(t, "SetCursorPosition", stdcall!(dev_set_cursor_position));
    v.register(t, "ShowCursor", stdcall!(dev_show_cursor));
    unimplemented_method!(t, v, "CreateAdditionalSwapChain", a, b);
    v.register(t, "Reset", stdcall!(dev_reset));
    v.register(t, "Present", stdcall!(dev_present));
    v.register(t, "GetBackBuffer", stdcall!(dev_get_back_buffer));
    v.register(t, "GetRasterStatus", stdcall!(dev_get_raster_status));
    v.register(t, "SetGammaRamp", stdcall!(dev_set_gamma_ramp));
    v.register(t, "GetGammaRamp", stdcall!(dev_get_gamma_ramp));
    v.register(t, "CreateTexture", stdcall!(dev_create_texture));
    unimplemented_method!(t, v, "CreateVolumeTexture", a, b, c, d1, e, f, g, h);
    v.register(t, "CreateCubeTexture", stdcall!(dev_create_cube_texture));
    v.register(t, "CreateVertexBuffer", stdcall!(dev_create_vertex_buffer));
    v.register(t, "CreateIndexBuffer", stdcall!(dev_create_index_buffer));
    v.register(t, "CreateRenderTarget", stdcall!(dev_create_render_target));
    v.register(t, "CreateDepthStencilSurface", stdcall!(dev_create_depth_stencil_surface));
    v.register(t, "CreateImageSurface", stdcall!(dev_create_image_surface));
    v.register(t, "CopyRects", stdcall!(dev_copy_rects));
    v.register(t, "UpdateTexture", stdcall!(dev_update_texture));
    v.register(t, "GetFrontBuffer", stdcall!(dev_get_front_buffer));
    v.register(t, "SetRenderTarget", stdcall!(dev_set_render_target));
    v.register(t, "GetRenderTarget", stdcall!(dev_get_render_target));
    v.register(t, "GetDepthStencilSurface", stdcall!(dev_get_depth_stencil_surface));
    v.register(t, "BeginScene", stdcall!(dev_begin_scene));
    v.register(t, "EndScene", stdcall!(dev_end_scene));
    v.register(t, "Clear", stdcall!(dev_clear));
    v.register(t, "SetTransform", stdcall!(dev_set_transform));
    v.register(t, "GetTransform", stdcall!(dev_get_transform));
    v.register(t, "MultiplyTransform", stdcall!(dev_multiply_transform));
    v.register(t, "SetViewport", stdcall!(dev_set_viewport));
    v.register(t, "GetViewport", stdcall!(dev_get_viewport));
    v.register(t, "SetMaterial", stdcall!(dev_set_material));
    v.register(t, "GetMaterial", stdcall!(dev_get_material));
    v.register(t, "SetLight", stdcall!(dev_set_light));
    v.register(t, "GetLight", stdcall!(dev_get_light));
    v.register(t, "LightEnable", stdcall!(dev_light_enable));
    v.register(t, "GetLightEnable", stdcall!(dev_get_light_enable));
    v.register(t, "SetClipPlane", stdcall!(dev_set_clip_plane));
    v.register(t, "GetClipPlane", stdcall!(dev_get_clip_plane));
    v.register(t, "SetRenderState", stdcall!(dev_set_render_state));
    v.register(t, "GetRenderState", stdcall!(dev_get_render_state));
    unimplemented_method!(t, v, "BeginStateBlock");
    unimplemented_method!(t, v, "EndStateBlock", a);
    unimplemented_method!(t, v, "ApplyStateBlock", a);
    unimplemented_method!(t, v, "CaptureStateBlock", a);
    unimplemented_method!(t, v, "DeleteStateBlock", a);
    unimplemented_method!(t, v, "CreateStateBlock", a, b);
    v.register(t, "SetClipStatus", stdcall!(dev_set_clip_status));
    v.register(t, "GetClipStatus", stdcall!(dev_get_clip_status));
    v.register(t, "GetTexture", stdcall!(dev_get_texture));
    v.register(t, "SetTexture", stdcall!(dev_set_texture));
    v.register(t, "GetTextureStageState", stdcall!(dev_get_texture_stage_state));
    v.register(t, "SetTextureStageState", stdcall!(dev_set_texture_stage_state));
    v.register(t, "ValidateDevice", stdcall!(dev_validate_device));
    v.register(t, "GetInfo", stdcall!(dev_get_info));
    v.register(t, "SetPaletteEntries", stdcall!(dev_set_palette_entries));
    v.register(t, "GetPaletteEntries", stdcall!(dev_get_palette_entries));
    v.register(t, "SetCurrentTexturePalette", stdcall!(dev_set_current_texture_palette));
    v.register(t, "GetCurrentTexturePalette", stdcall!(dev_get_current_texture_palette));
    v.register(t, "DrawPrimitive", stdcall!(dev_draw_primitive));
    v.register(t, "DrawIndexedPrimitive", stdcall!(dev_draw_indexed_primitive));
    v.register(t, "DrawPrimitiveUP", stdcall!(dev_draw_primitive_up));
    v.register(t, "DrawIndexedPrimitiveUP", stdcall!(dev_draw_indexed_primitive_up));
    unimplemented_method!(t, v, "ProcessVertices", a, b, c, d1, e);
    v.register(t, "CreateVertexShader", stdcall!(dev_create_vertex_shader));
    v.register(t, "SetVertexShader", stdcall!(dev_set_vertex_shader));
    v.register(t, "GetVertexShader", stdcall!(dev_get_vertex_shader));
    v.register(t, "DeleteVertexShader", stdcall!(dev_delete_vertex_shader));
    v.register(t, "SetVertexShaderConstant", stdcall!(dev_set_vertex_shader_constant));
    v.register(t, "GetVertexShaderConstant", stdcall!(dev_get_vertex_shader_constant));
    v.register(t, "GetVertexShaderDeclaration", stdcall!(dev_get_vertex_shader_declaration));
    v.register(t, "GetVertexShaderFunction", stdcall!(dev_get_vertex_shader_function));
    v.register(t, "SetStreamSource", stdcall!(dev_set_stream_source));
    v.register(t, "GetStreamSource", stdcall!(dev_get_stream_source));
    v.register(t, "SetIndices", stdcall!(dev_set_indices));
    v.register(t, "GetIndices", stdcall!(dev_get_indices));
    v.register(t, "CreatePixelShader", stdcall!(dev_create_pixel_shader));
    v.register(t, "SetPixelShader", stdcall!(dev_set_pixel_shader));
    v.register(t, "GetPixelShader", stdcall!(dev_get_pixel_shader));
    v.register(t, "DeletePixelShader", stdcall!(dev_delete_pixel_shader));
    v.register(t, "SetPixelShaderConstant", stdcall!(dev_set_pixel_shader_constant));
    v.register(t, "GetPixelShaderConstant", stdcall!(dev_get_pixel_shader_constant));
    v.register(t, "GetPixelShaderFunction", stdcall!(dev_get_pixel_shader_function));
    unimplemented_method!(t, v, "DrawRectPatch", a, b, c);
    unimplemented_method!(t, v, "DrawTriPatch", a, b, c);
    unimplemented_method!(t, v, "DeletePatch", a);

    for tex in [&IDIRECT3DTEXTURE8, &IDIRECT3DCUBETEXTURE8] {
        register_resource_common(t, tex);
        tex.register(t, "GetType", stdcall!(tex_get_type));
        tex.register(t, "SetLOD", stdcall!(tex_set_lod));
        tex.register(t, "GetLOD", stdcall!(tex_get_lod));
        tex.register(t, "GetLevelCount", stdcall!(tex_get_level_count));
        tex.register(t, "GetLevelDesc", stdcall!(tex_get_level_desc));
    }
    let x = &IDIRECT3DTEXTURE8;
    x.register(t, "GetSurfaceLevel", stdcall!(tex_get_surface_level));
    x.register(t, "LockRect", stdcall!(tex_lock_rect));
    x.register(t, "UnlockRect", stdcall!(tex_unlock_rect));
    x.register(t, "AddDirtyRect", stdcall!(tex_add_dirty_rect));
    let c = &IDIRECT3DCUBETEXTURE8;
    c.register(t, "GetCubeMapSurface", stdcall!(cube_get_cube_map_surface));
    c.register(t, "LockRect", stdcall!(cube_lock_rect));
    c.register(t, "UnlockRect", stdcall!(cube_unlock_rect));
    c.register(t, "AddDirtyRect", stdcall!(cube_add_dirty_rect));

    for buf in [&IDIRECT3DVERTEXBUFFER8, &IDIRECT3DINDEXBUFFER8] {
        register_resource_common(t, buf);
        buf.register(t, "GetType", stdcall!(buf_get_type));
        buf.register(t, "Lock", stdcall!(buf_lock));
        buf.register(t, "Unlock", stdcall!(buf_unlock));
        buf.register(t, "GetDesc", stdcall!(buf_get_desc));
    }

    let s = &IDIRECT3DSURFACE8;
    register_resource_common(t, s);
    s.register(t, "GetContainer", stdcall!(surf_get_container));
    s.register(t, "GetDesc", stdcall!(surf_get_desc));
    s.register(t, "LockRect", stdcall!(surf_lock_rect));
    s.register(t, "UnlockRect", stdcall!(surf_unlock_rect));
}
