//! What a renderer needs from a guest window: its `CAMetalLayer`, the
//! drawable size, resize notifications and the gamma ramp set through GDI.
//!
//! Every top-level guest window shown on the host has a `CAMetalLayer`
//! covering its client area. Taking the layer with [`metal_layer`] hands
//! the client area to the renderer: GDI output to that window is no longer
//! shown. The layer stays valid (retained by the window) until the guest
//! window is destroyed; retain it to keep it longer.
//!
//! The layer's `drawableSize` starts as the client area in display pixels
//! (points times the backing scale) and follows window resizes; a renderer
//! that wants another size (the guest back buffer size, for instance) sets
//! `drawableSize` itself after each resize notification.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

/// Layer state published by the main thread.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LayerInfo {
    /// `CAMetalLayer *`.
    pub layer: usize,
    /// Client size in guest pixels.
    pub client: (u32, u32),
    /// `drawableSize` set by the host.
    pub drawable: (u32, u32),
    /// Set once the renderer took the layer.
    pub claimed: bool,
}

pub(crate) fn layers() -> &'static Mutex<HashMap<u32, LayerInfo>> {
    static LAYERS: OnceLock<Mutex<HashMap<u32, LayerInfo>>> = OnceLock::new();
    LAYERS.get_or_init(Default::default)
}

type ResizeCallback = Box<dyn Fn(u32, u32, u32) + Send + Sync>;

fn callbacks() -> &'static Mutex<Vec<ResizeCallback>> {
    static CALLBACKS: OnceLock<Mutex<Vec<ResizeCallback>>> = OnceLock::new();
    CALLBACKS.get_or_init(Default::default)
}

/// The `CAMetalLayer *` of a top-level guest window, once the window is
/// shown on the host. Hides GDI output in that window from then on.
pub fn metal_layer(hwnd: u32) -> Option<*mut c_void> {
    let mut layers = layers().lock().unwrap();
    let info = layers.get_mut(&hwnd)?;
    if info.layer == 0 {
        return None;
    }
    if !info.claimed {
        info.claimed = true;
        super::appkit::hide_gdi_layer(hwnd);
    }
    Some(info.layer as *mut c_void)
}

/// The layer's drawable size in pixels as last set by the host.
pub fn drawable_size(hwnd: u32) -> Option<(u32, u32)> {
    layers().lock().unwrap().get(&hwnd).filter(|i| i.layer != 0).map(|i| i.drawable)
}

/// The window's client size in guest pixels.
pub fn client_size(hwnd: u32) -> Option<(u32, u32)> {
    layers().lock().unwrap().get(&hwnd).map(|i| i.client)
}

/// Registers `callback(hwnd, width, height)`, called with the new client
/// size in guest pixels whenever a window's layer is resized. It runs on
/// the main thread and must not block.
pub fn on_resize(callback: impl Fn(u32, u32, u32) + Send + Sync + 'static) {
    callbacks().lock().unwrap().push(Box::new(callback));
}

pub(crate) fn notify_resize(hwnd: u32, width: u32, height: u32) {
    for callback in callbacks().lock().unwrap().iter() {
        callback(hwnd, width, height);
    }
}

/// A gamma ramp: 256 entries per channel, 0..=65535, as
/// `SetDeviceGammaRamp` takes it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct GammaRamp {
    pub red: [u16; 256],
    pub green: [u16; 256],
    pub blue: [u16; 256],
}

impl GammaRamp {
    pub fn identity() -> GammaRamp {
        let channel: [u16; 256] = std::array::from_fn(|i| (i as u16) * 257);
        GammaRamp { red: channel, green: channel, blue: channel }
    }

    pub fn is_identity(&self) -> bool {
        *self == GammaRamp::identity()
    }
}

fn gamma_cell() -> &'static Mutex<Option<GammaRamp>> {
    static GAMMA: OnceLock<Mutex<Option<GammaRamp>>> = OnceLock::new();
    GAMMA.get_or_init(Default::default)
}

/// The ramp the guest set with `SetDeviceGammaRamp`, for the renderer to
/// apply to its output. The real display's gamma is never changed.
pub fn gamma_ramp() -> GammaRamp {
    gamma_cell().lock().unwrap().clone().unwrap_or_else(GammaRamp::identity)
}

pub fn set_gamma_ramp(ramp: GammaRamp) {
    *gamma_cell().lock().unwrap() = Some(ramp);
}
