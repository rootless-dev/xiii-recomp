//! The guest-visible COM layer, called the way D3DDrv calls it: through
//! the vtables in guest memory with arguments on a hand-built guest stack.

use super::super::com_api::*;
use super::super::types::*;
use crate::win32::com::{Interface, call_method};
use crate::win32::testing::TestEnv;

#[test]
fn shader_validation_accepts_the_versions_the_runtime_accepts() {
    let mut env = TestEnv::new();
    let code = env.alloc(8);
    let errors = env.alloc(4);
    env.mem().write_u32(errors, 0xdead).unwrap();
    env.mem().write_u32(code, 0xFFFE_0101).unwrap();
    assert_eq!(env.call("d3d8", "ValidateVertexShader", &[code, 0, 0, 1, errors]), D3D_OK);
    assert_eq!(env.u32_at(errors), 0, "no error text");
    env.mem().write_u32(code, 0xFFFE_0200).unwrap();
    assert_ne!(env.call("d3d8", "ValidateVertexShader", &[code, 0, 0, 0, 0]), D3D_OK);
    env.mem().write_u32(code, 0xFFFF_0104).unwrap();
    assert_eq!(env.call("d3d8", "ValidatePixelShader", &[code, 0, 0, 0]), D3D_OK);
    env.mem().write_u32(code, 0xFFFE_0101).unwrap();
    assert_ne!(env.call("d3d8", "ValidatePixelShader", &[code, 0, 0, 0]), D3D_OK);
}

#[test]
fn every_interface_method_has_a_host_function() {
    let table = crate::win32::host_table();
    for iface in INTERFACES {
        for m in iface.methods {
            assert!(table.get("d3d8", &iface.symbol(m)).is_some(), "{}::{m} is not registered", iface.name);
        }
    }
    assert_eq!(IDIRECT3DDEVICE8.methods.len(), 97);
    // Offsets D3DDrv uses (see the usage inventory) land on the methods it
    // means.
    for (offset, name) in [
        (0x3c, "Present"),
        (0x50, "CreateTexture"),
        (0x5c, "CreateVertexBuffer"),
        (0x90, "Clear"),
        (0xc8, "SetRenderState"),
        (0xf4, "SetTexture"),
        (0xfc, "SetTextureStageState"),
        (0x11c, "DrawIndexedPrimitive"),
        (0x124, "DrawIndexedPrimitiveUP"),
        (0x12c, "CreateVertexShader"),
        (0x14c, "SetStreamSource"),
        (0x16c, "SetPixelShaderConstant"),
    ] {
        assert_eq!(IDIRECT3DDEVICE8.offset(name), Some(offset), "{name}");
    }
    assert_eq!(IDIRECT3D8.offset("GetDeviceCaps"), Some(0x34));
    assert_eq!(IDIRECT3D8.offset("CreateDevice"), Some(0x3c));
    assert_eq!(IDIRECT3DTEXTURE8.offset("LockRect"), Some(0x40));
    assert_eq!(IDIRECT3DVERTEXBUFFER8.offset("Lock"), Some(0x2c));
    assert_eq!(IDIRECT3DSURFACE8.offset("LockRect"), Some(0x24));
}

struct Guest {
    env: TestEnv,
}

impl Guest {
    fn call(&mut self, this: u32, iface: &Interface, method: &str, args: &[u32]) -> u32 {
        let index = iface.offset(method).unwrap_or_else(|| panic!("{method}")) / 4;
        call_method(&mut self.env, this, index, args)
    }

    fn out(&mut self) -> u32 {
        self.env.alloc(4)
    }

    fn u32(&self, addr: u32) -> u32 {
        self.env.u32_at(addr)
    }
}

