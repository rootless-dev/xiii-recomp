//! Rendering tests: drive the host object model on an offscreen back
//! buffer, read the pixels back and compare them with what Direct3D 8
//! produces.

mod com;
mod game;
mod render;
mod utex;

use std::sync::Arc;

use super::device::Device;
use super::gpu::Gpu;
use super::resources::{Image, ImageKind, SurfaceRef};
use super::types::*;
use crate::win32::testing::TestEnv;

pub struct Harness {
    pub env: TestEnv,
    pub dev: Arc<Device>,
    pub width: u32,
    pub height: u32,
}

impl Harness {
    /// A device with a `width` x `height` X8R8G8B8 back buffer and, when
    /// `depth`, a D24S8 depth-stencil buffer.
    pub fn new(width: u32, height: u32, depth: bool) -> Harness {
        Self::with_format(width, height, depth, fmt::X8R8G8B8)
    }

    pub fn with_format(width: u32, height: u32, depth: bool, format: u32) -> Harness {
        let gpu = Gpu::shared().expect("Metal device (MTLCreateSystemDefaultDevice returned nil)");
        let env = TestEnv::new();
        let params = PresentParameters {
            back_buffer_width: width,
            back_buffer_height: height,
            back_buffer_format: format,
            back_buffer_count: 1,
            swap_effect: SWAPEFFECT_DISCARD,
            windowed: 1,
            enable_auto_depth_stencil: u32::from(depth),
            auto_depth_stencil_format: fmt::D24S8,
            ..Default::default()
        };
        let dev = Device::new(gpu, env.process.clone(), &params, 0, CREATE_HARDWARE_VERTEXPROCESSING).expect("device");
        Harness { env, dev, width, height }
    }

    pub fn pixels(&self) -> Vec<u32> {
        self.dev.read_surface(&self.dev.render_target())
    }

    /// RGB of every pixel (alpha dropped).
    pub fn rgb(&self) -> Vec<u32> {
        self.pixels().iter().map(|p| p & 0xff_ffff).collect()
    }

    pub fn clear(&self, color: u32) {
        assert_eq!(self.dev.clear(&[], CLEAR_TARGET, color, 1.0, 0), D3D_OK);
    }

    /// A texture with one level filled with `argb` pixels (row-major).
    pub fn texture_argb(&self, w: u32, h: u32, argb: &[u32]) -> Arc<Image> {
        let tex = self.dev.create_image(ImageKind::Texture, w, h, 1, 0, fmt::A8R8G8B8, POOL_MANAGED).unwrap();
        let (ptr, pitch) = tex.lock(0, 0, None, 0).unwrap();
        for y in 0..h {
            for x in 0..w {
                self.env.mem().write_u32(ptr + y * pitch + 4 * x, argb[(y * w + x) as usize]).unwrap();
            }
        }
        tex.unlock(0, 0).unwrap();
        tex
    }

    /// Sets the state for untextured, unlit, pre-transformed drawing.
    pub fn plain(&self) {
        let d = &self.dev;
        d.set_render_state(rs::LIGHTING, 0);
        d.set_render_state(rs::CULLMODE, CULL_NONE);
        d.set_render_state(rs::ZENABLE, 0);
        d.set_texture_stage_state(0, tss::COLOROP, top::SELECTARG1);
        d.set_texture_stage_state(0, tss::COLORARG1, ta::DIFFUSE);
        d.set_texture_stage_state(0, tss::ALPHAOP, top::SELECTARG1);
        d.set_texture_stage_state(0, tss::ALPHAARG1, ta::DIFFUSE);
    }
}

/// Builds vertex data from 32-bit words.
#[derive(Default)]
pub struct Verts(pub Vec<u8>);

impl Verts {
    pub fn fs(mut self, v: &[f32]) -> Self {
        for x in v {
            self.0.extend_from_slice(&x.to_le_bytes());
        }
        self
    }

    pub fn u(mut self, v: u32) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
}

/// XYZRHW|DIFFUSE vertices (stride 20).
pub fn rhw_colored(points: &[(f32, f32, f32, u32)]) -> Vec<u8> {
    let mut v = Verts::default();
    for &(x, y, z, c) in points {
        v = v.fs(&[x, y, z, 1.0]).u(c);
    }
    v.0
}

/// XYZRHW|DIFFUSE|TEX1 vertices (stride 28).
pub fn rhw_textured(points: &[(f32, f32, u32, f32, f32)]) -> Vec<u8> {
    let mut v = Verts::default();
    for &(x, y, c, s, t) in points {
        v = v.fs(&[x, y, 0.5, 1.0]).u(c).fs(&[s, t]);
    }
    v.0
}

/// A screen-space quad as a triangle strip covering [x0,x1) x [y0,y1)
/// in D3D pixel-edge coordinates (pixel centres are at integers, so the
/// edges are at -0.5 offsets).
pub fn quad(x0: f32, y0: f32, x1: f32, y1: f32, color: u32) -> Vec<u8> {
    rhw_colored(&[(x0 - 0.5, y0 - 0.5, 0.5, color), (x1 - 0.5, y0 - 0.5, 0.5, color), (x0 - 0.5, y1 - 0.5, 0.5, color), (x1 - 0.5, y1 - 0.5, 0.5, color)])
}