/// A full-screen device covers the screen with its window, frameless (the
/// engine never sizes the window itself), and a windowed `Reset` gives the
/// window back its frame and place.
#[test]
fn full_screen_device_takes_over_its_window() {
    use crate::win32::guest_call::{CallConv, ClosureGuest, call_import};
    use crate::win32::user32::consts::*;
    let mut g = Guest { env: TestEnv::new() };
    let guest = ClosureGuest::new();
    guest.bind(0x7300_0000, 4, CallConv::Stdcall, |cpu, a| call_import(cpu, "user32", "DefWindowProcA", a));
    g.env.process.set_guest_invoker(guest.clone());
    let name = g.env.cstr("Viewport");
    let wc = g.env.alloc(48);
    for (k, v) in [48, 0, 0x7300_0000, 0, 0, 0, 0, 0, 6, 0, name, 0].iter().enumerate() {
        g.env.mem().write_u32(wc + 4 * k as u32, *v).unwrap();
    }
    assert_ne!(g.env.call("user32", "RegisterClassExA", &[wc]), 0);
    let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
    let hwnd = g.env.call("user32", "CreateWindowExA", &[0, name, 0, style, 30, 40, 328, 247, 0, 0, 0, 0]);
    assert_ne!(hwnd, 0);
    let rect = g.env.alloc(16);
    let window_rect = |g: &mut Guest| {
        g.env.call("user32", "GetWindowRect", &[hwnd, rect]);
        (0..4).map(|k| g.u32(rect + 4 * k) as i32).collect::<Vec<_>>()
    };
    let before = window_rect(&mut g);

    let d3d = g.env.call("d3d8", "Direct3DCreate8", &[D3D_SDK_VERSION]);
    let pp = g.env.alloc(52);
    let params = |windowed: u32| PresentParameters {
        back_buffer_width: 640,
        back_buffer_height: 480,
        back_buffer_format: fmt::X8R8G8B8,
        back_buffer_count: 1,
        swap_effect: SWAPEFFECT_DISCARD,
        windowed,
        ..Default::default()
    };
    for (k, w) in params(0).to_words().iter().enumerate() {
        g.env.mem().write_u32(pp + 4 * k as u32, *w).unwrap();
    }
    let out = g.out();
    assert_eq!(g.call(d3d, &IDIRECT3D8, "CreateDevice", &[0, DEVTYPE_HAL, hwnd, CREATE_HARDWARE_VERTEXPROCESSING, pp, out]), D3D_OK);
    let dev = g.u32(out);
    assert_eq!(window_rect(&mut g), vec![0, 0, 640, 480]);
    let now = g.env.call("user32", "GetWindowLongA", &[hwnd, GWL_STYLE as u32]);
    assert_eq!(now & WS_CAPTION, 0, "no frame");
    assert_ne!(now & WS_POPUP, 0);

    for (k, w) in params(1).to_words().iter().enumerate() {
        g.env.mem().write_u32(pp + 4 * k as u32, *w).unwrap();
    }
    assert_eq!(g.call(dev, &IDIRECT3DDEVICE8, "Reset", &[pp]), D3D_OK);
    assert_eq!(window_rect(&mut g), before);
    assert_eq!(g.env.call("user32", "GetWindowLongA", &[hwnd, GWL_STYLE as u32]) & WS_CAPTION, WS_CAPTION);
}