pub fn textured_quad(x0: f32, y0: f32, x1: f32, y1: f32, color: u32, s0: f32, t0: f32, s1: f32, t1: f32) -> Vec<u8> {
    rhw_textured(&[
        (x0 - 0.5, y0 - 0.5, color, s0, t0),
        (x1 - 0.5, y0 - 0.5, color, s1, t0),
        (x0 - 0.5, y1 - 0.5, color, s0, t1),
        (x1 - 0.5, y1 - 0.5, color, s1, t1),
    ])
}

pub const FVF_RHW_COLOR: u32 = fvf::XYZRHW | fvf::DIFFUSE;
pub const FVF_RHW_COLOR_TEX1: u32 = fvf::XYZRHW | fvf::DIFFUSE | 0x100;

/// `Present` finds the layer of its window through the layer source,
/// sizes its drawables to the back buffer, and observers see the frame;
/// once the source stops reporting the layer it is detached.
#[test]
fn present_uses_the_window_layer_and_notifies_observers() {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use objc2::rc::Retained;
    use objc2_quartz_core::CAMetalLayer;

    const WINDOW: u32 = 0x7f7f_0001;
    let gpu = Gpu::shared().expect("Metal device");
    let env = TestEnv::new();
    let params = PresentParameters {
        back_buffer_width: 32,
        back_buffer_height: 16,
        back_buffer_format: fmt::X8R8G8B8,
        back_buffer_count: 1,
        swap_effect: SWAPEFFECT_DISCARD,
        device_window: WINDOW,
        windowed: 1,
        ..Default::default()
    };
    let dev = Device::new(gpu, env.process.clone(), &params, WINDOW, CREATE_HARDWARE_VERTEXPROCESSING).expect("device");
    let layer = CAMetalLayer::new();
    let shown = Arc::new(AtomicUsize::new(Retained::as_ptr(&layer) as usize));
    let source = shown.clone();
    super::set_layer_source(Box::new(move |hwnd| {
        let layer = source.load(Ordering::SeqCst);
        (hwnd == WINDOW && layer != 0).then_some(layer as *mut std::ffi::c_void)
    }));
    let seen: Arc<Mutex<Vec<u32>>> = Arc::default();
    let record = seen.clone();
    super::on_present(Box::new(move |device| {
        if device.params().device_window == WINDOW {
            let back = SurfaceRef::whole(device.back_buffer());
            record.lock().unwrap().push(device.read_surface(&back)[0] & 0xff_ffff);
        }
    }));

    assert_eq!(dev.clear(&[], CLEAR_TARGET, 0xff20_4060, 1.0, 0), D3D_OK);
    assert_eq!(dev.present(), D3D_OK);
    assert_eq!(*seen.lock().unwrap(), [0x20_4060]);
    let size = layer.drawableSize();
    assert_eq!((size.width, size.height), (32.0, 16.0), "drawables have the back buffer size");
    assert!(super::layers().lock().unwrap().contains_key(&WINDOW));

    shown.store(0, Ordering::SeqCst);
    assert_eq!(dev.present(), D3D_OK);
    assert!(!super::layers().lock().unwrap().contains_key(&WINDOW), "a layer the source no longer reports is detached");
    assert_eq!(seen.lock().unwrap().len(), 2);

    // A layer attached explicitly is not the source's to take away.
    const ATTACHED: u32 = 0x7f7f_0003;
    let params = PresentParameters { device_window: ATTACHED, ..params };
    let other = Device::new(Gpu::shared().expect("Metal device"), env.process.clone(), &params, ATTACHED, 0).expect("device");
    let own = CAMetalLayer::new();
    assert!(unsafe { super::attach_layer(ATTACHED, Retained::as_ptr(&own) as *mut std::ffi::c_void) });
    assert_eq!(other.present(), D3D_OK);
    let kept = super::layers().lock().unwrap().contains_key(&ATTACHED);
    super::detach_layer(ATTACHED);
    assert!(kept, "the source does not detach a layer attached with attach_layer");
    assert_eq!((own.drawableSize().width, own.drawableSize().height), (32.0, 16.0));
}

/// A device whose window has no layer presents nowhere: it leaves the
/// layer of another window alone, even when that is the only layer.
#[test]
fn present_without_a_window_layer_does_not_touch_other_layers() {
    use objc2::rc::Retained;
    use objc2_core_foundation::CGSize;
    use objc2_quartz_core::CAMetalLayer;

    const OTHER: u32 = 0x7f7f_0002;
    let layer = CAMetalLayer::new();
    layer.setDrawableSize(CGSize { width: 40.0, height: 30.0 });
    assert!(unsafe { super::attach_layer(OTHER, Retained::as_ptr(&layer) as *mut std::ffi::c_void) });
    let h = Harness::new(4, 4, false);
    assert_eq!(h.dev.clear(&[], CLEAR_TARGET, 0xff00_00ff, 1.0, 0), D3D_OK);
    assert_eq!(h.dev.present(), D3D_OK);
    let size = layer.drawableSize();
    super::detach_layer(OTHER);
    assert_eq!((size.width, size.height), (40.0, 30.0));
}

/// Asserts two colours match within `tol` per channel.
#[track_caller]
pub fn assert_near(actual: u32, expected: u32, tol: i32) {
    for s in [0, 8, 16, 24] {
        let a = ((actual >> s) & 0xff) as i32;
        let e = ((expected >> s) & 0xff) as i32;
        assert!((a - e).abs() <= tol, "got {actual:#010x}, expected {expected:#010x} (±{tol})");
    }
}