#[test]
fn guest_creates_a_device_draws_and_reads_back_through_vtables() {
    let mut g = Guest { env: TestEnv::new() };
    let d3d = g.env.call("d3d8", "Direct3DCreate8", &[D3D_SDK_VERSION]);
    assert_ne!(d3d, 0);
    let i = &IDIRECT3D8;
    assert_eq!(g.call(d3d, i, "GetAdapterCount", &[]), 1);
    let ident = g.env.alloc(1068);
    assert_eq!(g.call(d3d, i, "GetAdapterIdentifier", &[0, 2, ident]), D3D_OK);
    assert_eq!(g.u32(ident + 1032), 0x10de);
    let caps = g.env.alloc(212);
    assert_eq!(g.call(d3d, i, "GetDeviceCaps", &[0, DEVTYPE_HAL, caps]), D3D_OK);
    assert_eq!(g.u32(caps + 0xc4), 0xfffe_0101);
    let count = g.call(d3d, i, "GetAdapterModeCount", &[0]);
    assert!(count > 0);
    let mode = g.env.alloc(16);
    assert_eq!(g.call(d3d, i, "EnumAdapterModes", &[0, 0, mode]), D3D_OK);
    assert_eq!(g.u32(mode), 640);

    // CreateDevice with a 4x4 X8R8G8B8 back buffer.
    let pp = g.env.alloc(52);
    let words = PresentParameters {
        back_buffer_width: 4,
        back_buffer_height: 4,
        back_buffer_format: fmt::X8R8G8B8,
        back_buffer_count: 1,
        swap_effect: SWAPEFFECT_DISCARD,
        device_window: 0x1234,
        windowed: 1,
        enable_auto_depth_stencil: 1,
        auto_depth_stencil_format: fmt::D24S8,
        ..Default::default()
    }
    .to_words();
    for (k, w) in words.iter().enumerate() {
        g.env.mem().write_u32(pp + 4 * k as u32, *w).unwrap();
    }
    let out = g.out();
    assert_eq!(g.call(d3d, i, "CreateDevice", &[0, DEVTYPE_HAL, 0x1234, CREATE_HARDWARE_VERTEXPROCESSING, pp, out]), D3D_OK);
    let dev = g.u32(out);
    let v = &IDIRECT3DDEVICE8;
    assert_eq!(g.call(dev, v, "TestCooperativeLevel", &[]), D3D_OK);
    let got_d3d = g.out();
    assert_eq!(g.call(dev, v, "GetDirect3D", &[got_d3d]), D3D_OK);
    assert_eq!(g.u32(got_d3d), d3d);
    assert_eq!(g.call(d3d, i, "Release", &[]), 2, "the device holds a reference");

    // A 2x2 texture written through its lock pointer.
    let out = g.out();
    assert_eq!(g.call(dev, v, "CreateTexture", &[2, 2, 1, 0, fmt::A8R8G8B8, POOL_MANAGED, out]), D3D_OK);
    let tex = g.u32(out);
    let t = &IDIRECT3DTEXTURE8;
    assert_eq!(g.call(tex, t, "GetLevelCount", &[]), 1);
    let locked = g.env.alloc(8);
    assert_eq!(g.call(tex, t, "LockRect", &[0, locked, 0, 0]), D3D_OK);
    let (pitch, bits) = (g.u32(locked), g.u32(locked + 4));
    assert_eq!(pitch, 8);
    for (k, c) in [0xffff0000u32, 0xff00ff00, 0xff0000ff, 0xffffffff].iter().enumerate() {
        let (x, y) = (k as u32 % 2, k as u32 / 2);
        g.env.mem().write_u32(bits + y * pitch + 4 * x, *c).unwrap();
    }
    assert_eq!(g.call(tex, t, "UnlockRect", &[0]), D3D_OK);
    assert_eq!(g.call(tex, t, "UnlockRect", &[0]), D3DERR_INVALIDCALL);

    // A vertex buffer with a full-target textured quad.
    let fvf = fvf::XYZRHW | fvf::DIFFUSE | 0x100;
    let out = g.out();
    assert_eq!(g.call(dev, v, "CreateVertexBuffer", &[4 * 28, USAGE_WRITEONLY, fvf, POOL_MANAGED, out]), D3D_OK);
    let vb = g.u32(out);
    let b = &IDIRECT3DVERTEXBUFFER8;
    let data_ptr = g.out();
    assert_eq!(g.call(vb, b, "Lock", &[0, 0, data_ptr, 0]), D3D_OK);
    let q = super::textured_quad(0.0, 0.0, 4.0, 4.0, 0xffffffff, 0.0, 0.0, 1.0, 1.0);
    g.env.mem().write_bytes(g.u32(data_ptr), &q).unwrap();
    assert_eq!(g.call(vb, b, "Unlock", &[]), D3D_OK);
    let desc = g.env.alloc(24);
    assert_eq!(g.call(vb, b, "GetDesc", &[desc]), D3D_OK);
    assert_eq!((g.u32(desc + 16), g.u32(desc + 20)), (4 * 28, fvf));

    // Draw it.
    assert_eq!(g.call(dev, v, "SetTexture", &[0, tex]), D3D_OK);
    assert_eq!(g.call(tex, t, "AddRef", &[]), 3, "bound textures hold a reference");
    g.call(tex, t, "Release", &[]);
    assert_eq!(g.call(dev, v, "SetStreamSource", &[0, vb, 28]), D3D_OK);
    assert_eq!(g.call(dev, v, "SetVertexShader", &[fvf]), D3D_OK);
    for (state, value) in [(rs::LIGHTING, 0), (rs::CULLMODE, CULL_NONE), (rs::ZENABLE, 0)] {
        assert_eq!(g.call(dev, v, "SetRenderState", &[state, value]), D3D_OK);
    }
    assert_eq!(g.call(dev, v, "SetTextureStageState", &[0, tss::COLOROP, top::SELECTARG1]), D3D_OK);
    assert_eq!(g.call(dev, v, "BeginScene", &[]), D3D_OK);
    assert_eq!(g.call(dev, v, "Clear", &[0, 0, CLEAR_TARGET | CLEAR_ZBUFFER, 0xff000000, 1f32.to_bits(), 0]), D3D_OK);
    assert_eq!(g.call(dev, v, "DrawPrimitive", &[PT_TRIANGLESTRIP, 0, 2]), D3D_OK);
    assert_eq!(g.call(dev, v, "EndScene", &[]), D3D_OK);
    assert_eq!(g.call(dev, v, "Present", &[0, 0, 0, 0]), D3D_OK);
    let state = g.out();
    assert_eq!(g.call(dev, v, "GetRenderState", &[rs::CULLMODE, state]), D3D_OK);
    assert_eq!(g.u32(state), CULL_NONE);

    // Read the back buffer like a screenshot.
    let out = g.out();
    assert_eq!(g.call(dev, v, "GetBackBuffer", &[0, 0, out]), D3D_OK);
    let surf = g.u32(out);
    let s = &IDIRECT3DSURFACE8;
    let sdesc = g.env.alloc(32);
    assert_eq!(g.call(surf, s, "GetDesc", &[sdesc]), D3D_OK);
    assert_eq!((g.u32(sdesc), g.u32(sdesc + 24), g.u32(sdesc + 28)), (fmt::X8R8G8B8, 4, 4));
    assert_eq!(g.call(surf, s, "LockRect", &[locked, 0, LOCK_READONLY]), D3D_OK);
    let (pitch, bits) = (g.u32(locked), g.u32(locked + 4));
    let px = |x: u32, y: u32| g.u32(bits + y * pitch + 4 * x) & 0xff_ffff;
    assert_eq!([px(0, 0), px(3, 0), px(0, 3), px(3, 3)], [0xff0000, 0x00ff00, 0x0000ff, 0xffffff]);
    assert_eq!(g.call(surf, s, "UnlockRect", &[]), D3D_OK);
    // The same surface object comes back for the same back buffer.
    let out2 = g.out();
    g.call(dev, v, "GetBackBuffer", &[0, 0, out2]);
    assert_eq!(g.u32(out2), surf);
    assert_eq!(g.call(surf, s, "Release", &[]), 1);
    assert_eq!(g.call(surf, s, "Release", &[]), 0);

    // A surface of the texture keeps the texture alive.
    let out = g.out();
    assert_eq!(g.call(tex, t, "GetSurfaceLevel", &[0, out]), D3D_OK);
    let level = g.u32(out);
    assert_eq!(g.call(dev, v, "SetTexture", &[0, 0]), D3D_OK);
    assert_eq!(g.call(tex, t, "Release", &[]), 1, "the surface holds the texture");
    assert_eq!(g.call(level, s, "Release", &[]), 0);
    assert!(!g.env.process.com.is_live(tex));

    // Unimplemented methods fail and say so instead of crashing.
    assert_eq!(g.call(dev, v, "BeginStateBlock", &[]), D3DERR_INVALIDCALL);

    assert_eq!(g.call(dev, v, "SetStreamSource", &[0, 0, 0]), D3D_OK);
    assert_eq!(g.call(vb, b, "Release", &[]), 0);
    assert_eq!(g.call(dev, v, "Release", &[]), 0);
    assert_eq!(g.call(d3d, i, "Release", &[]), 0);
    assert_eq!(g.env.process.com.len(), 0);
}
